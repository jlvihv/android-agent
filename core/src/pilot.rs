//! 桌面上的浏览器后端：**内置 WebSocket Bridge + 本机真实 Chrome 扩展（0 CDP）**。
//!
//! 架构（方案 B — 完全内置）：
//! - `agent-core` 自身通过 axum 暴露 `/api/browser/ws` WebSocket 端点；
//! - 仓库内置的 Chrome 扩展（`browser-extension/`）主动连上来，直接通过
//!   Chrome Extension API 驱动用户已登录的真实浏览器（复用 Cookie / 登录态）；
//! - 无需任何外部 Node.js 进程，也与外部 `ai-browser-pilot` 完全隔离互不干扰。
//!
//! 环境变量：
//! - `AGENT_BROWSER_PILOT=off`（或 `0` / `false`）：显式关闭桌面浏览器后端

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::gc::ShotDir;
use crate::state::BrowserApi;

/// 单次普通命令的默认超时（毫秒）
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// 截图 / 导航等耗时动作的超时（毫秒）
const LONG_TIMEOUT_MS: u64 = 45_000;

/// 截断上限（与历史约束一致，防止塞爆模型上下文）
const BACKBONE_MAX_CHARS: usize = 16_000;
const TEXT_MAX_CHARS: usize = 12_000;

const SCHEME_HTTP: &str = "http";
const SCHEME_HTTPS: &str = "https";

/// 支持的动作列表（与 `cli.rs` 里 `agent browser` 的命令集保持一致）。
pub const ACTIONS: &[&str] = &[
    "navigate",
    "get_backbone",
    "click",
    "drag",
    "hover",
    "type",
    "select",
    "get_text",
    "get_readable",
    "wait_for_dom_stable",
    "wait_text",
    "wait_selector",
    "scroll",
    "screenshot",
    "back",
    "forward",
    "reload",
    "press",
    "find_elements",
    "set_user_agent",
    "js",
    "upload",
    "new_tab",
    "list_tabs",
    "switch_tab",
    "close_tab",
];

// ---------------------------------------------------------------------------
// 内置 Chrome 扩展资产同步与热更新指纹
// ---------------------------------------------------------------------------

const BUNDLED_EXT_FILES: &[(&str, &str)] = &[
    (
        "manifest.json",
        include_str!("../../browser-extension/manifest.json"),
    ),
    (
        "background.js",
        include_str!("../../browser-extension/background.js"),
    ),
    (
        "content.js",
        include_str!("../../browser-extension/content.js"),
    ),
    (
        "sidepanel.html",
        include_str!("../../browser-extension/sidepanel.html"),
    ),
    (
        "sidepanel.js",
        include_str!("../../browser-extension/sidepanel.js"),
    ),
    (
        "sidepanel.css",
        include_str!("../../browser-extension/sidepanel.css"),
    ),
];

/// 对内嵌的扩展资产计算稳定 64 位指纹（FNV-1a），用于判断是否需要同步及通知扩展热重载。
pub fn bundled_extension_hash() -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, body) in BUNDLED_EXT_FILES {
        for b in name
            .as_bytes()
            .iter()
            .chain(b"\0")
            .chain(body.as_bytes())
            .chain(b"\0")
        {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// 读取内嵌 `manifest.json` 里的版本号（例如 `"1.9.0"`）。
pub fn bundled_extension_version() -> String {
    serde_json::from_str::<Value>(BUNDLED_EXT_FILES[0].1)
        .ok()
        .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

/// 将内嵌的 Chrome 扩展同步到固定目录（例如 `~/.local/share/android-agent/browser-extension`）。
/// 若目录里的 `build_info.json` 哈希已一致且文件齐全则跳过写入；返回当前资产哈希。
pub fn sync_extension_dir(dir: &std::path::Path) -> std::io::Result<String> {
    let hash = bundled_extension_hash();
    let info_path = dir.join("build_info.json");
    let already_synced = std::fs::read_to_string(&info_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("hash").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|h| h == hash)
        && BUNDLED_EXT_FILES
            .iter()
            .all(|(name, _)| dir.join(name).is_file());
    if already_synced {
        return Ok(hash);
    }
    std::fs::create_dir_all(dir)?;
    for (name, body) in BUNDLED_EXT_FILES {
        if *name == "background.js" {
            let stamped = body.replace("__AAB_BUILD_HASH__", &hash);
            std::fs::write(dir.join(name), stamped)?;
        } else {
            std::fs::write(dir.join(name), body)?;
        }
    }
    let version = bundled_extension_version();
    let info = json!({ "version": version, "hash": hash });
    std::fs::write(
        &info_path,
        serde_json::to_string_pretty(&info).unwrap_or_default(),
    )?;
    Ok(hash)
}

// ---------------------------------------------------------------------------
// 内置 WebSocket Bridge（PilotHub）
// ---------------------------------------------------------------------------

struct StagedFile {
    path: std::path::PathBuf,
    filename: String,
    mime_type: String,
    expires_at: std::time::Instant,
}

struct HubInner {
    conn_id: u64,
    tx: Option<mpsc::UnboundedSender<String>>,
    pending: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    staged_files: HashMap<String, StagedFile>,
    version: String,
    ext_hash: String,
    expected_version: String,
    expected_hash: String,
    reload_sent_for: Option<(String, std::time::Instant)>,
}

/// `agent-core` 内置的 Chrome 扩展 WebSocket 枢纽。
///
/// 由 `AppState` 持有：`/api/browser/ws` 收到扩展连接后交给 [`PilotHub::handle_socket`]，
/// `PilotBrowser` 通过 [`PilotHub::send_command`] 直接走内存通道派发命令并等待结果。
pub struct PilotHub {
    next_conn: AtomicU64,
    inner: Mutex<HubInner>,
}

impl PilotHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_conn: AtomicU64::new(1),
            inner: Mutex::new(HubInner {
                conn_id: 0,
                tx: None,
                pending: HashMap::new(),
                staged_files: HashMap::new(),
                version: String::new(),
                ext_hash: String::new(),
                expected_version: String::new(),
                expected_hash: String::new(),
                reload_sent_for: None,
            }),
        })
    }

    /// 暂存一个待上传的本地文件（一次性读取，有效期 2 分钟，上限 50MB），供扩展拉取。
    pub fn stage_file(
        &self,
        path: &std::path::Path,
    ) -> Result<(String, String, String, u64), String> {
        const MAX_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("找不到待上传文件 {}：{e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} 不是普通文件", path.display()));
        }
        let size = meta.len();
        if size == 0 {
            return Err(format!("文件 {} 为空（0 字节）", path.display()));
        }
        if size > MAX_UPLOAD_BYTES {
            return Err(format!(
                "文件 {} 超过单次上传上限（{} MB > 50 MB）",
                path.display(),
                size / (1024 * 1024)
            ));
        }
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let mime_type = guess_mime_from_ext(path).to_string();
        let id = uuid::Uuid::now_v7().to_string();
        let now = std::time::Instant::now();
        if let Ok(mut g) = self.inner.lock() {
            g.staged_files.retain(|_, f| f.expires_at > now);
            g.staged_files.insert(
                id.clone(),
                StagedFile {
                    path: path.to_path_buf(),
                    filename: filename.clone(),
                    mime_type: mime_type.clone(),
                    expires_at: now + Duration::from_secs(120),
                },
            );
        }
        Ok((id, filename, mime_type, size))
    }

    /// 取出并消费一次暂存的上传文件。
    pub fn take_staged_file(&self, id: &str) -> Option<(std::path::PathBuf, String, String)> {
        let now = std::time::Instant::now();
        let mut g = self.inner.lock().ok()?;
        g.staged_files.retain(|_, f| f.expires_at > now);
        let f = g.staged_files.remove(id)?;
        Some((f.path, f.filename, f.mime_type))
    }

    /// 异步通知扩展清理某个 session 归属的全部标签页（会话删除时调用）。
    pub fn cleanup_session_tabs(&self, session: &str) {
        let session = session.trim();
        if session.is_empty() {
            return;
        }
        let tx = self.inner.lock().ok().and_then(|g| g.tx.clone());
        if let Some(tx) = tx {
            let payload = json!({
                "type": "command",
                "id": uuid::Uuid::now_v7().to_string(),
                "action": "session_cleanup",
                "params": { "session": session },
            })
            .to_string();
            let _ = tx.send(payload);
        }
    }

    /// 设置期望的扩展资产哈希（同时记录内嵌 manifest 版本号）：
    /// 扩展握手时只要版本或哈希任一落后，自动下发一次 `reload` 让扩展静默热更新。
    pub fn set_expected_hash(&self, hash: String) {
        let ver = bundled_extension_version();
        if let Ok(mut g) = self.inner.lock() {
            g.expected_hash = hash;
            g.expected_version = ver;
            g.reload_sent_for = None;
        }
    }

    pub fn is_connected(&self) -> bool {
        self.inner.lock().map(|g| g.tx.is_some()).unwrap_or(false)
    }

    pub fn status(&self) -> Value {
        let Ok(g) = self.inner.lock() else {
            return json!({ "connected": false, "version": "" });
        };
        let hash_ok = g.expected_hash.is_empty() || g.ext_hash == g.expected_hash;
        let ver_ok = g.expected_version.is_empty() || g.version == g.expected_version;
        let up_to_date = hash_ok && ver_ok;
        json!({
            "connected": g.tx.is_some(),
            "version": g.version,
            "expected_version": g.expected_version,
            "hash": g.ext_hash,
            "expected_hash": g.expected_hash,
            "up_to_date": up_to_date,
            "pending": g.pending.len(),
        })
    }

    pub fn describe(&self) -> String {
        let Ok(g) = self.inner.lock() else {
            return "内置 Chrome 扩展（状态不可读）".to_string();
        };
        if g.tx.is_none() {
            return "内置 Chrome 扩展（未连接 —— 请在 Chrome 加载已同步的扩展目录）".to_string();
        }
        let ver = if g.version.is_empty() {
            String::new()
        } else {
            format!(" v{}", g.version)
        };
        format!("内置 Chrome 扩展{ver}（已连接）")
    }

    /// 绑定一条新连接（返回连接 ID 与接收出站消息的通道）。
    /// 若此前已有旧连接，旧连接尚未完成的请求会立即收到断开错误。
    fn attach(&self) -> (u64, mpsc::UnboundedReceiver<String>) {
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        if let Ok(mut g) = self.inner.lock() {
            g.conn_id = id;
            g.tx = Some(tx);
            for (_, waiter) in g.pending.drain() {
                let _ = waiter.send(Err("Chrome 扩展重新连接，上一个命令已中断".into()));
            }
        }
        (id, rx)
    }

    /// 断开指定连接（仅当它仍是当前活跃连接时才清理，避免旧连接晚退误清掉新连接）。
    fn detach(&self, conn_id: u64) {
        if let Ok(mut g) = self.inner.lock() {
            if g.conn_id == conn_id {
                g.tx = None;
                for (_, waiter) in g.pending.drain() {
                    let _ = waiter.send(Err("内置 Chrome 扩展连接已断开".into()));
                }
            }
        }
    }

    /// 处理一条从扩展发来的 JSON 文本消息。返回需要立刻回发给扩展的 JSON（如 pong / reload）。
    fn handle_incoming(&self, conn_id: u64, raw: &str) -> Option<String> {
        let msg: Value = serde_json::from_str(raw).ok()?;
        let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "ping" => Some(json!({ "type": "pong" }).to_string()),
            "hello" => {
                let ver = str_field(&msg, "version");
                let ext_hash = str_field(&msg, "hash");
                let mut should_reload: Option<(String, String)> = None;
                if let Ok(mut g) = self.inner.lock() {
                    if g.conn_id == conn_id {
                        g.version = ver.clone();
                        g.ext_hash = ext_hash.clone();
                        let hash_stale = !g.expected_hash.is_empty() && ext_hash != g.expected_hash;
                        let ver_stale = !g.expected_version.is_empty() && ver != g.expected_version;
                        if hash_stale || ver_stale {
                            let reload_key = format!("{}:{}", g.expected_version, g.expected_hash);
                            let recently_sent =
                                g.reload_sent_for.as_ref().is_some_and(|(k, at)| {
                                    k == &reload_key && at.elapsed() < Duration::from_secs(30)
                                });
                            if !recently_sent {
                                g.reload_sent_for = Some((reload_key, std::time::Instant::now()));
                                should_reload =
                                    Some((g.expected_version.clone(), g.expected_hash.clone()));
                            }
                        }
                    }
                }
                if let Some((expected_ver, expected_hash)) = should_reload {
                    tracing::info!(
                        "检测到 Chrome 扩展版本落后（当前=v{}/{}，期望=v{}/{}），已通知自动热重载",
                        if ver.is_empty() { "?" } else { &ver },
                        if ext_hash.is_empty() {
                            "none"
                        } else {
                            &ext_hash
                        },
                        if expected_ver.is_empty() {
                            "?"
                        } else {
                            &expected_ver
                        },
                        expected_hash,
                    );
                    return Some(
                        json!({ "type": "reload", "hash": expected_hash, "version": expected_ver })
                            .to_string(),
                    );
                }
                tracing::info!(
                    "内置 Chrome 扩展已连接（version={}）",
                    if ver.is_empty() { "unknown" } else { &ver },
                );
                Some(json!({ "type": "hello_ack", "ok": true }).to_string())
            }
            "result" => {
                let id = str_field(&msg, "id");
                if id.is_empty() {
                    return None;
                }
                let waiter = self
                    .inner
                    .lock()
                    .ok()
                    .and_then(|mut g| g.pending.remove(&id));
                if let Some(tx) = waiter {
                    let outcome = if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                        Ok(msg.get("data").cloned().unwrap_or(Value::Null))
                    } else {
                        let err = msg
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("Chrome 扩展执行失败");
                        let hint = msg.get("hint").and_then(Value::as_str).unwrap_or("").trim();
                        if hint.is_empty() {
                            Err(err.to_string())
                        } else {
                            Err(format!("{err}（提示：{hint}）"))
                        }
                    };
                    let _ = tx.send(outcome);
                }
                None
            }
            _ => None,
        }
    }

    /// 服务一条来自 Chrome 扩展的 WebSocket 连接。
    pub async fn handle_socket(self: Arc<Self>, mut socket: WebSocket) {
        let (conn_id, mut out_rx) = self.attach();
        tracing::info!("内置 Chrome 扩展 WebSocket 已连上（conn#{conn_id}）");

        loop {
            tokio::select! {
                outbound = out_rx.recv() => {
                    match outbound {
                        Some(text) => {
                            if socket.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                incoming = socket.recv() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(reply) = self.handle_incoming(conn_id, &text) {
                                if socket.send(Message::Text(reply.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if socket.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        Some(Ok(_)) => {}
                    }
                }
            }
        }

        self.detach(conn_id);
        tracing::info!("内置 Chrome 扩展 WebSocket 已断开（conn#{conn_id}）");
    }

    /// 同步发送一条命令给已连接的 Chrome 扩展并等待结果（由 `BrowserApi::execute` 在阻塞池中调用）。
    pub fn send_command(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Value, String> {
        let req_id = uuid::Uuid::now_v7().to_string();
        let payload = json!({
            "type": "command",
            "id": req_id,
            "action": action,
            "params": params,
        })
        .to_string();

        let (resp_tx, mut resp_rx) = oneshot::channel();
        {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| "内置浏览器 Bridge 状态锁损坏".to_string())?;
            let Some(tx) = g.tx.clone() else {
                return Err(
                    "内置 Chrome 扩展未连接：请在 Chrome 扩展页加载本仓库的 `browser-extension/` 目录，并确认图标显示 ON"
                        .into(),
                );
            };
            g.pending.insert(req_id.clone(), resp_tx);
            if tx.send(payload).is_err() {
                g.pending.remove(&req_id);
                g.tx = None;
                return Err("向内置 Chrome 扩展发送命令失败（连接已断开）".into());
            }
        }

        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        let fut = async {
            loop {
                if cancelled.load(Ordering::Relaxed) {
                    return Err("浏览器动作已取消".to_string());
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    let secs = timeout_ms.div_ceil(1000);
                    return Err(format!(
                        "内置 Chrome 扩展命令「{action}」超时（{secs}s）。注意：页面上的异步请求或提交可能仍在后台继续，请先用 screenshot / get_text 或查列表确认实际状态，不要直接新开 session 重复提交。"
                    ));
                }
                let slice = (deadline - now).min(Duration::from_millis(120));
                match tokio::time::timeout(slice, &mut resp_rx).await {
                    Ok(Ok(res)) => return res,
                    Ok(Err(_)) => return Err("内置 Chrome 扩展连接已断开".to_string()),
                    Err(_) => continue,
                }
            }
        };

        let result = match tokio::runtime::Handle::try_current() {
            Ok(h) => h.block_on(fut),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("建临时异步运行时失败: {e}"))?
                .block_on(fut),
        };

        if result.is_err() {
            if let Ok(mut g) = self.inner.lock() {
                g.pending.remove(&req_id);
            }
        }
        result
    }
}

// ---------------------------------------------------------------------------
// 桌面浏览器实现（PilotBrowser）
// ---------------------------------------------------------------------------

/// 发送一条命令到扩展的传输层抽象（生产环境走 `PilotHub`，单测可注入内存桩）。
type Transport = Arc<dyn Fn(&str, Value, u64) -> Result<Value, String> + Send + Sync>;

/// 基于内置 WebSocket Bridge + Chrome 扩展的桌面浏览器实现。
pub struct PilotBrowser {
    hub: Arc<PilotHub>,
    shots: ShotDir,
    cancelled: Arc<AtomicBool>,
    transport: Transport,
}

impl PilotBrowser {
    /// 绑定到 `AppState` 的内置 [`PilotHub`]。默认开启；
    /// 只有显式设 `AGENT_BROWSER_PILOT=off|0|false` 时才返回 `None`。
    pub fn from_hub(hub: Arc<PilotHub>, shots: ShotDir) -> Option<Self> {
        if let Ok(flag) = std::env::var("AGENT_BROWSER_PILOT") {
            let v = flag.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "off" | "0" | "false" | "no") {
                return None;
            }
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let hub_for_tx = hub.clone();
        let cancel_for_tx = cancelled.clone();
        let transport: Transport = Arc::new(move |action, params, timeout_ms| {
            hub_for_tx.send_command(action, params, timeout_ms, &cancel_for_tx)
        });
        Some(Self {
            hub,
            shots,
            cancelled,
            transport,
        })
    }

    #[cfg(test)]
    fn with_transport(shots: ShotDir, transport: Transport) -> Self {
        Self {
            hub: PilotHub::new(),
            shots,
            cancelled: Arc::new(AtomicBool::new(false)),
            transport,
        }
    }

    fn call(&self, action: &str, params: Value, timeout_ms: u64) -> Result<Value, String> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err("浏览器动作已取消".into());
        }
        (self.transport)(action, params, timeout_ms)
    }

    fn run(&self, name: &str, a: &Value) -> Result<Value, String> {
        let target = Target {
            tab: a.get("tab").and_then(Value::as_i64),
            session: a
                .get("session")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            fast: a.get("fast").and_then(Value::as_bool).unwrap_or(false),
        };
        match name {
            "navigate" => self.act_navigate(a, target),
            "get_backbone" => self.act_backbone(target),
            "click" => self.act_click(a, target),
            "drag" => self.act_drag(a, target),
            "hover" => self.act_hover(a, target),
            "type" => self.act_type(a, target),
            "select" => self.act_select(a, target),
            "get_text" => self.act_get_text(a, target),
            "get_readable" => self.act_get_readable(target),
            "wait_for_dom_stable" => self.act_wait_stable(a, target),
            "wait_text" => self.act_wait_text(a, target),
            "wait_selector" => self.act_wait_selector(a, target),
            "scroll" => self.act_scroll(a, target),
            "screenshot" => self.act_screenshot(a, target),
            "back" => self.act_back(target),
            "forward" => self.act_forward(target),
            "reload" => self.act_reload(target),
            "press" => self.act_press(a, target),
            "find_elements" => self.act_find_elements(a, target),
            "set_user_agent" => Err(
                "当前桌面浏览器后端是内置本机 Chrome 扩展，不支持动态切换 UA/视口；请直接按当前浏览器窗口操作"
                    .into(),
            ),
            "js" => self.act_js(a, target),
            "upload" => self.act_upload(a, target),
            "new_tab" => self.act_new_tab(a, target),
            "list_tabs" => self.act_list_tabs(target),
            "switch_tab" => self.act_switch_tab(a, target),
            "close_tab" => self.act_close_tab(target),
            other => Err(format!("未知动作: {other}（支持：{}）", ACTIONS.join(" "))),
        }
    }

    fn act_navigate(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let raw = a.get("url").and_then(Value::as_str).unwrap_or("").trim();
        if raw.is_empty() {
            return Err("缺少参数 url".into());
        }
        let dest = normalize_url(raw).ok_or_else(|| format!("只支持 http/https：{raw}"))?;
        let data = self.call(
            "open",
            with_target(json!({ "url": dest, "wait": true }), target),
            LONG_TIMEOUT_MS,
        )?;
        let real = str_field(&data, "url");
        let url = if real.is_empty() { dest } else { real };
        let title = str_field(&data, "title");
        let mut text = format!("已打开 {url}");
        if !title.is_empty() {
            let _ = write!(text, "\n标题：{title}");
        }
        let mut out = json!({
            "ok": true,
            "text": text,
            "url": url,
            "title": title,
        });
        if let Some(id) = data.get("id").and_then(Value::as_i64).or(target.tab) {
            out["tab"] = json!(id);
        }
        Ok(out)
    }

    fn act_backbone(&self, target: Target<'_>) -> Result<Value, String> {
        let data = self.call(
            "snapshot",
            with_target(json!({}), target),
            DEFAULT_TIMEOUT_MS,
        )?;
        let mut text = str_field(&data, "formatted");
        if text.is_empty() {
            text = data.to_string();
        }
        if text.chars().count() > BACKBONE_MAX_CHARS {
            text = crate::text::cap(&text, BACKBONE_MAX_CHARS);
            text.push_str("\n…（页面结构太长，已截断；可用 get_text / find_elements 缩小范围）");
        }
        let mut out = json!({
            "ok": true,
            "text": text,
        });
        attach_page_meta(&mut out, &data, target.tab);
        Ok(out)
    }

    fn act_click(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let wait_ms = a
            .get("wait_ms")
            .and_then(Value::as_u64)
            .map(|ms| ms.min(5_000));

        // 同时兼容 {"x": 735, "y": 695} 与 {"selector": "735,695"} 两种坐标写法
        let coords = match (
            a.get("x").and_then(Value::as_f64),
            a.get("y").and_then(Value::as_f64),
        ) {
            (Some(x), Some(y)) => Some((x, y)),
            _ => parse_coords(sel),
        };

        if let Some((x, y)) = coords {
            let mut params = json!({ "x": x, "y": y });
            if let Some(ms) = wait_ms {
                params["waitMs"] = json!(ms);
            }
            let data = self.call("click", with_target(params, target), DEFAULT_TIMEOUT_MS)?;
            let tag = str_field(&data, "tag");
            let label = crate::text::cap(&str_field(&data, "label"), 80);
            let mut text = if tag.is_empty() {
                format!("已点击 ({x}, {y})")
            } else {
                format!("已点击 ({x}, {y}) <{tag}> {label}")
            };
            if let Some(checked) = data.get("checked") {
                let _ = write!(text, " [checked={checked}]");
            }
            if let Some(opened) = data.get("openedTab") {
                if let Some(tid) = opened.get("id").and_then(Value::as_i64) {
                    let turl = str_field(opened, "url");
                    let _ = write!(text, "（已打开新标签 [{tid}] {turl}）");
                }
            }
            let mut out = json!({ "ok": true, "text": text });
            if let Some(opened) = data.get("openedTab") {
                out["opened_tab"] = opened.clone();
            }
            let href = str_field(&data, "href");
            if !href.is_empty() {
                out["href"] = json!(href);
            }
            attach_page_meta(&mut out, &data, target.tab);
            return Ok(out);
        }

        if !sel.is_empty() {
            let mut params = json!({ "target": sel });
            if let Some(ms) = wait_ms {
                params["waitMs"] = json!(ms);
            }
            let data = self.call("click", with_target(params, target), DEFAULT_TIMEOUT_MS)?;
            let tag = str_field(&data, "tag");
            let label = crate::text::cap(&str_field(&data, "label"), 80);
            let mut text = if tag.is_empty() {
                format!("已点击 {sel}")
            } else {
                format!("已点击 <{tag}> {label}")
            };
            if let Some(checked) = data.get("checked") {
                let _ = write!(text, " [checked={checked}]");
            }
            if let Some(opened) = data.get("openedTab") {
                if let Some(tid) = opened.get("id").and_then(Value::as_i64) {
                    let turl = str_field(opened, "url");
                    let _ = write!(text, "（已打开新标签 [{tid}] {turl}）");
                }
            }
            let mut out = json!({ "ok": true, "text": text });
            if let Some(opened) = data.get("openedTab") {
                out["opened_tab"] = opened.clone();
            }
            let href = str_field(&data, "href");
            if !href.is_empty() {
                out["href"] = json!(href);
            }
            attach_page_meta(&mut out, &data, target.tab);
            return Ok(out);
        }

        Err("click 需要 selector（@eN / CSS / 'x,y'），或者 x + y".into())
    }

    fn act_type(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if sel.is_empty() {
            return Err("缺少参数 selector".into());
        }
        let text = a.get("text").and_then(Value::as_str).unwrap_or("");
        let submit = a.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let data = self.call(
            "fill",
            with_target(
                json!({ "target": sel, "text": text, "submit": submit }),
                target,
            ),
            DEFAULT_TIMEOUT_MS,
        )?;
        let len = data
            .get("length")
            .and_then(Value::as_i64)
            .unwrap_or(text.chars().count() as i64);
        let mut out = json!({
            "ok": true,
            "text": format!("已往 {sel} 输入 {len} 个字符"),
        });
        if let Some(t) = target.tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_get_text(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if sel.is_empty() {
            let data = self.call(
                "text",
                with_target(json!({ "maxLength": TEXT_MAX_CHARS }), target),
                DEFAULT_TIMEOUT_MS,
            )?;
            let mut body = str_field(&data, "text");
            let total = body.chars().count();
            if total > TEXT_MAX_CHARS {
                body = crate::text::cap(&body, TEXT_MAX_CHARS);
            }
            let mut out = json!({
                "ok": true,
                "text": format!("正文（{total} 字）：\n{body}"),
            });
            attach_page_meta(&mut out, &data, target.tab);
            return Ok(out);
        }

        let sel_json = serde_json::to_string(sel).map_err(|e| format!("selector 编码失败: {e}"))?;
        let code = format!(
            "(() => {{ \
                const el = document.querySelector({sel_json}); \
                if (!el) return {{ error: '找不到元素：' + {sel_json} }}; \
                const t = (el.innerText || el.textContent || '').trim(); \
                return {{ text: t, length: t.length, url: location.href, title: document.title }}; \
            }})()"
        );
        let res = self.eval_main(&code, target, DEFAULT_TIMEOUT_MS)?;
        if let Some(err) = res.get("error").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        let mut body = str_field(&res, "text");
        let total = res
            .get("length")
            .and_then(Value::as_i64)
            .unwrap_or(body.chars().count() as i64);
        if body.chars().count() > TEXT_MAX_CHARS {
            body = crate::text::cap(&body, TEXT_MAX_CHARS);
        }
        let mut out = json!({
            "ok": true,
            "text": format!("{sel} 的文本（{total} 字）：\n{body}"),
        });
        attach_page_meta(&mut out, &res, target.tab);
        Ok(out)
    }

    /// 只取渲染后的整页 HTML：抽正文和溢出截断统一在 `Core::browser` 里走 `readable_reply`。
    fn act_get_readable(&self, target: Target<'_>) -> Result<Value, String> {
        let code = "({ html: document.documentElement ? document.documentElement.outerHTML : '', url: location.href, title: document.title })";
        if let Ok(res) = self.eval_main(code, target, DEFAULT_TIMEOUT_MS) {
            let html = str_field(&res, "html");
            if !html.is_empty() {
                let mut out = json!({
                    "ok": true,
                    "html": html,
                });
                attach_page_meta(&mut out, &res, target.tab);
                return Ok(out);
            }
        }
        // 兜底：若页面启用了 Trusted Types 禁止 eval，退回 content script 的 html 命令
        let data = self.call(
            "html",
            with_target(json!({ "maxLength": 200_000 }), target),
            DEFAULT_TIMEOUT_MS,
        )?;
        let html = str_field(&data, "html");
        let mut out = json!({
            "ok": true,
            "html": html,
        });
        attach_page_meta(&mut out, &data, target.tab);
        Ok(out)
    }

    fn act_wait_stable(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let secs = a
            .get("timeout")
            .and_then(Value::as_i64)
            .unwrap_or(10)
            .clamp(1, 30);
        let budget_ms = (secs as u64) * 1000;
        let code = format!(
            "(async () => {{ \
                const sig = () => (document.body ? document.body.innerText.length : 0) + ':' + document.querySelectorAll('*').length; \
                const before = sig(); \
                let last = before; \
                let stableSince = Date.now(); \
                const deadline = Date.now() + {budget_ms}; \
                while (Date.now() < deadline) {{ \
                    await new Promise(r => setTimeout(r, 150)); \
                    const cur = sig(); \
                    if (cur !== last) {{ last = cur; stableSince = Date.now(); }} \
                    else if (Date.now() - stableSince >= 450) {{ break; }} \
                }} \
                return {{ moved: before !== last, url: location.href, title: document.title }}; \
            }})()"
        );
        match self.eval_main(&code, target, budget_ms + 5_000) {
            Ok(res) => {
                let moved = res.get("moved").and_then(Value::as_bool).unwrap_or(false);
                let mut out = json!({
                    "ok": true,
                    "text": if moved { "页面已经安定（内容有更新）" } else { "页面已经安定（内容没变）" },
                });
                attach_page_meta(&mut out, &res, target.tab);
                Ok(out)
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(600));
                let mut out = json!({
                    "ok": true,
                    "text": "已等待页面安定",
                });
                if let Some(t) = target.tab {
                    out["tab"] = json!(t);
                }
                Ok(out)
            }
        }
    }

    fn act_scroll(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let dir = a.get("direction").and_then(Value::as_str).unwrap_or("down");
        let amount = a.get("amount").and_then(Value::as_i64);
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();

        if sel.is_empty() {
            let mut params = json!({ "direction": dir });
            if let Some(amt) = amount {
                params["amount"] = json!(amt);
            }
            let data = self.call("scroll", with_target(params, target), DEFAULT_TIMEOUT_MS)?;
            let y = data.get("scrollY").and_then(Value::as_i64).unwrap_or(0);
            let h = data
                .get("scrollHeight")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let mut out = json!({
                "ok": true,
                "text": format!("滚动 window（{dir}）：y={y} / {h}"),
            });
            if let Some(t) = target.tab {
                out["tab"] = json!(t);
            }
            return Ok(out);
        }

        let sel_json = serde_json::to_string(sel).map_err(|e| format!("selector 编码失败: {e}"))?;
        let amt = amount.unwrap_or(600);
        let delta = if dir.eq_ignore_ascii_case("up") {
            -amt
        } else {
            amt
        };
        let code = format!(
            "(() => {{ \
                const el = document.querySelector({sel_json}); \
                if (!el) return {{ error: '找不到元素：' + {sel_json} }}; \
                el.scrollBy(0, {delta}); \
                return {{ scrollY: Math.round(el.scrollTop), scrollHeight: el.scrollHeight }}; \
            }})()"
        );
        let res = self.eval_main(&code, target, DEFAULT_TIMEOUT_MS)?;
        if let Some(err) = res.get("error").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        let y = res.get("scrollY").and_then(Value::as_i64).unwrap_or(0);
        let h = res.get("scrollHeight").and_then(Value::as_i64).unwrap_or(0);
        let mut out = json!({
            "ok": true,
            "text": format!("滚动 {sel}（{dir}）：y={y} / {h}"),
        });
        if let Some(t) = target.tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_screenshot(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let full = a.get("full_page").and_then(Value::as_bool).unwrap_or(false);
        let data = self.call(
            "screenshot",
            with_target(json!({ "quality": 80 }), target),
            LONG_TIMEOUT_MS,
        )?;
        let data_url = str_field(&data, "dataUrl");
        if data_url.is_empty() {
            return Err("截图没有返回数据".into());
        }
        let (ext, b64) = parse_data_url(&data_url);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("截图解码失败: {e}"))?;
        std::fs::create_dir_all(&self.shots.host).map_err(|e| format!("建截图目录失败: {e}"))?;
        let name = format!("shot-{}.{ext}", uuid::Uuid::now_v7());
        let path = self.shots.host.join(&name);
        std::fs::write(&path, &bytes).map_err(|e| format!("写截图失败: {e}"))?;
        let guest = format!("{}/{}", self.shots.guest.trim_end_matches('/'), name);
        let note = if full {
            "当前视口（内置扩展模式仅支持可视区域截图）"
        } else {
            "当前视口"
        };
        let vw = data
            .get("viewportWidth")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let vh = data
            .get("viewportHeight")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let iw = data.get("imageWidth").and_then(Value::as_i64).unwrap_or(0);
        let ih = data.get("imageHeight").and_then(Value::as_i64).unwrap_or(0);
        let scaled = data
            .get("scaledToViewport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut text = format!("已截图（{note}，{} KB", bytes.len() / 1024);
        if vw > 0 && vh > 0 {
            let _ = write!(text, "，视口 {vw}x{vh}");
            if scaled || (iw > 0 && (iw - vw).abs() <= 2) {
                text.push_str("，1:1 像素可直接用于 click/drag");
            } else if iw > 0 && ih > 0 {
                let ratio = iw as f64 / vw as f64;
                let _ = write!(text, "，图 {iw}x{ih}，坐标需除以 {ratio:.2}");
            }
        }
        text.push('）');
        let mut out = json!({
            "ok": true,
            "image": guest,
            "text": text,
        });
        if vw > 0 && vh > 0 {
            out["viewport_width"] = json!(vw);
            out["viewport_height"] = json!(vh);
        }
        if iw > 0 && ih > 0 {
            out["image_width"] = json!(iw);
            out["image_height"] = json!(ih);
        }
        attach_page_meta(
            &mut out,
            &data,
            target
                .tab
                .or_else(|| data.get("tabId").and_then(Value::as_i64)),
        );
        Ok(out)
    }

    fn act_hover(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if sel.is_empty() {
            return Err("缺少参数 selector（或 @eN 引用）".into());
        }
        let data = self.call(
            "hover",
            with_target(json!({ "target": sel }), target),
            DEFAULT_TIMEOUT_MS,
        )?;
        let tag = str_field(&data, "tag");
        let label = crate::text::cap(&str_field(&data, "label"), 80);
        let text = if tag.is_empty() {
            format!("已悬停 {sel}")
        } else {
            format!("已悬停 <{tag}> {label}")
        };
        let mut out = json!({ "ok": true, "text": text });
        if let Some(t) = target.tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_select(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if sel.is_empty() {
            return Err("缺少参数 selector（或 @eN 引用）".into());
        }
        let value = a.get("value").and_then(Value::as_str).unwrap_or("");
        let data = self.call(
            "select",
            with_target(json!({ "target": sel, "value": value }), target),
            DEFAULT_TIMEOUT_MS,
        )?;
        let label = str_field(&data, "label");
        let mut out = json!({
            "ok": true,
            "text": format!("已在 {sel} 选择 {label}（{value}）"),
        });
        if let Some(t) = target.tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_wait_text(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let text = a.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() {
            return Err("缺少参数 text".into());
        }
        let secs = a
            .get("timeout")
            .and_then(Value::as_i64)
            .unwrap_or(10)
            .clamp(1, 120);
        let timeout_ms = (secs as u64) * 1000;
        let data = self.call(
            "wait_text",
            with_target(json!({ "text": text, "timeout": timeout_ms }), target),
            timeout_ms + 5_000,
        )?;
        let elapsed = data.get("elapsedMs").and_then(Value::as_i64).unwrap_or(0);
        let mut out = json!({
            "ok": true,
            "text": format!("已出现文本「{text}」（{elapsed}ms）"),
        });
        attach_page_meta(&mut out, &data, target.tab);
        Ok(out)
    }

    fn act_wait_selector(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if sel.is_empty() {
            return Err("缺少参数 selector".into());
        }
        let state = a.get("state").and_then(Value::as_str).unwrap_or("visible");
        let secs = a
            .get("timeout")
            .and_then(Value::as_i64)
            .unwrap_or(10)
            .clamp(1, 120);
        let timeout_ms = (secs as u64) * 1000;
        let data = self.call(
            "wait_selector",
            with_target(
                json!({ "selector": sel, "state": state, "timeout": timeout_ms }),
                target,
            ),
            timeout_ms + 5_000,
        )?;
        let elapsed = data.get("elapsedMs").and_then(Value::as_i64).unwrap_or(0);
        let mut out = json!({
            "ok": true,
            "text": format!("选择器 {sel} 已 {state}（{elapsed}ms）"),
        });
        attach_page_meta(&mut out, &data, target.tab);
        Ok(out)
    }

    fn act_back(&self, target: Target<'_>) -> Result<Value, String> {
        let data = self.call("back", with_target(json!({}), target), LONG_TIMEOUT_MS)?;
        let mut out = json!({
            "ok": true,
            "text": "已后退",
        });
        attach_page_meta(
            &mut out,
            &data,
            data.get("id").and_then(Value::as_i64).or(target.tab),
        );
        Ok(out)
    }

    fn act_forward(&self, target: Target<'_>) -> Result<Value, String> {
        let data = self.call("forward", with_target(json!({}), target), LONG_TIMEOUT_MS)?;
        let mut out = json!({
            "ok": true,
            "text": "已前进",
        });
        attach_page_meta(
            &mut out,
            &data,
            data.get("id").and_then(Value::as_i64).or(target.tab),
        );
        Ok(out)
    }

    fn act_reload(&self, target: Target<'_>) -> Result<Value, String> {
        let data = self.call("reload", with_target(json!({}), target), LONG_TIMEOUT_MS)?;
        let mut out = json!({
            "ok": true,
            "text": "已刷新",
        });
        attach_page_meta(
            &mut out,
            &data,
            data.get("id").and_then(Value::as_i64).or(target.tab),
        );
        Ok(out)
    }

    fn act_press(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let key = a.get("key").and_then(Value::as_str).unwrap_or("").trim();
        if key.is_empty() {
            return Err("缺少参数 key".into());
        }
        let mut params = json!({ "key": key });
        if let Some(sel) = a
            .get("selector")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            params["target"] = json!(sel);
        }
        let _ = self.call("press", with_target(params, target), DEFAULT_TIMEOUT_MS)?;
        let mut out = json!({
            "ok": true,
            "text": format!("已按 {key}"),
        });
        if let Some(t) = target.tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_drag(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let from_coords = match (
            a.get("x1").and_then(Value::as_f64),
            a.get("y1").and_then(Value::as_f64),
        ) {
            (Some(x1), Some(y1)) => Some((x1, y1)),
            _ => a.get("from").and_then(Value::as_str).and_then(parse_coords),
        };
        let to_coords = match (
            a.get("x2").and_then(Value::as_f64),
            a.get("y2").and_then(Value::as_f64),
        ) {
            (Some(x2), Some(y2)) => Some((x2, y2)),
            _ => a.get("to").and_then(Value::as_str).and_then(parse_coords),
        };
        let Some((x1, y1)) = from_coords else {
            return Err("drag 缺少有效起点坐标（如 drag 100,200 320,200 或 x1/y1）".into());
        };
        let Some((x2, y2)) = to_coords else {
            return Err("drag 缺少有效终点坐标（如 drag 100,200 320,200 或 x2/y2）".into());
        };
        let mut params = json!({ "x1": x1, "y1": y1, "x2": x2, "y2": y2 });
        if let Some(steps) = a.get("steps").and_then(Value::as_u64) {
            params["steps"] = json!(steps.clamp(4, 40));
        }
        let data = self.call("drag", with_target(params, target), DEFAULT_TIMEOUT_MS)?;
        let tag = str_field(&data, "tag");
        let label = crate::text::cap(&str_field(&data, "label"), 60);
        let drop_tag = str_field(&data, "dropTag");
        let drop_label = crate::text::cap(&str_field(&data, "dropLabel"), 40);
        let mut text = if tag.is_empty() {
            format!("已拖拽 ({x1}, {y1}) -> ({x2}, {y2})")
        } else {
            format!("已拖拽 ({x1}, {y1}) -> ({x2}, {y2}) <{tag}> {label}")
        };
        if !drop_tag.is_empty() {
            let _ = write!(text, " → 落点 <{drop_tag}> {drop_label}");
        }
        let mut out = json!({ "ok": true, "text": text });
        attach_page_meta(&mut out, &data, target.tab);
        Ok(out)
    }

    fn act_find_elements(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let sel = a
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if sel.is_empty() {
            return Err("缺少参数 selector".into());
        }
        // 走 content.js 原生 querySelectorAll（不走 eval / new Function，彻底绕开 CSP unsafe-eval），
        // 并由 background.js 自动汇总跨域 iframe 内的匹配元素与顶层视口坐标。
        let res = self.call(
            "find_elements",
            with_target(json!({ "selector": sel, "limit": 20 }), target),
            DEFAULT_TIMEOUT_MS,
        )?;
        let count = res.get("count").and_then(Value::as_i64).unwrap_or(0);
        let items = res
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut text = format!("匹配到 {count} 个（列前 {} 个）：", items.len());
        for it in &items {
            let frame_tag = it
                .get("frameId")
                .and_then(Value::as_i64)
                .map(|fid| format!(" [iframe #{fid}]"))
                .unwrap_or_default();
            let _ = write!(
                text,
                "\n  [{}] <{}> {}  {}x{} @ {},{} {}{}",
                it.get("i").and_then(Value::as_i64).unwrap_or(0),
                str_field(it, "tag"),
                crate::text::cap(&str_field(it, "text"), 60),
                it.get("w").and_then(Value::as_i64).unwrap_or(0),
                it.get("h").and_then(Value::as_i64).unwrap_or(0),
                it.get("x").and_then(Value::as_i64).unwrap_or(0),
                it.get("y").and_then(Value::as_i64).unwrap_or(0),
                if it.get("visible").and_then(Value::as_bool).unwrap_or(false) {
                    "可见"
                } else {
                    "不可见"
                },
                frame_tag,
            );
        }
        let mut out = json!({ "ok": true, "text": text });
        if let Some(t) = target.tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_js(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let script = a.get("script").and_then(Value::as_str).unwrap_or("");
        if script.trim().is_empty() {
            return Err("缺少参数 script".into());
        }
        let secs = a
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(25)
            .clamp(1, 60);
        let inner_ms = secs * 1000;
        let data = match self.call(
            "eval",
            with_target(
                json!({ "code": script, "world": "main", "timeoutMs": inner_ms }),
                target,
            ),
            inner_ms + 5_000,
        ) {
            Ok(v) => v,
            Err(e) => {
                if e.contains("超时") || e.contains("timeout") || e.contains("EVAL_TIMEOUT") {
                    return Err(format!(
                        "{e}\n恢复建议：如该标签页脚本卡死，可先 reload；仍无响应则 close_tab 后用 new_tab 重新打开，或调大超时秒数（agent browser js '<代码>' <1..60>）。"
                    ));
                }
                return Err(e);
            }
        };
        let is_undef = data
            .get("undefined")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut body = if is_undef {
            "（没有返回值）".to_string()
        } else {
            match data.get("result") {
                None | Some(Value::Null) => "（没有返回值）".to_string(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            }
        };
        if body.chars().count() > TEXT_MAX_CHARS {
            body = crate::text::cap(&body, TEXT_MAX_CHARS);
            body.push_str("\n…（已截断）");
        }
        let mut out = json!({
            "ok": true,
            "text": format!("JS 返回：\n{body}"),
        });
        if let Some(t) = target.tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_upload(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let mut raw_paths: Vec<String> = a
            .get("paths")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if raw_paths.is_empty() {
            let single = a
                .get("path")
                .or_else(|| a.get("file"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !single.is_empty() {
                raw_paths.push(single.to_string());
            }
        }
        if raw_paths.is_empty() {
            return Err("缺少文件路径参数 path（用法：agent browser upload [<@eN|选择器>] <文件1> [文件2…]）".into());
        }
        let sel = a
            .get("selector")
            .or_else(|| a.get("target"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let mut staged = Vec::with_capacity(raw_paths.len());
        let mut names = Vec::with_capacity(raw_paths.len());
        let mut total_size: u64 = 0;
        for p in &raw_paths {
            let (stage_id, filename, mime_type, size) =
                self.hub.stage_file(std::path::Path::new(p))?;
            total_size = total_size.saturating_add(size);
            names.push(filename.clone());
            staged.push(json!({
                "stageId": stage_id,
                "filename": filename,
                "mimeType": mime_type,
            }));
        }
        let mut upload_params = json!({
            "target": sel,
            "files": staged,
        });
        if let Some(first) = staged.first() {
            upload_params["stageId"] = first["stageId"].clone();
            upload_params["filename"] = first["filename"].clone();
            upload_params["mimeType"] = first["mimeType"].clone();
        }
        let data = self.call("upload", with_target(upload_params, target), 120_000)?;
        let kb = total_size.div_ceil(1024);
        let target_note = if sel.is_empty() {
            String::new()
        } else {
            format!("（目标 {sel}）")
        };
        let text = if names.len() == 1 {
            format!(
                "已上传文件「{}」（{kb} KB）到上传控件{target_note}",
                names[0]
            )
        } else {
            format!(
                "已按顺序上传 {} 个文件（{}，共 {kb} KB）到上传控件{target_note}",
                names.len(),
                names.join("、")
            )
        };
        let mut out = json!({
            "ok": true,
            "filename": names[0],
            "filenames": names,
            "count": names.len(),
            "size": total_size,
            "text": text,
        });
        attach_page_meta(&mut out, &data, target.tab);
        Ok(out)
    }

    fn act_new_tab(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let raw = a.get("url").and_then(Value::as_str).unwrap_or("").trim();
        let dest = if raw.is_empty() {
            "about:blank".to_string()
        } else {
            normalize_url(raw).ok_or_else(|| format!("只支持 http/https：{raw}"))?
        };
        let session_only = Target {
            tab: None,
            session: target.session,
            fast: target.fast,
        };
        let data = self.call(
            "tab_new",
            with_target(
                json!({ "url": dest, "wait": dest != "about:blank" }),
                session_only,
            ),
            LONG_TIMEOUT_MS,
        )?;
        let opened = data.get("id").and_then(Value::as_i64).unwrap_or(0);
        let url = str_field(&data, "url");
        let title = str_field(&data, "title");
        let total = self
            .call(
                "tabs",
                with_target(json!({}), session_only),
                DEFAULT_TIMEOUT_MS,
            )
            .ok()
            .and_then(|v| v.as_array().map(Vec::len))
            .unwrap_or(1);
        Ok(json!({
            "ok": true,
            "opened": opened,
            "tab": opened,
            "tabs": total,
            "url": url,
            "title": title,
        }))
    }

    fn act_list_tabs(&self, target: Target<'_>) -> Result<Value, String> {
        let session_only = Target {
            tab: None,
            session: target.session,
            fast: target.fast,
        };
        let data = self.call(
            "tabs",
            with_target(json!({}), session_only),
            DEFAULT_TIMEOUT_MS,
        )?;
        let raw_list = data.as_array().cloned().unwrap_or_default();
        let list: Vec<Value> = raw_list
            .iter()
            .map(|t| {
                let is_current = t
                    .get("isCurrent")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| t.get("active").and_then(Value::as_bool).unwrap_or(false));
                json!({
                    "id": t.get("id").and_then(Value::as_i64).unwrap_or(0),
                    "url": str_field(t, "url"),
                    "title": str_field(t, "title"),
                    "current": is_current,
                })
            })
            .collect();
        Ok(json!({
            "ok": true,
            "tabs": list.len(),
            "list": list,
        }))
    }

    fn act_switch_tab(&self, a: &Value, target: Target<'_>) -> Result<Value, String> {
        let id = a
            .get("tab")
            .and_then(Value::as_i64)
            .ok_or_else(|| "缺少参数 tab".to_string())?;
        let data = self.call(
            "tab_switch",
            with_target(
                json!({ "tabId": id }),
                Target {
                    tab: None,
                    session: target.session,
                    fast: target.fast,
                },
            ),
            DEFAULT_TIMEOUT_MS,
        )?;
        Ok(json!({
            "ok": true,
            "tab": data.get("id").and_then(Value::as_i64).unwrap_or(id),
            "url": str_field(&data, "url"),
            "title": str_field(&data, "title"),
        }))
    }

    fn act_close_tab(&self, target: Target<'_>) -> Result<Value, String> {
        let data = self.call(
            "tab_close",
            with_target(json!({}), target),
            DEFAULT_TIMEOUT_MS,
        )?;
        let closed = data
            .get("closedTabId")
            .and_then(Value::as_i64)
            .or(target.tab)
            .unwrap_or(0);
        let session_only = Target {
            tab: None,
            session: target.session,
            fast: target.fast,
        };
        let remaining = self
            .call(
                "tabs",
                with_target(json!({}), session_only),
                DEFAULT_TIMEOUT_MS,
            )
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let cur = remaining
            .iter()
            .find(|t| t.get("isCurrent").and_then(Value::as_bool) == Some(true))
            .or_else(|| {
                remaining
                    .iter()
                    .find(|t| t.get("active").and_then(Value::as_bool) == Some(true))
            })
            .or_else(|| remaining.first());
        let cur_id = cur
            .and_then(|t| t.get("id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let cur_url = cur.map(|t| str_field(t, "url")).unwrap_or_default();
        let cur_title = cur.map(|t| str_field(t, "title")).unwrap_or_default();
        Ok(json!({
            "ok": true,
            "closed": closed,
            "tabs": remaining.len(),
            "tab": cur_id,
            "url": cur_url,
            "title": cur_title,
        }))
    }

    fn eval_main(&self, code: &str, target: Target<'_>, timeout_ms: u64) -> Result<Value, String> {
        let data = self.call(
            "eval",
            with_target(json!({ "code": code, "world": "main" }), target),
            timeout_ms,
        )?;
        Ok(data.get("result").cloned().unwrap_or(Value::Null))
    }
}

#[derive(Clone, Copy)]
struct Target<'a> {
    tab: Option<i64>,
    session: Option<&'a str>,
    fast: bool,
}

impl BrowserApi for PilotBrowser {
    fn describe(&self) -> String {
        self.hub.describe()
    }

    fn execute(&self, action_json: &str) -> Result<String, String> {
        let a: Value =
            serde_json::from_str(action_json).map_err(|e| format!("浏览器动作不是 JSON: {e}"))?;
        let name = a.get("action").and_then(Value::as_str).unwrap_or("");
        if name == "__cancel" {
            self.cancelled.store(true, Ordering::Relaxed);
            return Ok(json!({ "ok": true, "text": "已请求取消" }).to_string());
        }
        self.cancelled.store(false, Ordering::Relaxed);
        let out = match self.run(name, &a) {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "text": e }),
        };
        Ok(out.to_string())
    }
}

fn with_target(mut params: Value, target: Target<'_>) -> Value {
    if let Some(obj) = params.as_object_mut() {
        if let Some(id) = target.tab {
            obj.insert("tabId".to_string(), json!(id));
        }
        if let Some(s) = target.session {
            obj.insert("session".to_string(), json!(s));
        }
        if target.fast {
            obj.insert("fast".to_string(), json!(true));
        }
    }
    params
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn attach_page_meta(out: &mut Value, data: &Value, tab: Option<i64>) {
    let url = str_field(data, "url");
    if !url.is_empty() {
        out["url"] = json!(url);
    }
    let title = str_field(data, "title");
    if !title.is_empty() {
        out["title"] = json!(title);
    }
    if let Some(t) = tab {
        out["tab"] = json!(t);
    }
}

fn parse_coords(raw: &str) -> Option<(f64, f64)> {
    let s = raw.trim();
    let (xs, ys) = s.split_once(',')?;
    let x: f64 = xs.trim().parse().ok()?;
    let y: f64 = ys.trim().parse().ok()?;
    if x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0 {
        Some((x, y))
    } else {
        None
    }
}

fn normalize_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let http_prefix = format!("{SCHEME_HTTP}://");
    let https_prefix = format!("{SCHEME_HTTPS}://");
    if s.starts_with(&http_prefix) || s.starts_with(&https_prefix) {
        return Some(s.to_string());
    }
    if s.contains("://") {
        return None;
    }
    Some(format!("{https_prefix}{s}"))
}

fn parse_data_url(data_url: &str) -> (&'static str, &str) {
    if let Some(rest) = data_url.strip_prefix("data:") {
        if let Some((meta, b64)) = rest.split_once(";base64,") {
            let ext = if meta.contains("jpeg") || meta.contains("jpg") {
                "jpg"
            } else {
                "png"
            };
            return (ext, b64);
        }
    }
    ("png", data_url)
}

fn guess_mime_from_ext(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_base() -> String {
        format!("{SCHEME_HTTP}://127.0.0.1:8787")
    }

    fn test_shots(tag: &str) -> ShotDir {
        let dir =
            std::env::temp_dir().join(format!("agent-pilot-test-{tag}-{}", uuid::Uuid::now_v7()));
        ShotDir {
            host: dir.clone(),
            guest: dir.display().to_string(),
        }
    }

    #[test]
    fn hub_roundtrip_and_disconnect() {
        let hub = PilotHub::new();
        assert!(!hub.is_connected());
        assert!(hub.describe().contains("未连接"));

        let (conn_id, mut rx) = hub.attach();
        assert!(hub.is_connected());

        // hello
        let ack = hub.handle_incoming(conn_id, r#"{"type":"hello","version":"1.1.0"}"#);
        assert!(ack.unwrap().contains("hello_ack"));
        assert!(hub.describe().contains("v1.1.0"));
        assert!(hub.describe().contains("已连接"));

        // 模拟扩展在后台线程消费命令并回传结果
        let hub_bg = hub.clone();
        let worker = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                if let Some(raw) = rx.recv().await {
                    let cmd: Value = serde_json::from_str(&raw).unwrap();
                    assert_eq!(cmd["type"], "command");
                    assert_eq!(cmd["action"], "tabs");
                    let id = cmd["id"].as_str().unwrap();
                    let reply = json!({
                        "type": "result",
                        "id": id,
                        "ok": true,
                        "data": [{ "id": 1, "url": "about:blank", "title": "Blank", "isCurrent": true }]
                    })
                    .to_string();
                    hub_bg.handle_incoming(conn_id, &reply);
                }
            });
        });

        let cancel = AtomicBool::new(false);
        let data = hub.send_command("tabs", json!({}), 5_000, &cancel).unwrap();
        assert_eq!(data.as_array().unwrap().len(), 1);
        worker.join().unwrap();

        // 断开后状态恢复未连接
        hub.detach(conn_id);
        assert!(!hub.is_connected());
    }

    #[test]
    fn hover_select_and_wait_text_actions() {
        let browser = PilotBrowser::with_transport(
            test_shots("extra"),
            Arc::new(|action, params, _| match action {
                "hover" => {
                    assert_eq!(params["target"], "@e1");
                    Ok(json!({ "tag": "button", "label": "Menu" }))
                }
                "select" => {
                    assert_eq!(params["target"], "#country");
                    assert_eq!(params["value"], "SG");
                    Ok(json!({ "label": "Singapore" }))
                }
                "wait_text" => {
                    assert_eq!(params["text"], "Done");
                    Ok(json!({ "elapsedMs": 120 }))
                }
                other => Err(format!("unexpected {other}")),
            }),
        );

        let h: Value = serde_json::from_str(
            &browser
                .execute(r#"{"action":"hover","selector":"@e1"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(h["ok"], true);
        assert!(h["text"].as_str().unwrap().contains("已悬停"));

        let s: Value = serde_json::from_str(
            &browser
                .execute(r##"{"action":"select","selector":"#country","value":"SG"}"##)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(s["ok"], true);
        assert!(s["text"].as_str().unwrap().contains("Singapore"));

        let w: Value = serde_json::from_str(
            &browser
                .execute(r#"{"action":"wait_text","text":"Done","timeout":5}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w["ok"], true);
        assert!(w["text"].as_str().unwrap().contains("Done"));
    }

    #[test]
    fn navigate_and_tab_id_forwarding() {
        let base = local_base();
        let page_url = format!("{base}/page");
        let page_url_ret = page_url.clone();
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = calls.clone();
        let browser = PilotBrowser::with_transport(
            test_shots("nav"),
            Arc::new(move |action, params, _| {
                calls_ref.lock().unwrap().push((action.to_string(), params));
                Ok(json!({ "id": 42, "url": page_url_ret, "title": "Local Page" }))
            }),
        );

        let raw = browser
            .execute(r#"{"action":"navigate","url":"127.0.0.1:8787/page","tab":42}"#)
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["url"], page_url);
        assert_eq!(v["title"], "Local Page");
        assert_eq!(v["tab"], 42);
        assert!(v["text"].as_str().unwrap().contains("已打开"));

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "open");
        assert_eq!(
            recorded[0].1["url"],
            format!("{SCHEME_HTTPS}://127.0.0.1:8787/page")
        );
        assert_eq!(recorded[0].1["tabId"], 42);
    }

    #[test]
    fn list_and_close_tabs_match_browser_reply_shape() {
        let base = local_base();
        let tab_url = format!("{base}/a");
        let tab_url_ret = tab_url.clone();
        let browser = PilotBrowser::with_transport(
            test_shots("tabs"),
            Arc::new(move |action, _, _| match action {
                "tabs" => Ok(json!([
                    { "id": 101, "url": tab_url_ret, "title": "A", "isCurrent": true, "active": true },
                    { "id": 102, "url": "about:blank", "title": "B", "isCurrent": false, "active": false }
                ])),
                "tab_close" => Ok(json!({ "closedTabId": 102 })),
                other => Err(format!("unexpected action {other}")),
            }),
        );

        let list_raw = browser.execute(r#"{"action":"list_tabs"}"#).unwrap();
        let list_v: Value = serde_json::from_str(&list_raw).unwrap();
        assert_eq!(list_v["ok"], true);
        assert_eq!(list_v["tabs"], 2);
        let reply = crate::browser_reply::tab_reply("list_tabs", &list_v).unwrap();
        assert!(reply.contains(&format!("[101] A — {tab_url}  ← 当前")));
        assert!(reply.contains("[102] 空白页"));

        let close_raw = browser
            .execute(r#"{"action":"close_tab","tab":102}"#)
            .unwrap();
        let close_v: Value = serde_json::from_str(&close_raw).unwrap();
        assert_eq!(close_v["ok"], true);
        assert_eq!(close_v["closed"], 102);
        let close_reply = crate::browser_reply::tab_reply("close_tab", &close_v).unwrap();
        assert!(close_reply.contains("已关掉标签 102"));
    }

    #[test]
    fn screenshot_decodes_and_writes_file() {
        let base = local_base();
        let shots = test_shots("shot");
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nfake");
        let data_url = format!("data:image/png;base64,{b64}");
        let page_url = base;
        let browser = PilotBrowser::with_transport(
            shots.clone(),
            Arc::new(move |action, _, _| {
                assert_eq!(action, "screenshot");
                Ok(json!({
                    "tabId": 7,
                    "url": page_url,
                    "title": "Ex",
                    "dataUrl": data_url,
                }))
            }),
        );

        let raw = browser.execute(r#"{"action":"screenshot"}"#).unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], true);
        let img = v["image"].as_str().unwrap();
        assert!(img.ends_with(".png"));
        let written = std::fs::read(img).unwrap();
        assert_eq!(written, b"\x89PNG\r\n\x1a\nfake");
        let _ = std::fs::remove_dir_all(&shots.host);
    }

    #[test]
    fn get_readable_falls_back_to_html_command_when_eval_fails() {
        let browser = PilotBrowser::with_transport(
            test_shots("readable"),
            Arc::new(|action, _, _| match action {
                "eval" => Err("EVAL_TRUSTED_TYPES".into()),
                "html" => Ok(
                    json!({ "html": "<html><body><article><p>Hello World</p></article></body></html>" }),
                ),
                other => Err(format!("unexpected {other}")),
            }),
        );

        let raw = browser.execute(r#"{"action":"get_readable"}"#).unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["html"].as_str().unwrap().contains("Hello World"));
    }

    #[test]
    fn set_user_agent_returns_clear_error() {
        let browser =
            PilotBrowser::with_transport(test_shots("ua"), Arc::new(|_, _, _| Ok(Value::Null)));
        let raw = browser
            .execute(r#"{"action":"set_user_agent","user_agent":"mobile"}"#)
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["text"].as_str().unwrap().contains("内置本机 Chrome 扩展"));
    }

    #[test]
    fn session_is_forwarded_and_blank_session_omitted() {
        let base = local_base();
        let page_url = format!("{base}/s");
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = calls.clone();
        let browser = PilotBrowser::with_transport(
            test_shots("session"),
            Arc::new(move |action, params, _| {
                calls_ref.lock().unwrap().push((action.to_string(), params));
                match action {
                    "open" => Ok(json!({ "id": 88, "url": page_url, "title": "S" })),
                    "snapshot" => Ok(json!({ "formatted": "ok" })),
                    "tabs" => Ok(
                        json!([{ "id": 88, "url": "about:blank", "title": "S", "isCurrent": true }]),
                    ),
                    "tab_close" => Ok(json!({ "closedTabId": 88 })),
                    other => Err(format!("unexpected {other}")),
                }
            }),
        );

        let _ = browser
            .execute(r#"{"action":"navigate","session":" agent-a ","url":"127.0.0.1:8787/s"}"#)
            .unwrap();
        let _ = browser
            .execute(r#"{"action":"get_backbone","session":"agent-a"}"#)
            .unwrap();
        let _ = browser
            .execute(r#"{"action":"list_tabs","session":"agent-a"}"#)
            .unwrap();
        let _ = browser
            .execute(r#"{"action":"close_tab","session":"agent-a"}"#)
            .unwrap();
        let _ = browser
            .execute(r#"{"action":"get_backbone","session":"   "}"#)
            .unwrap();

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded[0].0, "open");
        assert_eq!(recorded[0].1["session"], "agent-a");
        assert_eq!(recorded[1].0, "snapshot");
        assert_eq!(recorded[1].1["session"], "agent-a");
        assert_eq!(recorded[2].0, "tabs");
        assert_eq!(recorded[2].1["session"], "agent-a");
        assert_eq!(recorded[3].0, "tab_close");
        assert_eq!(recorded[3].1["session"], "agent-a");
        assert_eq!(recorded[4].0, "tabs");
        assert_eq!(recorded[4].1["session"], "agent-a");
        assert_eq!(recorded[5].0, "snapshot");
        assert!(recorded[5].1.get("session").is_none());
    }

    #[test]
    fn sync_extension_dir_writes_files_and_build_info() {
        let dir = std::env::temp_dir().join(format!("agent-ext-sync-{}", uuid::Uuid::now_v7()));
        let hash = sync_extension_dir(&dir).unwrap();
        assert_eq!(hash.len(), 16);
        assert!(dir.join("manifest.json").is_file());
        assert!(dir.join("background.js").is_file());
        assert!(dir.join("content.js").is_file());
        assert!(dir.join("sidepanel.html").is_file());
        let info: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("build_info.json")).unwrap())
                .unwrap();
        assert_eq!(info["hash"], hash);
        let bg = std::fs::read_to_string(dir.join("background.js")).unwrap();
        assert!(
            bg.contains(&hash),
            "background.js should have baked build hash"
        );
        assert!(!bg.contains("__AAB_BUILD_HASH__"));

        // 第二次同步是幂等快路径
        let hash2 = sync_extension_dir(&dir).unwrap();
        assert_eq!(hash2, hash);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hub_triggers_reload_once_on_hash_mismatch() {
        let hub = PilotHub::new();
        hub.set_expected_hash("newhash000000001".to_string());
        let expected_ver = bundled_extension_version();

        let (conn1, _rx1) = hub.attach();
        let reply1 = hub
            .handle_incoming(
                conn1,
                r#"{"type":"hello","version":"1.2.0","hash":"oldhash"}"#,
            )
            .unwrap();
        let v1: Value = serde_json::from_str(&reply1).unwrap();
        assert_eq!(v1["type"], "reload");
        assert_eq!(v1["hash"], "newhash000000001");

        // 短时间内哪怕旧哈希又连上来，也不会陷入无限重载循环
        let (conn2, _rx2) = hub.attach();
        let reply2 = hub
            .handle_incoming(
                conn2,
                r#"{"type":"hello","version":"1.2.0","hash":"oldhash"}"#,
            )
            .unwrap();
        let v2: Value = serde_json::from_str(&reply2).unwrap();
        assert_eq!(v2["type"], "hello_ack");

        // 新哈希 + 新版本连上后直接通过且 status 标记 up_to_date = true
        let (conn3, _rx3) = hub.attach();
        let hello3 = json!({
            "type": "hello",
            "version": expected_ver,
            "hash": "newhash000000001",
        })
        .to_string();
        let reply3 = hub.handle_incoming(conn3, &hello3).unwrap();
        let v3: Value = serde_json::from_str(&reply3).unwrap();
        assert_eq!(v3["type"], "hello_ack");
        assert_eq!(hub.status()["up_to_date"], true);

        // 旧版扩展（如 v1.4.0）即使读了新磁盘上的 build_info.json 上报了相同 hash，
        // 只要 version 落后，依然会触发 reload 且 up_to_date = false
        let hub2 = PilotHub::new();
        hub2.set_expected_hash("newhash000000001".to_string());
        let (c_old, _rx_old) = hub2.attach();
        let reply_old = hub2
            .handle_incoming(
                c_old,
                r#"{"type":"hello","version":"1.4.0","hash":"newhash000000001"}"#,
            )
            .unwrap();
        let v_old: Value = serde_json::from_str(&reply_old).unwrap();
        assert_eq!(v_old["type"], "reload");
        assert_eq!(hub2.status()["up_to_date"], false);
    }

    #[test]
    fn click_parses_xy_string_selector_and_explicit_xy() {
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = calls.clone();
        let browser = PilotBrowser::with_transport(
            test_shots("click_xy"),
            Arc::new(move |action, params, _| {
                calls_ref.lock().unwrap().push((action.to_string(), params));
                Ok(json!({ "tag": "button", "label": "确定" }))
            }),
        );

        let r1: Value = serde_json::from_str(
            &browser
                .execute(r#"{"action":"click","selector":"735,695"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(r1["ok"], true);
        assert!(r1["text"].as_str().unwrap().contains("(735, 695)"));

        let r2: Value = serde_json::from_str(
            &browser
                .execute(r#"{"action":"click","x":120,"y":340,"wait_ms":300}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(r2["ok"], true);

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, "click");
        assert_eq!(recorded[0].1["x"], 735.0);
        assert_eq!(recorded[0].1["y"], 695.0);
        assert!(recorded[0].1.get("target").is_none());
        assert_eq!(recorded[1].0, "click");
        assert_eq!(recorded[1].1["x"], 120.0);
        assert_eq!(recorded[1].1["y"], 340.0);
        assert_eq!(recorded[1].1["waitMs"], 300);
    }
}
