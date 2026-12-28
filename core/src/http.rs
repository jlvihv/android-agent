//! HTTP / SSE / WebSocket 服务。
//!
//! 前端与 API **同源**（决策 D3），所以不需要 CORS，且 `http://127.0.0.1`
//! 是 secure context —— `crypto.subtle`、Service Worker 都能用。

use std::convert::Infallible;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path as UrlPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::Provider;
use crate::sse;
use crate::state::{same_secret, AppState, Command, Event, VERSION};
use crate::Core;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/workdir", get(workdir_get).post(workdir_set))
        .route("/api/workdir/list", get(workdir_list))
        .route("/api/schedules", get(list_schedules).post(create_schedule))
        .route(
            "/api/schedules/{id}",
            post(update_schedule).delete(delete_schedule),
        )
        .route("/api/schedules/{id}/toggle", post(toggle_schedule))
        .route("/api/schedules/{id}/run", post(run_schedule_now))
        .route("/api/schedule", post(schedule_cli))
        .route("/api/memories", get(list_memories))
        .route("/api/memory/cli", post(memory_cli))
        .route("/api/memory/sync", post(sync_memories))
        .route("/api/command", post(post_command))
        .route("/api/linux", post(bash_run))
        .route("/api/procs", get(list_procs))
        .route("/api/pair", post(pair))
        .route("/api/pairing", get(pairing_info))
        .route("/api/alpine", get(alpine_status))
        .route("/api/alpine/upgrade", post(alpine_upgrade))
        .route("/api/browser", get(browser_help).post(browser_action))
        .route("/api/browser/help", get(browser_help))
        .route("/api/browser/ws", get(browser_ws_upgrade))
        .route("/api/browser/status", get(browser_status))
        .route("/api/browser/upload-file/{id}", get(browser_upload_file))
        .route("/api/desktop/status", get(desktop_status))
        .route("/api/desktop/start", post(desktop_start))
        .route("/api/desktop/stop", post(desktop_stop))
        .route("/api/desktop/chrome", post(desktop_chrome))
        .route("/api/desktop/ws", get(desktop_ws_upgrade))
        .route("/api/weather", post(weather_run))
        // HTML → 正文（`agent readable`）。请求体就是 HTML 本身，不包 JSON
        .route("/api/readable", post(readable_run))
        .route("/api/mcp", post(mcp_run))
        .route("/api/mcp/servers", get(mcp_servers).post(save_mcp_server))
        .route("/api/mcp/servers/delete", post(delete_mcp_server))
        .route("/api/mcp/servers/enabled", post(set_mcp_enabled))
        .route("/api/skills", get(list_skills))
        .route("/api/usage", get(usage_summary))
        .route("/api/skills/enabled", post(set_skill_enabled))
        // 收藏的页面（AI 在沙箱里做的网页）：抽屉里列出来、点一下直达。
        // 只存沙箱绝对路径 + 标题，不存 URL（见 db.rs 的 favorites 表）
        .route("/api/favorites", get(list_favorites).post(save_favorite))
        .route("/api/favorites/delete", post(delete_favorite))
        // 看一眼工作目录（`agent files`）—— 只读，不动任何文件
        .route("/api/files", post(list_files))
        // 手机系统能力（闹钟 / 短信 / 日历 / 联系人 / 定位 / 剪贴板…）。
        // 沙箱里的 `agent <设备命令>` 走它（见 `phone` 模块）。
        .route("/api/device", post(device_command))
        // 特权 Android 命令（`agent shizuku`）。和 /api/device 并排但**不是一条路**：
        // 那是 App 自己的身份，这是 adb/root 身份（见 core/src/shizuku.rs）
        .route("/api/shizuku", post(shizuku_run))
        .route("/api/websearch", post(web_search))
        .route("/api/websearch/config", get(search_config))
        // 回合跑完弹不弹系统通知（桌面宿主模式）。手机上这个开关没有意义
        // （壳自己会发），`available()` 为假时 POST 会明确拒绝
        .route("/api/notify", get(notify_config).post(set_notify_config))
        .route("/api/edit", post(edit_file))
        .route("/api/llm", post(set_llm))
        .route("/api/models", get(get_models))
        .route("/api/providers", get(list_providers))
        .route(
            "/api/providers/{id}",
            post(save_provider).delete(delete_provider),
        )
        .route("/api/providers/{id}/api-style", post(set_api_style))
        .route("/api/model", post(set_model))
        .route(
            "/api/attachment",
            // 附件是真文件（PDF 可能几十 MB），默认 2MB 的 body 限制
            // 在它进 handler 之前就 413 了
            post(upload_attachment).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/attachment/{id}", get(get_attachment))
        .route("/api/part", get(get_part))
        .route("/api/stop", post(stop_turn))
        .route("/api/chat", post(chat))
        .route("/api/session", get(get_session))
        .route("/api/session/stream", get(session_stream))
        .route("/api/debug/state", get(debug_state))
        .route("/api/debug/request", get(debug_request))
        .route("/api/debug/tools", get(debug_tools))
        .route("/api/debug/system-prompt", post(debug_set_system_prompt))
        .route("/api/sessions", get(list_sessions).post(new_session))
        .route("/api/search", get(search_sessions))
        .route("/api/sessions/rename", post(rename_session))
        .route("/api/sessions/delete", post(delete_session))
        .route("/api/sessions/read", post(mark_session_read))
        .route("/api/sessions/unqueue", post(unqueue))
        .route("/api/sessions/fork", post(fork_session))
        .route("/api/remote", get(remote))
        .route("/api/remote/relay", post(set_relay))
        // 「选择机器」：这份 API **永远是本机核心**答的 —— 经隧道时隧道也把
        // `/api/machines*` 转回本机（见 `tunnel.rs`）。问的是「我这台机器能连哪些电脑」，
        // 答案在本机的库里，不在正连的那台上。
        .route("/api/machines", get(machines_list))
        .route("/api/machines/connect", post(machines_connect))
        .route("/api/machines/pair", post(machines_pair))
        .route("/api/machines/local", post(machines_local))
        .route("/api/machines/forget", post(machines_forget))
        .route("/api/reset", post(reset))
        .route("/api/device/log", post(device_log))
        .route("/api/ws", get(ws_upgrade))
        // 回合状态的 SSE 流。手机壳订阅它来刷通知栏 / 起停前台服务；它和 `/api/ws`
        // 是同一份东西（`Event` 的 JSON），只是换一个壳好读的传输（见 `turns_stream`）。
        .route("/api/turns/stream", get(turns_stream))
        .route("/auth", get(auth_login))
        .route("/sandbox/{key}", get(sandbox_root))
        .route("/sandbox/{key}/", get(sandbox_root))
        .route("/sandbox/{key}/{*path}", get(sandbox_file))
        .fallback(crate::assets::serve)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ))
        .layer(axum::middleware::from_fn(split_origins))
        .with_state(state)
}

/// 沙箱网页用的主机名（独立的源）。见下面「沙箱文件」那段的说明。
///
/// `*.localhost` 由 Chromium 直接解析到 loopback（不走 DNS），而它和
/// `127.0.0.1` 是**不同的站点**：App 的凭据 cookie 种在 `127.0.0.1` 上，
/// 这个源上的页面拿不到、也发不出带它的请求（SameSite=Strict）。
pub const SANDBOX_HOST: &str = "sandbox.localhost";

/// 沙箱网页的源（浏览器里打开沙箱文件用）。端口跟 App 同一个。
pub fn sandbox_origin(port: u16) -> String {
    format!("http://{SANDBOX_HOST}:{port}")
}

/// 这个请求是不是打到沙箱那个源上的（看 `Host` 头）。
fn is_sandbox_host(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let name = host.rsplit_once(':').map_or(host, |(h, _)| h);
    name.eq_ignore_ascii_case(SANDBOX_HOST)
}

/// 两个源分开：`sandbox.localhost` 上**只有沙箱文件**。
///
/// - 别的路径（`/api`、`/auth`、App 自己的页面）一律 404 —— 沙箱网页和
///   App 不同源，靠的就是这一条；哪天有人在这个源上种了凭据也开不了 `/api`。
/// - 沙箱文件在这里**不加** CSP sandbox（见 `sandbox_headers`）：页面有自己
///   正常的源，localStorage / IndexedDB / cookie 都能用。打到 `127.0.0.1`
///   上的沙箱文件（和 App 同源）照旧是 opaque origin。
async fn split_origins(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if !is_sandbox_host(req.headers()) {
        return next.run(req).await;
    }
    if !req.uri().path().starts_with("/sandbox/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut res = next.run(req).await;
    res.headers_mut().remove("content-security-policy");
    res
}

// ---------------------------------------------------------------------------
// 鉴权
// ---------------------------------------------------------------------------
//
// 威胁：手机上**任何**有网络权限的 App 都能连 127.0.0.1，扫一遍端口就能
// 找到核心，然后 `/api/linux` 在沙箱里跑命令 —— 沙箱挂着整个内部存储。
// 所以 `/api/*` 一律要凭据（见 `state::Auth`）：
//
// - App 的 WebView：Kotlin 打开 `/auth?t=<token>`，这里种一个 HttpOnly
//   cookie 再跳回 `/`。之后 fetch / WebSocket / <img> 都自动带上，前端
//   一行代码不用改；页面里的 JS（包括沙箱 iframe）也读不到它。
// - 沙箱里的 `agent` 命令、电脑上的调试脚本：`x-agent-token` 头。
//
// 前端的静态资源（`/`、js、css）不设防：那是公开的代码，不含任何秘密。

const AUTH_COOKIE: &str = "agent_token";
const AUTH_HEADER: &str = "x-agent-token";

/// 请求里带的凭据：先看头，再看 cookie。
fn presented_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(v) = headers.get(AUTH_HEADER).and_then(|v| v.to_str().ok()) {
        return Some(v);
    }
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == AUTH_COOKIE)
        .map(|(_, v)| v)
}

/// 这条连接是怎么进来的（`serve_conn` 给每个请求挂上，`require_auth` 看它）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// 明文 HTTP：手机自己的核心（127.0.0.1）、电脑上自己开的浏览器、局域网里的浏览器
    Plain,
    /// 局域网里的 TLS：手机 App 连电脑（只认配对时记下的证书，见 `tunnel.rs`）
    LanTls,
    /// 经中继进来的 TLS：出门在外的手机（见 `remote.rs`）
    Relay,
}

/// 服务一条连接（HTTP/1.1，带 WebSocket 升级）。**三种连接都走这里**（见 `Via`）：
/// 明文、局域网 TLS、中继 —— 界面、API、鉴权都是同一份路由，区别只在请求上挂的
/// 对端地址和 `Via`。
pub async fn serve_conn<IO>(io: IO, router: Router, peer: SocketAddr, via: Via)
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = tower::service_fn(move |mut req: http::Request<hyper::body::Incoming>| {
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        req.extensions_mut().insert(via);
        let router = router.clone();
        async move { tower::ServiceExt::oneshot(router, req).await }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(
            hyper_util::rt::TokioIo::new(io),
            hyper_util::service::TowerToHyperService::new(svc),
        )
        .with_upgrades()
        .await;
}

/// 一条刚接进来的 TCP 连接：第一个字节是 TLS 握手（0x16）就走 TLS，否则当明文 HTTP。
///
/// 一个端口两种用法：电脑上自己开浏览器还是 `http://127.0.0.1:8787`，手机 App 走 TLS。
/// 没有 TLS 身份（手机自己的核心、只听本机的电脑）就只有明文。
pub async fn accept_conn(
    s: tokio::net::TcpStream,
    peer: SocketAddr,
    router: Router,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    let _ = s.set_nodelay(true);
    if let Some(acceptor) = tls {
        let mut first = [0u8; 1];
        let is_tls = matches!(
            tokio::time::timeout(Duration::from_secs(10), s.peek(&mut first)).await,
            Ok(Ok(1))
        ) && first[0] == 0x16;
        if is_tls {
            match acceptor.accept(s).await {
                Ok(t) => serve_conn(t, router, peer, Via::LanTls).await,
                // 多半是对面不认这张证书（不是配对过的手机）或者半路断了
                Err(e) => tracing::debug!("{peer}: TLS 握手失败：{e}"),
            }
            return;
        }
    }
    serve_conn(s, router, peer, Via::Plain).await;
}

async fn require_auth(
    State(st): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // 沙箱文件在 handler 里核对路径上的钥匙；静态资源和 /auth 本身不设防
    // `/api/pair` 是**换**凭据的那一步（拿配对码换 token），它自己核对配对码
    if req.uri().path() == "/api/pair" && req.extensions().get::<Via>() == Some(&Via::Relay) {
        return (StatusCode::FORBIDDEN, "配对只能在局域网里做").into_response();
    }
    if !req.uri().path().starts_with("/api/") || req.uri().path() == "/api/pair" {
        return next.run(req).await;
    }
    // 每个 `/api/*` 请求都走这里：只拿 token 那一个字段（`auth()` 会连
    // `sandbox_key` 一起深拷，而这条路用不到它）。
    let Some(token) = st.token() else {
        return next.run(req).await; // 桌面开发没设 AGENT_TOKEN
    };
    // 桌面：这台电脑自己（loopback）来的不要凭据 —— 宿主模式默认对局域网开放，
    // 凭据是给局域网里的手机的；电脑上自己开浏览器还是 http://127.0.0.1:8787 直接用。
    // **手机上绝不能开**：那里别的 App 也能连 127.0.0.1（见上面「威胁」）。
    if st.trust_loopback.load(std::sync::atomic::Ordering::Relaxed)
        && req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .is_some_and(|c| c.0.ip().is_loopback())
    {
        return next.run(req).await;
    }
    if req.uri().path() == "/api/browser/ws" {
        if let Some(q) = req.uri().query() {
            let qt = q
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .find(|(k, _)| *k == "token" || *k == "t")
                .map(|(_, v)| v);
            if qt.is_some_and(|t| same_secret(t, &token)) {
                return next.run(req).await;
            }
        }
    }
    match presented_token(req.headers()) {
        Some(t) if same_secret(t, &token) => next.run(req).await,
        _ => (StatusCode::UNAUTHORIZED, "需要凭据").into_response(),
    }
}

#[derive(Deserialize)]
struct AuthQuery {
    #[serde(default)]
    t: String,
}

/// `GET /auth?t=<token>` → 种 cookie，跳回首页。App 启动时 Kotlin 打开的就是它。
///
/// 跳转是为了让地址栏里不留 token（WebView 的历史、页面的 `location` 都看不到）。
async fn auth_login(State(st): State<Arc<AppState>>, Query(q): Query<AuthQuery>) -> Response {
    // 只取一次（以前这里 `st.auth()` 调了两遍，每遍都深拷两个 `String`）
    let stored = st.token();
    let ok = match &stored {
        Some(token) => same_secret(&q.t, token),
        None => true,
    };
    if !ok {
        return (StatusCode::FORBIDDEN, "凭据不对").into_response();
    }
    let mut res = axum::response::Redirect::to("/").into_response();
    if let Some(token) = stored {
        // SameSite=Strict：别的网站发来的请求（手机浏览器里的随便一个网页）
        // 不带它。没有 Max-Age：会话 cookie，App 每次启动都会重新种。
        let c = format!("{AUTH_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict");
        if let Ok(v) = HeaderValue::from_str(&c) {
            res.headers_mut().insert(header::SET_COOKIE, v);
        }
    }
    res
}

// ---------------------------------------------------------------------------
// REST
// ---------------------------------------------------------------------------

async fn health(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let dev = st.device();
    // 优先运行时配置，回退环境变量（桌面）
    let provider = st.llm();
    // 能力判定只看缓存（health 不能联网等 models.dev）
    let capabilities = provider.as_ref().map(|p| {
        json!({
            "vision": st.cached_supports_images(p),
            "pdf": st.cached_supports_files(p),
            "apiStyle": p.api_style,
        })
    });
    // 两个都要读库（`instance_id` / 通知开关）。放到**阻塞池**一次算完：
    // 这是 worker 线程（只有 4 个），而 `Db` 内部是一把 std Mutex —— 落盘正在
    // 写大事务时直接在这里等会卡住一个 worker。
    let (instance_id, notify_done) = {
        let st2 = st.clone();
        tokio::task::spawn_blocking(move || {
            (
                st2.instance_id(),
                crate::notify::enabled(st2.db().as_deref()),
            )
        })
        .await
        .unwrap_or_default()
    };
    Json(json!({
        "ok": true,
        "version": VERSION,
        "git": crate::state::GIT,
        "port": st.port.load(std::sync::atomic::Ordering::Relaxed),
        "platform": std::env::consts::OS,
        "device": dev.map(|d| d.name()),
        // 这个核心跑在哪台机器上：界面（侧栏底栏那个小标签）靠它显示
        // 「现在连的是哪台电脑」。手机上给 `null`（本机就是这台手机，见函数注释）。
        "computer": computer_name(),
        // 这个核心的实例 id：页面据此知道「我是哪台给的」（「选择机器」里勾哪一行，
        // 见前端 `lib/machines.svelte.ts`）。经隧道时这个接口是那台电脑答的。
        "id": instance_id,
        "linux": st.linux().map(|s| json!({
            "rootfs": s.rootfs().display().to_string(),
            "host": s.is_native(),
            // 宿主模式下 rootfs 是 `/`，有信息量的是命令的 cwd
            "workspace": s.workspace().map(|w| w.display().to_string()),
            "home": s.home_dir().map(|h| h.display().to_string()),
        })),
        // 浏览器后端是谁（手机上=壳里的 WebView，桌面上=本机 Chrome / ai-browser-pilot）
        "browser": st.browser().map(|b| b.describe()),
        // 无头 Linux 自动拉起的虚拟桌面（有 VNC 时前端顶栏会出现远程桌面按钮）
        "virtualDesktop": virtual_desktop_json(&st),
        // 设备命令后端（只有手机上才是 Some —— 见 `phone` 模块）
        "phone": st.phone().map(|p| p.describe()),
        // 只报“配没配”，不泄 key
        "llm": provider.map(|p| json!({
            "name": p.name,
            "model": p.model,
            "baseUrl": p.base_url,
            "reasoningEffort": p.reasoning_effort,
        })),
        // 界面靠它决定要不要显示「文件」那个附件入口
        "capabilities": capabilities,
        // 沙箱文件的 URL 前缀要它（`/sandbox/<key>/…`）。这个接口本身要凭据，
        // 所以只有 App 自己的页面拿得到。
        "sandboxKey": st.sandbox_key(),
        // 回合跑完时弹不弹系统通知（设置页那个开关）。手机上**永远 false**：
        // 那边是壳的前台服务在发，核心再发一次就是同一个任务响两下
        "notifyDone": crate::notify::available() && notify_done,
    }))
}

/// 这台机器叫什么（macOS 是「电脑名称」，Linux 是主机名）。
///
/// **手机上刻意是 `None`**：安卓进程里的 `gethostname()` 是 `localhost`，
/// 一点信息量都没有 —— 那里「本机」的意思很明确（就是你手里这台手机），
/// 界面自己说得出来。电脑上这个名字才有用：手机可能连的是客厅那台，
/// 也可能是书房的。名字的取法和 mDNS 广播、配对码那一栏**同一个**
/// （`desktop::computer_name`），三处显示的是同一台机器。
fn computer_name() -> Option<String> {
    (std::env::consts::OS != "android").then(crate::desktop::computer_name)
}

fn expand_tilde(raw: &str, home: Option<&std::path::Path>) -> Result<std::path::PathBuf, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("路径不能为空".into());
    }
    if s == "~" {
        return home
            .map(std::path::Path::to_path_buf)
            .ok_or_else(|| "无法展开 ~：未设置家目录".into());
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return home
            .map(|h| h.join(rest))
            .ok_or_else(|| "无法展开 ~：未设置家目录".into());
    }
    Ok(std::path::PathBuf::from(s))
}

#[derive(Deserialize, Default)]
struct WorkdirGetQuery {
    #[serde(default)]
    session: Option<String>,
}

/// `GET /api/workdir[?session=...]` → 当前工作目录、家目录与是否支持切换。
async fn workdir_get(
    State(st): State<Arc<AppState>>,
    Query(q): Query<WorkdirGetQuery>,
) -> Response {
    let Some(sb) = st.linux() else {
        return Json(json!({
            "configurable": false,
            "current": Value::Null,
            "home": Value::Null,
        }))
        .into_response();
    };
    let default_dir = sb.workspace().map(|w| w.display().to_string());
    let current = match (
        sb.is_native(),
        q.session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        (true, Some(sid)) => {
            let store = st.chat.read().await;
            store
                .get(sid)
                .and_then(|s| s.workdir.clone())
                .or(default_dir)
        }
        _ => default_dir,
    };
    Json(json!({
        "configurable": sb.is_native(),
        "current": current,
        "home": sb.home_dir().map(|h| h.display().to_string()),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct WorkdirBody {
    path: String,
    #[serde(default)]
    session: Option<String>,
}

/// `POST /api/workdir { path, session? }` → 切换桌面工作目录。
///
/// 带 `session` 时只改该会话自己的 `workdir`（并在已有对话时追加一条只追加的系统提示，
/// 不动全局默认与 `meta.workdir`）；不带 `session` 时保持老行为（改全局默认并持久化）。
async fn workdir_set(State(st): State<Arc<AppState>>, Json(body): Json<WorkdirBody>) -> Response {
    let Some(sb) = st.linux() else {
        return bad_request("Linux 环境尚未就绪");
    };
    if !sb.is_native() {
        return bad_request("只有桌面原生模式支持切换工作目录");
    }
    let home = sb.home_dir();
    let target = match expand_tilde(&body.path, home.as_deref()) {
        Ok(p) => p,
        Err(e) => return bad_request(&e),
    };
    let sid = body
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(sid) = sid {
        let default_dir = sb.workspace().map(|w| w.display().to_string());
        let sb_check = sb.clone();
        let canon = match tokio::task::spawn_blocking(move || {
            sb_check
                .validate_workspace(target)
                .map(|p| p.display().to_string())
                .map_err(|e| format!("{e:#}"))
        })
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => return bad_request(&e),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
        };

        if let Err(e) = st.ensure_loaded(&sid).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
        }
        let changed = {
            let mut store = st.chat.write().await;
            let Some(sess) = store.sessions.iter_mut().find(|s| s.id == sid) else {
                return (StatusCode::NOT_FOUND, "没有这个会话").into_response();
            };
            sess.set_workdir(canon.clone(), default_dir.as_deref())
        };
        st.mark_sessions_dirty();
        st.log("info", format!("会话 {sid} 工作目录已切换为 {canon}"));
        return Json(json!({
            "ok": true,
            "configurable": true,
            "current": canon,
            "home": home.map(|h| h.display().to_string()),
            "changed": changed,
        }))
        .into_response();
    }

    let db = st.db();
    let res = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let canon = sb.set_workspace(target).map_err(|e| format!("{e:#}"))?;
        let s = canon.display().to_string();
        if let Some(db) = db {
            if let Err(e) = db.set_meta("workdir", &s) {
                tracing::warn!("保存工作目录失败: {e:#}");
            }
        }
        Ok(s)
    })
    .await;
    match res {
        Ok(Ok(current)) => {
            st.log("info", format!("工作目录已切换为 {current}"));
            Json(json!({
                "ok": true,
                "current": current,
                "home": home.map(|h| h.display().to_string()),
            }))
            .into_response()
        }
        Ok(Err(e)) => bad_request(&e),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

#[derive(Deserialize)]
struct WorkdirListQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    hidden: Option<u8>,
}

/// `GET /api/workdir/list?path=...&hidden=0|1` → 列出指定路径下的子目录（用于前端目录选择器）。
async fn workdir_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<WorkdirListQuery>,
) -> Response {
    let Some(sb) = st.linux() else {
        return bad_request("Linux 环境尚未就绪");
    };
    if !sb.is_native() {
        return bad_request("只有桌面原生模式支持浏览目录");
    }
    let home = sb.home_dir();
    let target = match q.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match expand_tilde(raw, home.as_deref()) {
            Ok(p) => p,
            Err(e) => return bad_request(&e),
        },
        None => sb
            .workspace()
            .or_else(|| home.clone())
            .unwrap_or_else(|| std::path::PathBuf::from("/")),
    };
    let show_hidden = q.hidden == Some(1);
    let home_str = home.map(|h| h.display().to_string());
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        if !target.is_dir() {
            return Err(format!("目录不存在或不是目录: {}", target.display()));
        }
        let canon = std::fs::canonicalize(&target).unwrap_or(target);
        let parent = canon.parent().map(|p| p.display().to_string());
        let rd = std::fs::read_dir(&canon)
            .map_err(|e| format!("无法读取目录 {}: {e}", canon.display()))?;
        let mut dirs: Vec<(String, String)> = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                dirs.push((name, path.display().to_string()));
            }
        }
        dirs.sort_by(|a, b| {
            a.0.to_lowercase()
                .cmp(&b.0.to_lowercase())
                .then_with(|| a.0.cmp(&b.0))
        });
        let items: Vec<Value> = dirs
            .into_iter()
            .map(|(name, path)| json!({ "name": name, "path": path }))
            .collect();
        Ok(json!({
            "path": canon.display().to_string(),
            "parent": parent,
            "home": home_str,
            "dirs": items,
        }))
    })
    .await;
    match res {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => bad_request(&e),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

async fn list_schedules(State(st): State<Arc<AppState>>) -> Response {
    match crate::schedule::list_views(&st).await {
        Ok(schedules) => Json(serde_json::json!({ "schedules": schedules })).into_response(),
        Err(e) => bad_request(&e),
    }
}

async fn create_schedule(
    State(st): State<Arc<AppState>>,
    Json(body): Json<crate::schedule::ScheduleInput>,
) -> Response {
    match crate::schedule::create(&st, body).await {
        Ok(schedule) => {
            Json(serde_json::json!({ "ok": true, "schedule": schedule })).into_response()
        }
        Err(e) => bad_request(&e),
    }
}

async fn update_schedule(
    State(st): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<crate::schedule::ScheduleInput>,
) -> Response {
    match crate::schedule::update(&st, &id, body).await {
        Ok(schedule) => {
            Json(serde_json::json!({ "ok": true, "schedule": schedule })).into_response()
        }
        Err(e) => bad_request(&e),
    }
}

#[derive(Deserialize, Default)]
struct ToggleScheduleBody {
    #[serde(default)]
    enabled: Option<bool>,
}

async fn toggle_schedule(
    State(st): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<Json<ToggleScheduleBody>>,
) -> Response {
    let enabled = body.and_then(|Json(b)| b.enabled);
    match crate::schedule::toggle(&st, &id, enabled).await {
        Ok(schedule) => {
            Json(serde_json::json!({ "ok": true, "schedule": schedule })).into_response()
        }
        Err(e) => bad_request(&e),
    }
}

async fn delete_schedule(
    State(st): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match crate::schedule::delete(&st, &id).await {
        Ok(true) => Json(serde_json::json!({ "ok": true })).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "定时任务不存在" })),
        )
            .into_response(),
        Err(e) => bad_request(&e),
    }
}

async fn run_schedule_now(
    State(st): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match crate::schedule::trigger_now(Core::from(st), &id).await {
        Ok(schedule) => {
            Json(serde_json::json!({ "ok": true, "schedule": schedule })).into_response()
        }
        Err(e) => bad_request(&e),
    }
}

#[derive(Deserialize)]
struct ScheduleCliBody {
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    session: Option<String>,
}

async fn schedule_cli(
    State(st): State<Arc<AppState>>,
    Json(body): Json<ScheduleCliBody>,
) -> Response {
    match crate::schedule::cli_run(Core::from(st), body.argv, body.session).await {
        Ok(out) => (StatusCode::OK, out).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("错误：{e}")).into_response(),
    }
}

#[derive(Deserialize)]
struct MemoryCliBody {
    #[serde(default)]
    argv: Vec<String>,
}

async fn list_memories(State(st): State<Arc<AppState>>) -> Response {
    let Some(db) = st.db() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "未启用本地数据库").into_response();
    };
    match crate::memory::list_json(&db) {
        Ok(data) => Json(data).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

async fn memory_cli(State(st): State<Arc<AppState>>, Json(body): Json<MemoryCliBody>) -> Response {
    match crate::memory::cli_run(st, body.argv).await {
        Ok(out) => (StatusCode::OK, out).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("错误：{e}")).into_response(),
    }
}

async fn sync_memories(
    State(st): State<Arc<AppState>>,
    Json(req): Json<crate::memory::SyncRequest>,
) -> Response {
    let Some(db) = st.db() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "未启用本地数据库").into_response();
    };
    match crate::memory::handle_sync(&db, req) {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

#[derive(Deserialize)]
struct CommandBody {
    cmd: Command,
}

/// 前端 → Rust → 设备。这是"人按按钮"的通路。
/// 回 `{id, ok, detail}`；带 `?format=text` 时回纯文本（`agent key / tap / swipe /
/// launch / open` 用）：成功就是 `detail`，失败写成 `错误：…`。
async fn post_command(
    State(st): State<Arc<AppState>>,
    Query(q): Query<FormatQuery>,
    Json(body): Json<CommandBody>,
) -> Response {
    let ack = dispatch(&st, body.cmd).await;
    if q.format.as_deref() != Some("text") {
        return Json(ack).into_response();
    }
    let detail = ack
        .get("detail")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .trim();
    let text = if ack.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        if detail.is_empty() {
            "完成".to_string()
        } else {
            detail.to_string()
        }
    } else {
        format!(
            "错误：{}",
            if detail.is_empty() {
                "失败了"
            } else {
                detail
            }
        )
    };
    plain(text)
}

#[derive(Deserialize)]
struct FormatQuery {
    #[serde(default)]
    format: Option<String>,
}

#[derive(Deserialize)]
struct BashBody {
    /// 要执行的命令（对应 `bash` 工具的 `command` 参数）
    command: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
struct EditBody {
    path: String,
    edits: Vec<EditItem>,
}

#[derive(Deserialize)]
struct EditItem {
    #[serde(rename = "oldText")]
    old_text: String,
    #[serde(rename = "newText")]
    new_text: String,
}

/// `POST /api/linux` → 直接在 Linux 沙箱里跑一段命令。
///
/// 绕开 LLM，方便单独测沙箱（也是前端"终端"页的接口）。
async fn bash_run(State(st): State<Arc<AppState>>, Json(body): Json<BashBody>) -> Response {
    let core = Core::from(st);
    let timeout = body
        .timeout_ms
        .map_or(crate::linux::DEFAULT_TIMEOUT, Duration::from_millis)
        .min(crate::linux::MAX_TIMEOUT);

    match core.run_linux(&body.command, timeout, None).await {
        Ok(r) => Json(json!({
            "ok": r.code == 0,
            "output": r.to_text(),
            "exit_code": r.code,
            "truncated": r.truncated,
            "full_output_path": r.full_output_path,
            "timed_out": r.timed_out,
            "signal": r.signal,
            "wall_time_seconds": (r.duration_ms as f64) / 1000.0,
        }))
        .into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")).into_response(),
    }
}

/// `GET /api/procs` → 沙箱里现在还有什么在跑（`agent ps` 的后端）。
///
/// 为什么看进程这件事得在核心侧做：只有核心记得每次运行起的是哪个 proot，
/// 而 guest 进程的 `TracerPid` 就是它 —— 凭这个才能认出**命令结束后仍活着**的
/// 常驻进程（`setsid` / `nohup` 刻意脱离的那些，父进程早就是 init 了，
/// 靠 `ps` 自己认不出来），也才能在 /proc 被 hidepid 限制的机器上诚实地说
/// 「看不见」。见 `linux::LinuxSandbox::procs`。
///
#[derive(Deserialize)]
struct PairBody {
    code: String,
}

/// `POST /api/pair` `{code}` → `{token, id, name}`：手机第一次连这台电脑时拿配对码
/// 换访问凭据（见 `desktop::Pairing`）。只有桌面宿主模式对局域网开放时才开着（别的时候 404）。
async fn pair(State(st): State<Arc<AppState>>, Json(b): Json<PairBody>) -> Response {
    let Some(p) = crate::state::cow_take(&st.pairing) else {
        return (
            StatusCode::NOT_FOUND,
            "这台电脑没开配对（宿主模式对局域网开放时才有）",
        )
            .into_response();
    };
    if let Err(e) = p.check(&b.code) {
        st.log("warn", format!("配对失败：{e}"));
        return (StatusCode::FORBIDDEN, e).into_response();
    }
    let Some(token) = st.token() else {
        return (StatusCode::CONFLICT, "核心没设凭据").into_response();
    };
    st.log("info", "一台设备配对成功");
    Json(json!({
        "token": token,
        "id": st.instance_id(),
        "name": crate::desktop::computer_name(),
        // 出门在外怎么连（证书指纹 + 中继），见 `remote.rs`
        "remote": remote_info(&st),
    }))
    .into_response()
}

fn remote_info(st: &AppState) -> Option<crate::state::RemoteInfo> {
    crate::state::cow_take(&st.remote)
}

/// `POST /api/remote/relay {addr, key}` → 让这台电脑挂到这个中继上（要凭据）。
///
/// 手机连过一台配了中继的电脑，就知道中继在哪、密钥是什么；在家连上另一台**还没配**的
/// 电脑时，把它交过来 —— 那台电脑立刻挂上去、记下来，人不用去复制密钥（见 `remote.rs`）。
/// 能调这个接口的本来就拿着这台电脑的凭据（= 能在上面跑命令），没有多给出什么。
async fn set_relay(
    State(st): State<Arc<AppState>>,
    Json(b): Json<crate::state::RelayAddr>,
) -> Response {
    let Some(host) = crate::state::cow_take(&st.relay_host) else {
        return (
            StatusCode::NOT_FOUND,
            "这个核心不挂中继（只有电脑上、对局域网开放时才有）",
        )
            .into_response();
    };
    match host.attach(b) {
        Ok(()) => Json(json!({ "remote": remote_info(&st) })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// `GET /api/remote` → 出门在外怎么连这台电脑（要凭据）。
///
/// 配对过的手机在局域网里连上时取一次：中继是后来才配的、或者换了服务器，都不用
/// 重新配对。没开（手机自己的核心、只听本机）就是 `null`。
async fn remote(State(st): State<Arc<AppState>>) -> Response {
    Json(json!({
        "id": st.instance_id(),
        "name": crate::desktop::computer_name(),
        "remote": remote_info(&st),
    }))
    .into_response()
}

/// `GET /api/pairing` → 手机上「连接电脑」要输的那个 6 位码（设置页展示，见前端
/// `PairingSection.svelte`）。
///
/// 这个码要只在核心启动时往终端打一行，后台跑的核心（`setsid` / 日志重定向到
/// 文件）就等于没地方看 —— 而后台跑恰恰是常态。
///
/// **只回给这台电脑自己（loopback）**：配对码的全部意义是「证明你人在电脑前」，
/// 从局域网里也能读到的话这一步就白做了。手机上看到的界面正好在局域网那头，
/// 拿到的就是 `available: false`，那一栏自然不显示。（局域网来的请求本来就要
/// 凭据，凭据比码更大 —— 但没必要把码也散出去。）
///
/// `available: false` 的三种情况：不是 loopback、不是宿主模式对局域网开放
/// （手机上、`AGENT_BIND=127.0.0.1`）、以及非桌面的核心 —— 设置页据此整栏不显示。
async fn pairing_info(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    let pairing = if addr.ip().is_loopback() {
        crate::state::cow_take(&st.pairing)
    } else {
        None
    };
    let Some(p) = pairing else {
        return Json(json!({ "available": false })).into_response();
    };
    Json(json!({
        "available": true,
        "code": p.code(),
        // 0 = 输错太多次，停用了（重启电脑上的核心换新码）
        "failsLeft": p.remaining(),
        "name": crate::desktop::computer_name(),
    }))
    .into_response()
}

/// `GET /api/machines` → 「选择机器」面板要的那份（见 docs/05 的 4.5）。
///
/// 面板在**哪个页面**上打开都一样：这个接口永远是本机核心答的（经隧道时隧道把
/// `/api/machines*` 转回本机，见 `tunnel.rs`），所以你会看到「自己这台机器」的
/// 配对和发现结果，而不是正连的那台的。
///
/// 返回里的 `local` 是「回到本机」要的那个地址；`platform` 让页面把第一行写成
/// 「这台手机」还是「这台电脑」（和界面其它地方同一个依据）。
async fn machines_list(State(st): State<Arc<AppState>>) -> Response {
    let Some(m) = st.machines() else {
        return no_store();
    };
    // 经中继的那几台在不在线：后台去问（有缓存，十秒内不重问），这次先用手上的。
    // 不在这里等：面板第一帧要的就是这份列表，等中继（最多 1.5 秒）就是让它晚出来
    // 那么久 —— 面板 1.5 秒轮询一次，下一次就带上了
    tokio::spawn({
        let m = m.clone();
        async move { m.refresh_presence().await }
    });
    let list: Vec<Value> = m
        .panel()
        .into_iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "host": p.host,
                "port": p.port,
                "paired": p.paired,
                "relay": p.relay,
                "current": p.current,
                "online": p.online,
            })
        })
        .collect();
    Json(json!({
        "local": {
            "url": format!("http://127.0.0.1:{}", st.port.load(std::sync::atomic::Ordering::Relaxed)),
            "platform": std::env::consts::OS,
            "name": computer_name(),
            "id": st.instance_id(),
        },
        "current": m.current_id(),
        "list": list,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct MachineBody {
    /// 要连/要配对的那台（面板上那个实例 id）
    #[serde(default)]
    id: String,
    /// 配对码（`/api/machines/pair`）
    #[serde(default)]
    code: String,
    /// 直接给地址（只给电脑用，见 `machines_pair`）
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: u16,
}

/// `POST /api/machines/connect {id}` → `{url}`：起隧道，把**页面**要导航到的地址给它。
///
/// 地址里只有一把隧道钥匙，**没有那台电脑的凭据** —— 页面上任何一个 JS（包括查看器里
/// AI 写的网页）拿着它也只能用界面，拿不到一台电脑的 shell（见 `tunnel.rs`）。
async fn machines_connect(State(st): State<Arc<AppState>>, Json(b): Json<MachineBody>) -> Response {
    let Some(m) = st.machines() else {
        return no_store();
    };
    if b.id.trim().is_empty() {
        return bad_request("没给要连哪台（id）");
    }
    match m.clone().connect(b.id.trim()).await {
        Ok(c) => Json(json!({ "url": c.page_url(), "id": c.id, "name": c.name })).into_response(),
        Err(e) => bad_request(&format!("{e:#}")),
    }
}

/// `POST /api/machines/pair {id, code}` → 和找到的那台配对（输它显示的 6 位码）。
///
/// **手机上只认 id**：页面只能点「本机在局域网里真的找到过」的那几台。`AgentHost` 每个
/// frame 都看得见（包括查看器里 AI 写的网页），能传任意地址的话，一句 JS 就能把这个
/// 界面带到别人的服务器上（见 docs/11）。电脑上没这层黍（页面就是本机核心自己发的），
/// 所以多一条「直接给 host/port」的路 —— avahi 没跑、广播工具不在时还能用。
async fn machines_pair(State(st): State<Arc<AppState>>, Json(b): Json<MachineBody>) -> Response {
    let Some(m) = st.machines() else {
        return no_store();
    };
    let code = b.code.trim();
    if code.is_empty() {
        return bad_request("配对码是空的");
    }
    let id = b.id.trim();
    let (host, port) = if !id.is_empty() {
        // 地址从**本机自己看到过的**那份里取 —— 页面传进来的字符串不直接用
        match m
            .panel()
            .into_iter()
            .find(|p| p.id == id && !p.host.is_empty())
        {
            Some(p) => (p.host, p.port),
            None => {
                return bad_request("局域网里现在看不到这台（等它出现在列表里再配对）");
            }
        }
    } else if cfg!(target_os = "android") {
        return bad_request("手机上只能连广播找得到的电脑（没有手动输入地址）");
    } else if !b.host.trim().is_empty() && b.port != 0 {
        (b.host.trim().to_string(), b.port)
    } else {
        return bad_request("没给要配对哪台（id，或者 host + port）");
    };
    match m.pair(&host, port, code).await {
        Ok(m) => {
            st.log("info", format!("配对成功：{}", m.name));
            Json(json!({ "id": m.id, "name": m.name })).into_response()
        }
        Err(e) => bad_request(&format!("配对失败：{e:#}")),
    }
}

/// `POST /api/machines/local` → `{url}`：回到本机自己的核心。
///
/// 手机上壳会自己处理这一步（`AgentHost.useLocal`，它还要重新种 cookie）；
/// 这个接口是给浏览器那条路的 —— 电脑上从一开始就在 `127.0.0.1:<端口>`，
/// 回去就是导航回那个地址。
async fn machines_local(State(st): State<Arc<AppState>>) -> Response {
    if let Some(m) = st.machines() {
        m.disconnect();
    }
    Json(json!({
        "url": format!("http://127.0.0.1:{}", st.port.load(std::sync::atomic::Ordering::Relaxed)),
    }))
    .into_response()
}

/// `POST /api/machines/forget {id}` → 忘掉一台（它不认我们的凭据了）。
async fn machines_forget(State(st): State<Arc<AppState>>, Json(b): Json<MachineBody>) -> Response {
    let Some(m) = st.machines() else {
        return no_store();
    };
    if b.id.trim().is_empty() {
        return bad_request("没给要忘掉哪台（id）");
    }
    m.forget(b.id.trim());
    st.log("info", "忘掉了一台电脑（下次要重新配对）");
    Json(json!({ "ok": true })).into_response()
}

/// 这台机器没有会话库：机器记账（配对、证书指纹）没地方放。
fn no_store() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "这台机器没有会话库，机器记账没地方放（桌面：~/.local/share/android-agent/data）",
    )
        .into_response()
}

/// 「要带 session」那句 400。
///
/// 服务端**没有**「当前会话」这个概念（那归前端地址栏 / 抽屉），所以每个
/// 需要会话 id 的接口都得自己拒绝一次「没带」。这句以前在 4 个 handler 里
/// 各写了一遍，`/api/chat`、`/api/stop`、`/api/session`、`/api/debug/request`
/// 说的却是同一件事 —— 改一处漏一处，模型和调试脚本就会看到两种说法。
///
/// `what` 是「session」还是「id」：有的接口参数叫 `?id=`，有的叫 `session`。
fn need_session(what: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        format!("要带 {what}：服务端不再有「当前会话」这个概念"),
    )
        .into_response()
}

/// 回一段 `text/plain; charset=utf-8`。
///
/// 沙箱里的 `agent` 命令（wget / curl）吃的是正文，不解析 JSON；这一族接口
/// 有十来个，以前每一处都把那个 header 元组抄一遍 —— 抄错一个字就是「正文
/// 能看、但被当成 latin-1 解码」，中文全变问号。
fn plain(text: impl Into<String>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text.into(),
    )
        .into_response()
}

fn bad_request(why: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": why }))).into_response()
}

#[derive(Deserialize)]
struct AlpineQuery {
    /// 顺手问一次官方最新版（要联网；不给就只回缓存的）
    #[serde(default)]
    check: Option<u8>,
}

/// `GET /api/alpine` → 沙箱的 Alpine 版本、最新版、升级任务的进度（设置页用）。
///
/// `available: false` = 没有可升级的 Alpine（宿主模式 / 沙箱还没起来）。
async fn alpine_status(State(st): State<Arc<AppState>>, Query(q): Query<AlpineQuery>) -> Response {
    let job = st.alpine.job();
    let Some(rootfs) = st
        .linux()
        .and_then(|sb| sb.proot_config().map(|c| c.rootfs.clone()))
    else {
        return Json(json!({ "available": false, "job": job })).into_response();
    };
    // 两次小文件读也在阻塞池里做（这个接口在升级期间会被设置页轮询）。
    let (current, arch) = {
        let rootfs = rootfs.clone();
        tokio::task::spawn_blocking(move || {
            (
                crate::alpine::installed_version(&rootfs),
                crate::alpine::arch(&rootfs),
            )
        })
        .await
        .unwrap_or((None, String::new()))
    };
    let mut check_error = None;
    let latest = if q.check == Some(1) {
        match crate::alpine::fetch_latest(&st.alpine, &arch).await {
            Ok(v) => Some(v),
            Err(e) => {
                check_error = Some(format!("{e:#}"));
                st.alpine.cached_latest()
            }
        }
    } else {
        st.alpine.cached_latest()
    };
    let upgradable = match (&latest, &current) {
        (Some(l), Some(c)) => crate::alpine::is_newer(l, c),
        _ => false,
    };
    Json(json!({
        "available": true,
        "current": current,
        "arch": arch,
        "latest": latest,
        "upgradable": upgradable,
        "checkError": check_error,
        "job": job,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct AlpineUpgradeBody {
    /// 目标版本（如 `3.24.2`）；不给就升到官方最新的稳定版
    #[serde(default)]
    to: Option<String>,
}

/// `POST /api/alpine/upgrade` → 在后台开始升级（立刻返回；进度看 `GET /api/alpine`）。
async fn alpine_upgrade(
    State(st): State<Arc<AppState>>,
    body: Option<Json<AlpineUpgradeBody>>,
) -> Response {
    let Some(sb) = st.linux() else {
        return (StatusCode::CONFLICT, "沙箱还没起来").into_response();
    };
    let (rootfs, from) = match crate::alpine::precheck(&st, &sb) {
        Ok(v) => v,
        Err(e) => return (StatusCode::CONFLICT, e).into_response(),
    };
    let to = match body.and_then(|b| b.0.to) {
        Some(v) => v,
        None => {
            match crate::alpine::fetch_latest(&st.alpine, &crate::alpine::arch(&rootfs)).await {
                Ok(v) => v,
                Err(e) => {
                    return (StatusCode::BAD_GATEWAY, format!("查不到最新版本：{e:#}"))
                        .into_response()
                }
            }
        }
    };
    if !crate::alpine::is_newer(&to, &from) {
        return (StatusCode::CONFLICT, format!("已经是 {from}，不比 {to} 旧")).into_response();
    }
    if !st.alpine.try_begin(&from, &to) {
        return (StatusCode::CONFLICT, "已经在升级了").into_response();
    }
    // **原子地**确认没有回合在跑、并进入维护态。`precheck` 那个检查到这里的
    // `fetch_latest`（联网，最长 20s）之间可能已经有回合开起来了 —— 那时
    // `set_maintenance` 只能拦之后的命令，拦不住已经在跑的 `apk`/编译。
    // 和 `begin_turn` 用同一把 `turns` 锁，之后来的回合会直接被挡（503）。
    if !st.begin_upgrade(&sb) {
        st.alpine.cancel_begin();
        return (StatusCode::CONFLICT, "有对话正在进行，等它结束再升级").into_response();
    }
    tokio::spawn(crate::alpine::run(
        st.clone(),
        sb,
        rootfs,
        from.clone(),
        to.clone(),
    ));
    Json(json!({ "ok": true, "from": from, "to": to })).into_response()
}

/// `?format=text` 直接回排好版的文字（沙箱里的 `agent ps` 就走这条，
/// 跟 `/api/websearch` 一个路数），否则回 JSON。
#[derive(Deserialize)]
struct ProcsQuery {
    #[serde(default)]
    format: Option<String>,
    /// 调用方自己所在的进程组（`agent ps` 从 `/proc/self/stat` 取）——
    /// 用来把它自己那条命令从「正在跑」里去掉。
    #[serde(default, rename = "self")]
    self_pgid: Option<i32>,
}

async fn list_procs(State(st): State<Arc<AppState>>, Query(q): Query<ProcsQuery>) -> Response {
    let Some(sb) = st.linux() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Linux 沙箱未初始化").into_response();
    };
    let report = {
        // 扫 /proc（每个进程 stat + environ）是同步阻塞 I/O：不能坐在 worker 上
        // （`agent ps` 在回合里很常调，而 worker 只有 4 个）。
        let sb = sb.clone();
        let self_pgid = q.self_pgid;
        tokio::task::spawn_blocking(move || sb.procs(self_pgid))
            .await
            .unwrap_or_default()
    };
    if q.format.as_deref() == Some("text") {
        // CLI 直接 `cat` 这段：没有结尾换行的话，下一条命令的输出会接在同一行上
        let mut text = report.to_text();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        return plain(text);
    }
    Json(json!({
        "ok": true,
        "visible": report.visible,
        "output": report.to_text(),
        "leftovers": report.leftovers,
        "running": report.running,
    }))
    .into_response()
}

/// `POST /api/browser` → 跑一个浏览器动作（`agent browser` 与外部 Agent 均走它）。
///
/// body 是动作（`{action, session?, tab?, url, selector, …}`）。也支持通过请求头
/// `X-Browser-Session` 指定会话名（body 里显式给了 `session` 时以 body 为准），
/// 不同 `session` 各自维护一只专属后台标签，方便多个 Agent 并发共用同一个浏览器。
/// 回 `text/plain`：就是给模型看的那段文字（见 `browser_text`），出错时以 `错误：`
/// 开头（CLI 据此以非 0 退出）—— 和工具结果、`agent search`、`agent mcp` 同一个写法。
/// 两个后端（手机的 WebView、电脑的内置 Chrome 扩展）回的都是 `{ok, text, url?, title?, …}`，
/// `text` 本来就是给人看的，原样透出 JSON 的话模型看到的是一串 `\n` 转义。
///
/// 为什么要有这个入口：
///
/// 1. 沙箱里的 `agent browser` 和外部 Agent 都能直接调它（批量抓、循环翻页、多 Agent 共用），
///    截图落在 /root/.browser 里能直接用别的工具处理。
/// 2. 走到一次工具调用要花一整轮 LLM（钱 + 时间），调试浏览器时不现实。
///    有个能直接打的入口，改一行 JS 就能立刻验。
async fn browser_action(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if let Some(hdr) = headers
        .get("x-browser-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(obj) = body.as_object_mut() {
            let has_session = obj
                .get("session")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_session {
                obj.insert("session".to_string(), json!(hdr));
            }
        }
    }
    let core = Core::from(st);
    let text = match core.browser(&body.to_string()).await {
        Ok(v) => browser_text(&v),
        Err(e) => format!("错误：{e:#}"),
    };
    plain(text)
}

/// `GET /api/browser` / `GET /api/browser/help` → 自描述帮助文档。
///
/// 让外部 Agent 或开发者访问一次即可知道如何调用 `POST /api/browser`，无需单独维护 Skill。
/// 默认返回适合模型直接阅读的 `text/plain`；传 `?format=json` 或 `Accept: application/json` 返回结构化 JSON。
async fn browser_help(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let want_json = q
        .get("format")
        .is_some_and(|v| v.eq_ignore_ascii_case("json"))
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("application/json") && !v.contains("text/plain"));

    #[cfg(not(target_os = "android"))]
    let (status, ext_dir) = (
        st.browser_hub.status(),
        crate::desktop::browser_extension_dir()
            .display()
            .to_string(),
    );
    #[cfg(target_os = "android")]
    let (status, ext_dir) = (
        json!({ "connected": st.browser().is_some(), "backend": "webview" }),
        String::new(),
    );

    let actions = browser_actions_schema();
    if want_json {
        return Json(json!({
            "endpoint": "POST /api/browser",
            "status_endpoint": "GET /api/browser/status",
            "help_endpoint": "GET /api/browser",
            "response_format": "text/plain (errors start with '错误：')",
            "auth": "loopback (127.0.0.1) exempt by default; pass header 'x-agent-token' if AGENT_TOKEN is set",
            "session": {
                "body_field": "session",
                "header": "X-Browser-Session",
                "description": "Each session owns an isolated background tab so multiple Agents can run concurrently without overwriting each other or the user's active tab."
            },
            "human_pacing": {
                "enabled_by_default": true,
                "opt_out_field": "fast",
                "auto_exempt": ["localhost", "127.0.0.1", "file://"]
            },
            "extension_dir": ext_dir,
            "status": status,
            "actions": actions,
        }))
        .into_response();
    }

    plain(render_browser_help_text(&status, &ext_dir, &actions))
}

fn browser_actions_schema() -> Vec<Value> {
    vec![
        json!({ "action": "navigate", "params": { "url": "string (required)" }, "desc": "在当前 session 专属后台标签打开网页（不覆盖用户正在看的页面）" }),
        json!({ "action": "get_backbone", "params": {}, "desc": "扫描页面可交互元素并返回 @e1/@e2（跨域 iframe 为 @f<id>e<N>）" }),
        json!({ "action": "click", "params": { "selector": "@eN | @f<id>e<N> | CSS | 'x,y'?", "x": "number?", "y": "number?", "wait_ms": "0..5000?" }, "desc": "点击元素或视口坐标（坐标与 @f<id>e<N> 均可穿透跨域 iframe）" }),
        json!({ "action": "drag", "params": { "from": "'x1,y1'", "to": "'x2,y2'", "x1": "number?", "y1": "number?", "x2": "number?", "y2": "number?", "steps": "4..40?" }, "desc": "按住并缓动拖拽（可穿透跨域 iframe；反爬验证码滑块仍建议人工）" }),
        json!({ "action": "hover", "params": { "selector": "@eN | CSS" }, "desc": "悬停元素（展开下拉菜单/提示）" }),
        json!({ "action": "type", "params": { "selector": "@eN | CSS", "text": "string", "submit": "bool?" }, "desc": "向输入框输入文本（短文本自动逐字拟人输入）" }),
        json!({ "action": "select", "params": { "selector": "@eN | CSS", "value": "string" }, "desc": "选择 <select> 下拉项（匹配 value 或可见文本）" }),
        json!({ "action": "press", "params": { "key": "Enter|Tab|Escape|...", "selector": "@eN | CSS?" }, "desc": "按下键盘按键" }),
        json!({ "action": "get_text", "params": { "selector": "CSS?" }, "desc": "读取整页或指定元素的纯文本（含跨域 iframe）" }),
        json!({ "action": "get_readable", "params": {}, "desc": "提取文章/文档页的主体正文（去导航和广告噪声）" }),
        json!({ "action": "scroll", "params": { "direction": "down|up|top|bottom", "amount": "px?", "selector": "CSS?" }, "desc": "滚动页面或指定容器" }),
        json!({ "action": "screenshot", "params": {}, "desc": "截取当前视口并返回本地图片路径" }),
        json!({ "action": "wait_text", "params": { "text": "string", "timeout": "1..30s?" }, "desc": "等待页面出现指定文本" }),
        json!({ "action": "wait_selector", "params": { "selector": "CSS", "state": "visible|hidden?", "timeout": "1..30s?" }, "desc": "等待选择器可见或消失" }),
        json!({ "action": "wait_for_dom_stable", "params": { "timeout": "1..30s?" }, "desc": "等待动态页面 DOM 稳定" }),
        json!({ "action": "find_elements", "params": { "selector": "CSS" }, "desc": "原生 DOM 列出匹配元素（免 eval 绕开 CSP，含跨域 iframe 顶层坐标）" }),
        json!({ "action": "back", "params": {}, "desc": "后退一页" }),
        json!({ "action": "forward", "params": {}, "desc": "前进一页" }),
        json!({ "action": "reload", "params": {}, "desc": "刷新当前页" }),
        json!({ "action": "js", "params": { "script": "string" }, "desc": "在页面主世界执行 JS（支持 await）并返回结果" }),
        json!({ "action": "new_tab", "params": { "url": "string?" }, "desc": "为当前 session 新开一只后台标签（每会话严格上限 3 只，超限报错，先 close_tab）" }),
        json!({ "action": "list_tabs", "params": {}, "desc": "仅列出当前 session 自己创建的标签页与 tabId（不暴露用户或其他 Agent 的标签）" }),
        json!({ "action": "switch_tab", "params": { "tab": "tabId" }, "desc": "在当前 session 自己的标签页之间切换工作标签" }),
        json!({ "action": "close_tab", "params": { "tab": "tabId?" }, "desc": "关闭当前 session 的指定或当前工作标签（任务结束后建议调用）" }),
    ]
}

fn render_browser_help_text(status: &Value, ext_dir: &str, actions: &[Value]) -> String {
    let connected = status
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ver = status.get("version").and_then(Value::as_str).unwrap_or("");
    let mut out = String::new();
    let _ = writeln!(out, "# Android Agent Browser API");
    let _ = writeln!(out);
    if connected {
        if status.get("backend").and_then(Value::as_str) == Some("webview") {
            let _ = writeln!(out, "状态：已连接（Android 内置 WebView，0 CDP）");
        } else {
            let _ = writeln!(
                out,
                "状态：已连接（内置 Chrome 扩展 v{ver}，复用本机已登录浏览器，0 CDP）"
            );
        }
    } else if !ext_dir.is_empty() {
        let _ = writeln!(
            out,
            "状态：未连接 —— 请在 Chrome 扩展页加载已解压目录：{ext_dir}"
        );
    } else {
        let _ = writeln!(out, "状态：未连接");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## 调用方式");
    let _ = writeln!(
        out,
        "- 执行动作：POST /api/browser（Content-Type: application/json）"
    );
    let _ = writeln!(out, "- 返回格式：text/plain（失败时以 `错误：` 开头）");
    let _ = writeln!(out, "- 查询状态：GET /api/browser/status（JSON）");
    let _ = writeln!(out, "- 结构化帮助：GET /api/browser?format=json");
    let _ = writeln!(
        out,
        "- 鉴权：本机 127.0.0.1 默认免鉴权；若服务端设置了 AGENT_TOKEN，请带请求头 `x-agent-token`"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## 通用可选参数（所有动作均支持）");
    let _ = writeln!(out, "- `session`（字符串，推荐）：多 Agent 并发严格隔离标识，也可通过请求头 `X-Browser-Session` 传递；每个 session 仅可见且仅可操作自己创建的标签页，互不干扰、绝不碰用户或其他 Agent 的标签。");
    let _ = writeln!(
        out,
        "- `tab`（整数）：显式指定操作本 session 在 list_tabs 中返回的某个 tabId。"
    );
    let _ = writeln!(out, "- `fast`（布尔，默认 false）：关闭内置拟人延迟（鼠标轨迹/逐字输入/平滑滚动/同标签节流）；localhost 与 127.0.0.1 默认自动豁免。");
    let _ = writeln!(out);
    let _ = writeln!(out, "## 推荐操作流");
    let ex_navigate = r#"{"action":"navigate","session":"my-agent","url":"<url>"}"#;
    let ex_backbone = r#"{"action":"get_backbone","session":"my-agent"}"#;
    let ex_click = r#"{"action":"click","session":"my-agent","selector":"@e1"}"#;
    let ex_readable = r#"{"action":"get_readable","session":"my-agent"}"#;
    let ex_close = r#"{"action":"close_tab","session":"my-agent"}"#;
    let _ = writeln!(out, "1. 打开网页：{ex_navigate}");
    let _ = writeln!(out, "2. 扫描元素：{ex_backbone}");
    let _ = writeln!(out, "3. 交互操作：{ex_click}");
    let _ = writeln!(out, "4. 提取正文：{ex_readable}");
    let _ = writeln!(out, "5. 结束清理：{ex_close}");
    let _ = writeln!(out);
    let _ = writeln!(out, "## 支持的动作（{} 个）", actions.len());
    for a in actions {
        let name = a.get("action").and_then(Value::as_str).unwrap_or("");
        let desc = a.get("desc").and_then(Value::as_str).unwrap_or("");
        let params = a.get("params").cloned().unwrap_or(Value::Null);
        let p_str = if params.as_object().is_some_and(|m| m.is_empty()) {
            String::new()
        } else {
            format!(" {}", params)
        };
        let _ = writeln!(out, "- `{name}`{p_str} — {desc}");
    }
    out
}

/// 浏览器回包 → 纯文本。
///
/// 正文就是 `text`；`ok: false` 写成 `错误：…`。页面信息（`url` / `title`）只在正文
/// 里还没提到时补一行 —— 模型靠它记「现在在哪页」，但 `navigate` 那种正文里已经写了。
/// 多标签时（手机后端每个回包都带 `tab` / `tabs`）再补一行在哪只标签上。
fn browser_text(v: &Value) -> String {
    let text = v
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim_end();
    if v.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
        return format!(
            "错误：{}",
            if text.is_empty() {
                "浏览器动作失败"
            } else {
                text
            }
        );
    }
    let mut out = if text.is_empty() {
        "(无输出)".to_string()
    } else {
        text.to_string()
    };
    let url = v.get("url").and_then(|u| u.as_str()).unwrap_or("");
    if !url.is_empty() && !out.contains(url) {
        let title = v.get("title").and_then(|t| t.as_str()).unwrap_or("");
        if title.is_empty() {
            let _ = write!(out, "\n[页面：{url}]");
        } else {
            let _ = write!(out, "\n[页面：{title} — {url}]");
        }
    }
    let tabs = v
        .get("tabs")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if tabs > 1 {
        let tab = v
            .get("tab")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let _ = write!(out, "\n[标签 #{tab}，共 {tabs} 只]");
    }
    out
}

/// `POST /api/device` → 跑一条**手机系统能力**命令（`{cmd, argv}`）。
///
/// 沙箱里的 `agent <设备命令>` 走这里（`agent clipboard get`、`agent sms list`…）。
/// 为什么单独开一条而不是挤进 `/api/command`：那条是**无障碍指令**（点按/滑动/按键，
/// 需要服务连着），而这些只需要普通权限；两者的可用条件不同（见 `phone` 模块）。
///
/// 回 `text/plain`：壳回的 `{ok, data}` 里的 `data` 用 `plain::render` 排成文字；
/// 失败写成 `错误：…（错误码）`，CLI 据此以非 0 退出。错误码是给模型分辨用的：
/// `permission_denied`（用户拒了，别重试）、`bad_args`（参数错了）……
///
/// **恒用 200 回**：沙箱里的 `wget` 对 5xx 会**重试**，于是一次“没有这台设备”会被
/// 放成三次请求；成不成看正文开头。
async fn device_command(State(st): State<Arc<AppState>>, Json(body): Json<DeviceBody>) -> Response {
    let core = Core::from(st.clone());
    let text = match core.phone(&body.cmd, &body.argv).await {
        Ok(v) => device_text(&v),
        Err(e) => {
            let code = if !crate::phone::is_command(&body.cmd) {
                "unknown_command"
            } else if st.phone().is_none() {
                "unavailable"
            } else {
                "failed"
            };
            format!("错误：{e:#}（{code}）")
        }
    };
    plain(text)
}

/// 壳的回包（`phone::normalize_reply` 收敛过的 `{ok, data}` / `{ok:false, error}`）→ 文字。
fn device_text(v: &Value) -> String {
    if v.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
        let e = &v["error"];
        let msg = e
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| e.as_str())
            .unwrap_or("失败了（壳没说原因）");
        return match e.get("code").and_then(|c| c.as_str()) {
            Some(code) => format!("错误：{msg}（{code}）"),
            None => format!("错误：{msg}"),
        };
    }
    match v.get("data") {
        None | Some(Value::Null) => "完成".to_string(),
        Some(d) => crate::plain::render(d),
    }
}

/// `POST /api/shizuku` → 跑一条特权 Android 命令（`{"argv":["exec","id"]}`）。
///
/// 回 `text/plain`：整段内容已经是**排好版的纯文本**（排版在核心侧，`shizuku::reply_text`），
/// 成功失败都看正文开头（`错误：` → 沙箱里的 CLI 非 0 退出）。
///
/// **恒用 200 回**：沙箱里的 `wget` 对 5xx 会重试，一次失败会变成三次请求。
async fn shizuku_run(State(st): State<Arc<AppState>>, Json(body): Json<ShizukuBody>) -> Response {
    let core = Core::from(st);
    let text = core.shizuku(&body.argv).await;
    plain(text)
}

#[derive(Deserialize)]
struct ShizukuBody {
    #[serde(default)]
    argv: Vec<String>,
}

#[derive(Deserialize)]
struct DeviceBody {
    cmd: String,
    #[serde(default)]
    argv: Vec<String>,
}

/// `POST /api/files` → 看一眼工作目录（`{"path":"/workspace"}`，可省）。
///
/// 回的是**排好版的纯文本**（不是 JSON）：它就是给模型和人看的一屏，像 `agent ps`
/// 那样。格式在 `workspace::render` 里只有一份 —— CLI 那边不再拼一遍。
///
/// 为什么要有它：模型只看得见自己敲过的路径，看不见「这个目录整体乱了」。
async fn list_files(State(st): State<Arc<AppState>>, Json(body): Json<FilesBody>) -> Response {
    let Some(sb) = st.linux() else {
        return "错误：沙箱还没起来（首次启动要解压 rootfs，看设置页的进度）".into_response();
    };
    let guest = body
        .path
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| "/workspace".to_string());
    // 目录遍历 + 每个条目的元数据：阻塞 I/O，别坐在 worker 上。
    let res = {
        let sb = sb.clone();
        let guest2 = guest.clone();
        tokio::task::spawn_blocking(move || {
            let host = sb.resolve_path(&guest2)?;
            crate::workspace::render(&guest2, &host)
        })
        .await
        .map_err(|e| anyhow::anyhow!("列目录的任务挂了: {e}"))
        .and_then(|r| r)
    };
    match res {
        Ok(text) => text.into_response(),
        Err(e) => format!("错误：{e:#}").into_response(),
    }
}

#[derive(Deserialize)]
struct FilesBody {
    #[serde(default)]
    path: Option<String>,
}

/// `POST /api/weather` → 天气（`{argv:["current","--lat","31.2","--lon","121.4"]}`）。
///
/// 沙箱里的 `agent weather` 走它。解析在 Rust 侧（`weather` 模块）：
/// 与设备命令不同，这个只是查网络，**手机和电脑上都能用**。
async fn weather_run(Json(body): Json<WeatherBody>) -> Response {
    // 回纯文本（`plain::render`），出错以「错误：」开头 —— 和别的 `agent` 命令一样
    let text = match crate::weather::run(&body.argv).await {
        Ok(v) => crate::plain::render(&v["data"]),
        Err(e) => format!("错误：{e:#}"),
    };
    plain(text)
}

/// `agent readable` 一次最多收多大的 HTML。正常文章页几百 KB，带内联脚本的大站
/// 也就几 MB；再大多半是喂错了东西（视频、压缩包），别全读进手机内存。
const READABLE_MAX: usize = 16 * 1024 * 1024;

/// `POST /api/readable` → 正文（请求体是 HTML 原文，回纯文本，出错以「错误：」开头）。
///
/// 用 `Body` 自己读而不是 `Bytes` 提取器：后者超过 axum 默认的 2MB 会回一句英文的
/// 413，CLI 认不出那是错误。
async fn readable_run(body: axum::body::Body) -> Response {
    let text = match axum::body::to_bytes(body, READABLE_MAX).await {
        Err(_) => format!(
            "错误：HTML 超过 {}，不像一个网页",
            crate::reader::fmt_size(READABLE_MAX)
        ),
        // 解析 + 打分是纯 CPU 活，大页面要几十毫秒：别占着 async 线程
        Ok(b) => {
            match tokio::task::spawn_blocking(move || crate::readable::extract_bytes(&b)).await {
                Ok(Ok(a)) => crate::readable::render(&a),
                Ok(Err(e)) => format!("错误：{e:#}"),
                Err(e) => format!("错误：{e}"),
            }
        }
    };
    plain(text)
}

#[derive(Deserialize)]
struct WeatherBody {
    #[serde(default)]
    argv: Vec<String>,
}

/// `POST /api/mcp` → `agent mcp …`（`{argv, workdir?}`）。
///
/// 回 `text/plain`：就是给模型看的那段文字，出错时以 `错误：` 开头（CLI 据此以非 0
/// 退出）。`workdir` 是命令的 cwd（`$(pwd)`）：工具回的图片落在它下面的
/// `mcp/`，一个会话的东西都在那个会话的目录里。宿主模式没有会话目录（cwd 是用户的
/// 项目，不往里写），落在临时目录。
async fn mcp_run(State(st): State<Arc<AppState>>, Json(body): Json<McpBody>) -> Response {
    let r = match body.argv.first().map(String::as_str) {
        // 接 / 删服务要动配置（库 + 内存），不在 `mcp::run` 里做
        Some("add") => mcp_add(&st, &body.argv[1..]).await,
        Some("remove") => mcp_remove(&st, &body.argv[1..]).await,
        _ => {
            let out = mcp_out_dir(&st, body.workdir.as_deref());
            crate::mcp::run(&st.mcp, &body.argv, out).await
        }
    };
    let text = match r {
        Ok(t) => t,
        Err(e) => format!("错误：{e:#}"),
    };
    plain(text)
}

/// `agent mcp add`：**先试连，连得上才存** —— 模型接错了地址 / token 的话当场知道，
/// 不会留下一个永远连不上的配置（设置页那条路不一样：人填的照样存，见 `save_mcp_server`）。
async fn mcp_add(st: &AppState, args: &[String]) -> anyhow::Result<String> {
    let srv = crate::mcp::parse_add(args)?;
    let existed = st.mcp.servers().iter().any(|s| s.name == srv.name);
    // 用户停用的：agent 不能靠「重新接一次」把它打开（开关是用户的）
    anyhow::ensure!(
        !existed || st.mcp.is_enabled(&srv.name),
        "MCP 服务 {} 已经接过、被用户停用了（设置 → MCP 服务）。要用得让用户打开，别重新接",
        srv.name
    );
    // 同名的旧会话不能拿来试新配置
    st.mcp.forget_session(&srv.name).await;
    let tools = st
        .mcp
        .tools(&srv)
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}（没有保存）"))?;
    let name = srv.name.clone();
    st.put_mcp_server(srv).await?;
    Ok(format!(
        "已{} {name}（{} 个工具）。agent mcp list {name} 看有哪些。",
        if existed { "更新" } else { "接上" },
        tools.len()
    ))
}

async fn mcp_remove(st: &AppState, args: &[String]) -> anyhow::Result<String> {
    let [name] = args else {
        anyhow::bail!("用法：agent mcp remove <名字>");
    };
    anyhow::ensure!(
        st.remove_mcp_server(name).await?,
        "没有叫 {name} 的 MCP 服务"
    );
    Ok(format!("已删掉 {name}。"))
}

fn mcp_out_dir(st: &AppState, workdir: Option<&str>) -> Option<crate::mcp::OutDir> {
    let sb = st.linux()?;
    if sb.is_native() {
        let (host, guest) = sb.spill_dir();
        return Some(crate::mcp::OutDir {
            host,
            guest,
            prefix: "agent-out-mcp-",
        });
    }
    let wd = workdir
        .filter(|w| !w.trim().is_empty())
        .unwrap_or(crate::linux::WORKSPACE);
    let guest = format!("{}/mcp", wd.trim_end_matches('/'));
    let host = sb.resolve_new_path(&guest).ok()?;
    Some(crate::mcp::OutDir {
        host,
        guest,
        prefix: "",
    })
}

#[derive(Deserialize)]
struct McpBody {
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    workdir: Option<String>,
}

/// `GET /api/mcp/servers` → 已接的服务（设置页用）。请求头**只给名字不给值**：
/// 值多半是 token，不往界面上回。
async fn mcp_servers(State(st): State<Arc<AppState>>) -> Json<Value> {
    let list: Vec<Value> = st
        .mcp
        .servers()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "url": s.url,
                "headers": s.headers.keys().collect::<Vec<_>>(),
                "enabled": st.mcp.is_enabled(&s.name),
            })
        })
        .collect();
    Json(json!({ "servers": list }))
}

#[derive(Deserialize)]
struct SaveMcpBody {
    name: String,
    url: String,
    /// `None` = 沿用这个服务原来的请求头（改 URL 时不用再填一遍 token）
    #[serde(default)]
    headers: Option<std::collections::BTreeMap<String, String>>,
}

/// `POST /api/mcp/servers` → 加 / 改一个服务，存完试着列一下工具（连得上就回工具数，
/// 连不上也照样存着，回原因 —— 可能只是这会儿没网）。
async fn save_mcp_server(
    State(st): State<Arc<AppState>>,
    Json(body): Json<SaveMcpBody>,
) -> Response {
    let old = st.mcp.servers().into_iter().find(|s| s.name == body.name);
    let srv = crate::mcp::Server {
        name: body.name.trim().to_string(),
        url: body.url.trim().to_string(),
        headers: body
            .headers
            .or_else(|| old.map(|o| o.headers))
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .collect(),
    };
    if let Err(e) = srv.validate() {
        return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response();
    }
    if let Err(e) = st.put_mcp_server(srv.clone()).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("存不进去：{e:#}"),
        )
            .into_response();
    }
    match st.mcp.tools(&srv).await {
        Ok(tools) => Json(json!({ "ok": true, "tools": tools.len() })).into_response(),
        Err(e) => Json(json!({ "ok": false, "error": format!("{e:#}") })).into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteMcpBody {
    name: String,
}

async fn delete_mcp_server(
    State(st): State<Arc<AppState>>,
    Json(body): Json<DeleteMcpBody>,
) -> Response {
    match st.remove_mcp_server(&body.name).await {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("删不掉：{e:#}")).into_response(),
    }
}

#[derive(Deserialize)]
struct EnabledBody {
    /// MCP：服务名；skill：目录名
    name: String,
    enabled: bool,
}

/// `POST /api/mcp/servers/enabled` → 启用 / 停用一个 MCP 服务（`{name, enabled}`）。
async fn set_mcp_enabled(State(st): State<Arc<AppState>>, Json(b): Json<EnabledBody>) -> Response {
    match st.set_mcp_enabled(&b.name, b.enabled).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
    }
}

/// `POST /api/skills/enabled` → 启用 / 停用一个 skill（`{name: 目录名, enabled}`）。
async fn set_skill_enabled(
    State(st): State<Arc<AppState>>,
    Json(b): Json<EnabledBody>,
) -> Response {
    let r = tokio::task::spawn_blocking(move || st.set_skill_enabled(&b.name, b.enabled)).await;
    match r {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

/// 收藏标题最多多长。页面自己写的 `<title>` 可能是一整段，抽屉里一行放不下。
const FAVORITE_TITLE_MAX: usize = 120;

/// 收藏的沙箱路径只收绝对路径，且不许带 `..`。
///
/// 存进去的只是字符串，打开时还要过 `LinuxSandbox::resolve_path`；但这里是
/// 进库的那一道，先在源头挡一下 —— 免得放进去一个以后永远打不开的路径。
fn favorite_path(raw: &str) -> Option<String> {
    let p = raw.trim();
    if !p.starts_with('/') || p.contains('\0') || p.split('/').any(|s| s == "..") {
        return None;
    }
    Some(p.to_string())
}

/// 收藏列表的响应体（三个接口都回同一份：客户端直接拿它当权威列表，
/// 不用自己猜排序 / 去重）。
fn favorites_payload(st: &AppState) -> Result<Value, String> {
    let list = match st.db() {
        Some(db) => db.favorites().map_err(|e| format!("读不出来：{e:#}"))?,
        None => Vec::new(),
    };
    let out: Vec<Value> = list
        .into_iter()
        .map(|f| json!({ "path": f.path, "title": f.title, "createdAt": f.created_at }))
        .collect();
    Ok(json!({ "favorites": out }))
}

/// `GET /api/favorites` → 收藏的页面，最近收的在前。
async fn list_favorites(State(st): State<Arc<AppState>>) -> Response {
    match tokio::task::spawn_blocking(move || favorites_payload(&st)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

#[derive(Deserialize)]
struct FavoriteBody {
    /// 沙箱里的绝对路径（`/workspace/report/index.html`）
    path: String,
    /// 显示名。空 = 用文件名（客户端取不到页面 `<title>` 时会这样）
    #[serde(default)]
    title: String,
}

/// `POST /api/favorites` → 收藏一个页面（`{path, title}`）。重复收藏只更新标题。
async fn save_favorite(
    State(st): State<Arc<AppState>>,
    Json(body): Json<FavoriteBody>,
) -> Response {
    let Some(path) = favorite_path(&body.path) else {
        return (StatusCode::BAD_REQUEST, "路径要是沙箱里的绝对路径").into_response();
    };
    let Some(db) = st.db() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "这台机器没有库，记不下收藏",
        )
            .into_response();
    };
    let title = body.title.trim();
    let title: String = if title.is_empty() {
        path.rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(&path)
            .chars()
            .take(FAVORITE_TITLE_MAX)
            .collect()
    } else {
        title.chars().take(FAVORITE_TITLE_MAX).collect()
    };
    let r = tokio::task::spawn_blocking(move || {
        db.set_favorite(&path, Some(&title))
            .map_err(|e| format!("存不进去：{e:#}"))?;
        favorites_payload(&st)
    })
    .await;
    match r {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteFavoriteBody {
    path: String,
}

/// `POST /api/favorites/delete` → 取消收藏（`{path}`）。
async fn delete_favorite(
    State(st): State<Arc<AppState>>,
    Json(body): Json<DeleteFavoriteBody>,
) -> Response {
    let Some(db) = st.db() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "这台机器没有库").into_response();
    };
    let path = body.path.trim().to_string();
    let r = tokio::task::spawn_blocking(move || {
        db.set_favorite(&path, None)
            .map_err(|e| format!("删不掉：{e:#}"))?;
        favorites_payload(&st)
    })
    .await;
    match r {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

/// `GET /api/usage` → 用量汇总（设置页「用量」）：最近 14 天按天、全部历史按模型。
///
/// 只报 token 和缓存命中，**不估钱**：models.dev 有目录价，但包月套餐（OpenCode Go 这类）
/// 按目录价算出来的数字是错的，不如不给。
async fn usage_summary(State(st): State<Arc<AppState>>) -> Response {
    const DAYS: u32 = 14;
    let Some(db) = st.db() else {
        return Json(json!({ "byDay": [], "byModel": [] })).into_response();
    };
    let r = tokio::task::spawn_blocking(move || db.usage_summary(DAYS)).await;
    let s = match r {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    };
    let rows = |v: Vec<(String, i64, i64, i64, i64)>| -> Vec<Value> {
        v.into_iter()
            .map(|(key, calls, input, cache_read, output)| {
                json!({
                    "key": key,
                    "calls": calls,
                    "input": input,
                    "cacheRead": cache_read,
                    "output": output,
                    "hitRatio": if input > 0 { Some(cache_read as f64 / input as f64) } else { None },
                })
            })
            .collect()
    };
    Json(json!({ "byDay": rows(s.by_day), "byModel": rows(s.by_model) })).into_response()
}

/// `GET /api/skills` → 装了哪些 skill（带启用状态），以及放在哪（设置页用）。
async fn list_skills(State(st): State<Arc<AppState>>) -> Json<Value> {
    let dir = st.linux().map(|sb| sb.skills_dir().1);
    Json(json!({ "dir": dir, "skills": st.skills() }))
}

/// `POST /api/websearch` → 联网搜索（`{query, num_results?, format?}`）。
///
/// **这是联网搜索的唯一入口**：沙箱里的 `agent search` 走它（能在一行 shell 里
/// 说清的能力不必再开一个工具）。
///
/// 那段给模型看的文字由 `search::report` 一处产出（连抬头 `3 条 · DeepSeek`
/// 一起），这里只决定怎么包：
///
/// - 默认 JSON：`{ok, provider, count, output}`；
/// - `format: "text"`：直接回 `text/plain`，就是 `output` 本身。
///   **`agent search` 用这个** —— 打 JSON 的话模型和界面上看到的是一串带
///   `\n` 转义的字符串（“网址后面怎么都有个 \n”），而且 CLI 还得依赖 jq
///   才能把它拆开。
///
/// 条数的默认值和上限不在这里：`num_results` 缺省就交给 `search::run`（那边
/// 按 DeepSeek 的 `count: 1..=50` 收口），这里只做「给没给」的翻译。
async fn web_search(State(st): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let query = body.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let as_text = body.get("format").and_then(|v| v.as_str()) == Some("text");
    let text = plain;
    if query.trim().is_empty() {
        return if as_text {
            text("缺少 query（用法：agent search <检索意图> [条数]）".into())
        } else {
            (StatusCode::BAD_REQUEST, "缺少 query").into_response()
        };
    }
    let num = body
        .get("num_results")
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as usize);
    match crate::search::run(&st, query, num).await {
        Ok(hits) => {
            let output = crate::search::report(&hits, st.linux().as_deref());
            if as_text {
                return text(output);
            }
            Json(json!({
                "ok": true,
                "provider": crate::search::provider_name(),
                "count": hits.len(),
                "output": output,
            }))
            .into_response()
        }
        // 429 / 402 之类的失败：200 + error 字段，调用方（模型/CLI）
        // 看得到原因和解法，而不是一句 500
        Err(e) => {
            if as_text {
                return text(format!("搜索失败：{e:#}"));
            }
            Json(json!({ "ok": false, "error": format!("{e:#}") })).into_response()
        }
    }
}

/// `GET /api/notify` → 这台机器会不会在回合跑完时弹系统通知。
///
/// `available: false` = 这个平台根本不发（手机：壳在发；沙箱模式：调试用的）。
/// `reason` 是给人看的一句，设置页直接显示它。
async fn notify_config(State(st): State<Arc<AppState>>) -> Json<Value> {
    let available = crate::notify::available();
    let enabled = if available {
        tokio::task::spawn_blocking(move || crate::notify::enabled(st.db().as_deref()))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    Json(json!({
        "available": available,
        "enabled": enabled,
        "reason": if available {
            Value::Null
        } else {
            json!("手机上完成通知由 App 自己发；这里只在电脑上有")
        },
    }))
}

#[derive(Deserialize)]
struct NotifyBody {
    #[serde(default)]
    enabled: bool,
}

/// `POST /api/notify {enabled}` → 开 / 关。关掉是给「跑批量脚本」那种场景的
/// （见 `notify::enabled` 的说明）。
async fn set_notify_config(State(st): State<Arc<AppState>>, Json(b): Json<NotifyBody>) -> Response {
    if !crate::notify::available() {
        return (StatusCode::BAD_REQUEST, "这台机器不发系统通知").into_response();
    }
    let enabled = b.enabled;
    let r = tokio::task::spawn_blocking(move || {
        crate::notify::set_enabled(st.db().as_deref(), enabled)
    })
    .await;
    match r {
        Ok(Ok(())) => Json(json!({ "enabled": enabled })).into_response(),
        Ok(Err(e)) => (StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

/// `GET /api/websearch/config` → 联网搜索能不能用（设置页用）。
///
/// 搜索走 DeepSeek 的 Search API，key 就是「模型提供商 → DeepSeek」那一行 ——
/// 所以这里**没有自己的输入框**，只回报配没配、key 末尾几位、走的是哪家。
/// key 本身不回（见 docs/09）。
async fn search_config(State(st): State<Arc<AppState>>) -> Json<Value> {
    let key = crate::search::read_key(&st);
    Json(json!({
        "provider": crate::search::provider_name(),
        "configured": key.is_some(),
        "keyHint": key.as_deref().map(crate::providers::key_hint),
    }))
}

/// `POST /api/edit` → 直接在沙箱里改文件（对应 `edit` 工具）。
async fn edit_file(State(st): State<Arc<AppState>>, Json(body): Json<EditBody>) -> Response {
    let core = Core::from(st);
    let edits: Vec<crate::editor::Edit> = body
        .edits
        .iter()
        .map(|e| crate::editor::Edit::new(e.old_text.clone(), e.new_text.clone()))
        .collect();

    match core.edit_file(&body.path, &edits).await {
        Ok(out) => Json(json!({
            "ok": true,
            "replaced": edits.len(),
            "firstChangedLine": out.first_changed_line,
            "diff": out.patch,
        }))
        .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
    }
}

#[derive(Deserialize)]
struct LogBody {
    #[serde(default = "default_level")]
    level: String,
    msg: String,
}

fn default_level() -> String {
    "info".into()
}

async fn device_log(
    State(st): State<Arc<AppState>>,
    Json(body): Json<LogBody>,
) -> impl IntoResponse {
    st.log(&body.level, body.msg);
    StatusCode::NO_CONTENT
}

// ---------------------------------------------------------------------------
// SSE：agent 流
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ChatBody {
    #[serde(default)]
    text: String,
    /// 强制跑脚本化演示流（不花 token，用来验证协议链路）
    #[serde(default)]
    demo: bool,
    /// 写进哪个会话。不给 = 当前活动会话（前端的行为）；
    /// 调试端会指定一条专用会话，免得把测试消息混进用户正在聊的那条。
    #[serde(default)]
    session: Option<String>,
    /// 已经在 `/api/attachment` 上传好、随这条消息发出去的附件 id。
    /// 服务端从 `pending_attachments` 取出完整描述后跟着用户消息进历史。
    #[serde(default)]
    attachments: Vec<String>,
    /// 这条消息在界面上的 id。
    ///
    /// 排队时用得上：界面拿它把「排队中」那个气泡和 `data-queued` 对上，
    /// `/api/sessions/unqueue` 也拿它撤。不给就现生成一个（脚本 / agentctl）。
    #[serde(default)]
    id: Option<String>,
}

/// 沙箱正在升级 Alpine 时（`sandbox_maintenance()`），想开回合的请求得到那一句。
///
/// **一句人话只写一遍**：以前这句在 `chat` 的两条分支里各写了一份，改一处漏一处
/// 就会出现「同一个原因、两种说法」。（`linux.rs` 里那句是另一个场景 —— 那是
/// 「不能跑命令」，不是「不能开回合」，措辞本来就该不同。）
const SANDBOX_BUSY: &str =
    "沙箱正在升级 Alpine（设置 → Linux 沙箱），这期间不能开新回合；几分钟后再试";

/// 503 + 那句人话。
fn sandbox_busy() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, SANDBOX_BUSY).into_response()
}

/// `POST /api/chat` → AI SDK UI Message Stream。
///
/// 配了 provider 就跑真实 agent loop（`agent.rs`），否则回退到脚本演示流。
/// 两种情况下**输出格式完全一致**，所以前端不需要知道区别。
async fn chat(State(st): State<Arc<AppState>>, Json(body): Json<ChatBody>) -> Response {
    // 沙箱正在升级 Alpine：这期间不能开回合（命令会和 apk 抢同一套 musl）。
    // `begin_turn` 里也有同一道门（在 `turns` 锁里，和 `begin_upgrade` 互斥），
    // 这里提前一步是为了给一个能看懂的回包，而不是莫名其妙地“排队”。
    if st.sandbox_maintenance() {
        return sandbox_busy();
    }

    // 运行时配置优先（安卓），回退环境变量（桌面）
    let provider = if body.demo { None } else { st.llm() };

    // 写进哪个会话：**必须指定**。
    //
    // 以前不指定就写进服务端的 `active` —— 那份状态被任何操作顺手改（新建、
    // 删除、切换），等于服务端替用户记着「他现在在哪」，多端一开就互相打架。
    // 现在「用户在看哪条」只由前端的地址栏决定，请求里带过来。
    let sid = {
        let store = st.chat.read().await;
        match &body.session {
            Some(id) if store.get(id).is_some() => id.clone(),
            Some(id) => {
                return (StatusCode::NOT_FOUND, format!("没有这个会话: {id}")).into_response()
            }
            None => return need_session("session"),
        }
    };

    // 取出这条消息带的附件。刚从上传接口存进来的，按 id 取走（取走就从
    // pending 里消失，同一份附件不会被两条消息重复引用）。
    //
    // **排在回合检查之前**：排队的消息也要把附件拿在手里，不然「排队期间
    // 上传的那张图」到交给模型时已经不在 pending 里了。
    //
    // **先全部校完再一起取走**：以前是一边 remove 一边校，中途撞上一个失效 id
    // 就 400 返回——前面已经取出来的那些既不在 pending（TTL 清不到）也不在历史里，
    // 只能等下次启动的 `gc::sweep`。
    //
    // demo 流不消费附件（它不写历史），不然同样会变成孤儿。
    let attachments: Vec<crate::agent::Attachment> = if provider.is_none()
        || body.attachments.is_empty()
    {
        Vec::new()
    } else {
        let mut pending = match st.pending_attachments.lock() {
            Ok(g) => g,
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "附件表不可用").into_response(),
        };
        if let Some(missing) = body
            .attachments
            .iter()
            .find(|id| !pending.contains_key(*id))
        {
            return (
                StatusCode::BAD_REQUEST,
                format!("附件已失效（{missing}），请重新添加"),
            )
                .into_response();
        }
        body.attachments
            .iter()
            .filter_map(|id| pending.remove(id).map(|(_, a)| a))
            .collect()
    };

    // 一个会话同时只跑一个回合（两个回合往同一段历史里交错追加就乱了）；
    // 不同会话可以各跑各的。
    //
    // **正跑着的时候不再回 409**：这条消息排进**服务端的**队列，正在跑的那个回合
    // 会在步边界把它取走交给模型（`agent::deliver_queued`）—— 模型一空下来就拿到，
    // 不用等整个回合结束。
    //
    // 队列不能放在前端：那个队列活在 WebView 里，App 切到后台、WebView 被冻住
    // 或回收，那条消息就永远发不出去了 —— 而「等一会儿再发同一个请求」本来就是
    // 核心该保证的事。
    //
    // 队列里**已经有**等着的（上个回合出错后留下的）也排进去：不然这条会
    // 插到它们前面先跑。排进去之后由这里开回合（`continue_with_queued`），按原来的
    // 顺序走。
    let turn = match &provider {
        Some(p) => match if st.has_queued(&sid) {
            None
        } else {
            st.begin_turn(&sid)
        } {
            Some(t) => Some(t),
            None => {
                // 万一就在上面这几步之间沙箱进了维护态（`begin_upgrade` 和
                // `begin_turn` 在同一把锁里，所以只会是「先检查、后被挡」），
                // 不要把它排进队里白等：附件还回去，直接 503。
                if st.sandbox_maintenance() {
                    st.restore_pending(attachments);
                    return sandbox_busy();
                }
                let id = body.id.clone().unwrap_or_else(new_id);
                let queued = st.enqueue(
                    &sid,
                    crate::state::QueuedMsg {
                        id: id.clone(),
                        text: body.text,
                        attachments,
                    },
                );
                if let Err(m) = queued {
                    // 没排进去：附件还回待发列表（不然它们既不排队、也不在历史里，
                    // 只能等下次启动的清扫）。
                    st.restore_pending(m.attachments);
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        format!(
                            "这个会话排队等着交给模型的消息太多了（上限 {}）；等它跑完再发",
                            AppState::MAX_QUEUED
                        ),
                    )
                        .into_response();
                }
                // 新消息提交了：把它排到侧边栏最前面（按提交时刻，不是按交付/输出）。
                {
                    let mut store = st.chat.write().await;
                    if let Some(sess) = store.get_mut(&sid) {
                        sess.sort_at = crate::agent::now_ms();
                    }
                }
                st.mark_sessions_dirty();
                st.log("info", format!("这个会话在跑，消息先排队（{}）", sid));
                // 回合可能就在上面 `begin_turn` 失败之后、`enqueue` 之前收了尾 ——
                // 它收尾时看队列还是空的，这条就没人取了。所以排完再试着开一次：
                // 回合还在跑的话这是空操作（`begin_turn` 拿不到），由它在步边界取。
                crate::agent::continue_with_queued(&Core::from(st.clone()), p, &sid);
                return queued_response(&id);
            }
        },
        None => None,
    };

    let core = Core::from(st.clone());

    match provider.zip(turn) {
        Some((p, turn)) => {
            st.log("info", format!("chat → {} / {}", p.name, p.model));
            // 必须先订阅再 spawn：否则回合里前面几帧可能在订阅前就发完了。
            // `include_base = false`：POST /api/chat 保持纯 AI SDK 协议，不带 `data-stream-base`。
            let sub = turn.stream.subscribe(false);
            tokio::spawn(async move {
                // `run_turn` 的 TurnGuard 负责 end_turn，并在结束前关闭 `turn.stream`
                let _ =
                    crate::agent::run_turn(&core, &p, &body.text, attachments, &sid, turn).await;
            });
            sse_from_subscription(sub)
        }
        None => {
            let (tx, rx) = tokio::sync::mpsc::channel::<serde_json::Value>(CHUNK_QUEUE);
            st.log("debug", format!("chat (demo): {}", body.text));
            tokio::spawn(async move {
                for chunk in crate::demo::scripted(&body.text) {
                    if tx.send(chunk).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(35)).await;
                }
            });
            sse_response(rx)
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmBody {
    #[serde(default = "default_name")]
    name: String,
    base_url: String,
    model: String,
    api_key: String,
    /// `responses` / `chat` / `auto`（不传 = auto：优先 Responses）
    #[serde(default)]
    api_style: Option<crate::llm::ApiStyle>,
    /// 思考强度。不传 = 不动；空串 = 清掉（回到默认档）。
    #[serde(default)]
    reasoning_effort: Option<String>,
}

#[derive(serde::Deserialize)]
struct ModelsQuery {
    /// `?refresh=1` 强制重拉 models.dev 目录
    #[serde(default)]
    refresh: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelBody {
    model: String,
    /// 哪家的模型（服务商 id）。不给 = 当前这家。给了另一家就切过去
    /// （用设置页存下的那家的 Key）。
    #[serde(default)]
    provider: Option<String>,
    /// 思考强度。不传 = 不动；空串 = 清掉（回到默认档）。
    #[serde(default)]
    reasoning_effort: Option<String>,
}

fn default_name() -> String {
    "custom".into()
}

/// 解 `%XX`（前端用 `encodeURIComponent` 编的文件名）。
///
/// 不引 `percent-encoding` 只为这一个地方：HTTP 头值只能是 ISO-8859-1，
/// 中文文件名必须编码，而 `+`/空格在这里不是查询串、不特殊处理。
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 文件链接的前缀（模型在回复里给用户的链接就是这么写的）。
const SCHEME_PREFIX: &str = "preview:";

/// agent 的浏览器要打开的地址：沙箱里的文件 → `sandbox.localhost` 上的 URL。
///
/// 认这几种写法（模型最可能写的）：`preview:/workspace/a.html`（和回复里给
/// 用户的链接同一个写法）、`preview:~/.agents/a.html`、`preview://~/.agents/a.html`、
/// `preview:a.html`（相对 /workspace）、`file:///workspace/a.html`、
/// 直接写绝对路径 `/workspace/a.html` 或 `~/.agents/a.html`。
/// 别的（网址）返回 `None`，原样交给浏览器。
pub fn sandbox_page_url(raw: &str, port: u16, key: &str) -> Option<String> {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    let is_tilde =
        |s: &str| s == "~" || s.starts_with("~/") || s.starts_with("~?") || s.starts_with("~#");
    let rest = if lower.starts_with(SCHEME_PREFIX) {
        let after = &raw[SCHEME_PREFIX.len()..];
        let r = after.trim_start_matches('/');
        if after.starts_with('/') || is_tilde(r) {
            format!("/{r}")
        } else {
            format!("/workspace/{r}")
        }
    } else if lower.starts_with("file://") {
        format!("/{}", raw["file://".len()..].trim_start_matches('/'))
    } else if raw.starts_with('/') && !raw.starts_with("//") {
        raw.to_string()
    } else if is_tilde(raw) {
        format!("/{raw}")
    } else {
        return None;
    };
    let (path, tail) = match rest.find(['?', '#']) {
        Some(i) => rest.split_at(i),
        None => (rest.as_str(), ""),
    };
    // 路径里可能有中文 / 空格：逐字节编码（已经编码过的 % 不再编一次）
    let mut enc = String::with_capacity(path.len());
    for b in percent_decode(path).bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&b) {
            enc.push(b as char);
        } else {
            let _ = write!(enc, "%{b:02X}");
        }
    }
    Some(format!("{}/sandbox/{key}{enc}{tail}", sandbox_origin(port)))
}

/// 反过来：结果里出现的 `http://sandbox.localhost:<端口>/sandbox/<钥匙>/…`
/// 改写回 `preview:/…`（解码过的路径）。
///
/// 端口每次启动可能不同、钥匙也不该进历史 —— 模型记住的应该是 `preview:`
/// 这个稳定的写法，下次照样能打开，也能原样写进回复给用户点。
pub fn sandbox_url_to_guest(text: &str, port: u16, key: &str) -> String {
    let prefix = format!("{}/sandbox/{key}", sandbox_origin(port));
    if !text.contains(&prefix) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(&prefix) {
        out.push_str(&rest[..i]);
        let after = &rest[i + prefix.len()..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')'))
            .unwrap_or(after.len());
        let path = &after[..end];
        let path = if path.is_empty() || path == "/" {
            "/workspace/".to_string()
        } else {
            percent_decode(path)
        };
        out.push_str("preview:");
        out.push_str(&path);
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// `POST /api/llm` → 运行时配置 provider。
///
/// 安卓上没法用环境变量，用户也没别的地方填 key，所以需要这个接口。
/// 会把配置按列写进库里（`llm` / `providers` 表）。
async fn set_llm(State(st): State<Arc<AppState>>, Json(body): Json<LlmBody>) -> Response {
    if body.api_key.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "apiKey 不能为空").into_response();
    }
    if body.base_url.trim().is_empty() || body.model.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "baseUrl 和 model 都不能为空").into_response();
    }

    let mut p = Provider::compatible(
        body.name,
        body.base_url.trim_end_matches('/'),
        body.model,
        body.api_key,
    );
    if let Some(style) = body.api_style {
        p.api_style = style;
    }
    if let Some(e) = body.reasoning_effort {
        p.reasoning_effort = crate::llm::normalize_effort(&e);
    }
    // 换之前先看一眼：同一家、同一个模型（比如只改了思考强度、或者把设置原样再存一次）
    // 不该轮换 provider session —— 那等于把**所有**会话的 prompt 缓存全部作废。
    let old = st.llm();
    st.set_llm(p.clone());
    // 设置页的「模型提供商」里也要看得到这一家
    st.adopt_provider(&p);
    // 自动判定这个模型能不能吃图片 / PDF（查 models.dev），结果落盘。
    // 不劳烦用户配 —— 这是模型自己的属性。
    let vision = st.supports_images_for(&p).await;
    let pdf = st.supports_files_for(&p).await;
    // 换了 provider / model，缓存前缀的语义就变了：给所有会话换一个
    // provider session id，否则 provider 侧会把新前缀路由到旧模型的缓存上。
    if old.as_ref().is_none_or(|o| !same_cache_prefix(o, &p)) {
        st.rotate_provider_sessions().await;
    }

    Json(json!({ "ok": true, "vision": vision, "pdf": pdf })).into_response()
}

/// `POST /api/stop` → 停当前回合。
///
/// agent loop 没有轮数上限，前端那个「停止」按钮必须真的把服务端循环停下来，
/// 而不只是断开 SSE（循环看不到断连，会继续跑、继续烧 token）。
async fn stop_turn(State(st): State<Arc<AppState>>, body: Option<Json<StopBody>>) -> Response {
    // **必须带 session**：服务端不再有「当前会话」（见 `POST /api/chat` 那段）。
    // 前端总是知道自己停的是哪一条 —— 它连着那条流。
    let Some(sid) = body.and_then(|Json(b)| b.session) else {
        return need_session("session");
    };
    let running = st.request_abort(&sid);
    if running {
        st.log("info", "用户请求停止回合");
    }
    Json(json!({ "ok": true, "running": running })).into_response()
}

#[derive(Deserialize)]
struct StopBody {
    #[serde(default)]
    session: Option<String>,
}

/// `GET /api/models` → 所有配好了的服务商的模型清单，按家分组。
///
/// 「选择模型」面板就靠它：几家的 `/models` 并行拉（各自有缓存，见
/// `AppState::models_of`），拉不到的那家带着错误回来，不拖累别家。
///
/// 注意：面板前端**自己还有一层 10 分钟的缓存**（`web/src/lib/models.svelte.ts`），
/// 正常打开面板根本不会发这个请求 —— 后端这层省的是「打扰上游」，
/// 前端那层省的是「面板第一帧没数据 → 先渲染载入中再长高」的布局跳动。
/// `models` 还是当前这家的清单（agentctl 用）。
async fn get_models(State(st): State<Arc<AppState>>, Query(q): Query<ModelsQuery>) -> Response {
    let current = st.llm();
    let current_id = current.as_ref().map(crate::providers::identify);
    let store = st.providers.read().map(|g| g.clone()).unwrap_or_default();

    let mut jobs = tokio::task::JoinSet::new();
    for (id, creds) in store {
        let Some(p) = st.provider_for(&id, &creds, "") else {
            continue;
        };
        let st = st.clone();
        let refresh = q.refresh;
        jobs.spawn(async move {
            let r = st.models_of(&id, &p, refresh).await;
            (id, r)
        });
    }
    let mut got: Vec<(
        String,
        anyhow::Result<std::sync::Arc<Vec<crate::models::ModelInfo>>>,
    )> = jobs.join_all().await;
    // 按设置页里的顺序排：内置的几家在前，「其他」最后
    let order = |id: &str| {
        crate::providers::PRESETS
            .iter()
            .position(|p| p.id == id)
            .unwrap_or(usize::MAX)
    };
    got.sort_by_key(|(id, _)| order(id));

    let mut current_models = serde_json::Value::Array(vec![]);
    let groups: Vec<serde_json::Value> = got
        .into_iter()
        .map(|(id, r)| {
            let name = crate::providers::display_name(&id);
            match r {
                Ok(models) => {
                    // `models` 是 `Arc<Vec<_>>`：直接序列化它，别 `(*models).clone()`
                    let v = json!(&*models);
                    if current_id == Some(id.as_str()) {
                        current_models = v.clone();
                    }
                    json!({ "id": id, "name": name, "models": v })
                }
                Err(e) => {
                    json!({ "id": id, "name": name, "models": [], "error": format!("{e:#}") })
                }
            }
        })
        .collect();

    Json(json!({
        "current": current.as_ref().map(|p| p.model.clone()),
        "provider": current_id,
        "name": current.as_ref().map(|p| p.name.clone()),
        "baseUrl": current.as_ref().map(|p| p.base_url.clone()),
        "vision": current.as_ref().map(|p| st.cached_supports_images(p)),
        "pdf": current.as_ref().map(|p| st.cached_supports_files(p)),
        "reasoningEffort": current.as_ref().and_then(|p| p.reasoning_effort.clone()),
        "groups": groups,
        "models": current_models,
    }))
    .into_response()
}

/// 换成这个 provider：存下来、判定能力、给会话换 provider session id。
async fn switch_provider(st: &Arc<AppState>, p: &Provider) -> (bool, bool) {
    let old = st.llm();
    st.set_llm(p.clone());
    // 自动判定这个模型能不能吃图片 / PDF（查 models.dev），结果落盘。
    let vision = st.supports_images_for(p).await;
    let pdf = st.supports_files_for(p).await;
    // 换了 provider / model，缓存前缀的语义就变了：给所有会话换一个
    // provider session id，否则 provider 侧会把新前缀路由到旧模型的缓存上。
    // 同样的 provider + model 不轮换（见 `same_cache_prefix`）。
    if old.as_ref().is_none_or(|o| !same_cache_prefix(o, p)) {
        st.rotate_provider_sessions().await;
    }
    (vision, pdf)
}

/// 这两份配置的**缓存前缀语义**一样吗。
///
/// provider 侧按 `base_url` + `model` 路由/区分缓存前缀；思考强度、协议这些是
/// 请求参数，不进历史、不影响前缀。只改它们时不该轮换 provider session，
/// 否则所有会话下一次请求全部 cache miss。
fn same_cache_prefix(a: &Provider, b: &Provider) -> bool {
    a.base_url.trim_end_matches('/') == b.base_url.trim_end_matches('/') && a.model == b.model
}

/// `GET /api/providers` → 设置页「模型提供商」那一栏：内置的几家 + 其他。
///
/// 只回「配没配」和 Key 的最后 4 位，不回 Key 本身。
async fn list_providers(State(st): State<Arc<AppState>>) -> Response {
    let cur = st.llm();
    let current = cur.as_ref().map(crate::providers::identify);
    let store = st.providers.read().map(|g| g.clone()).unwrap_or_default();
    let row = |id: &str, name: &str, base_url: String, key_url: Option<&str>| {
        let creds = store.get(id);
        let is_current = current == Some(id);
        // 协议：选的（没选就是预设的），以及「自动」这会儿实际落在哪套上 ——
        // 只有正在用的那家知道模型，「这个端点 + 模型不支持 Responses」是按模型记的
        let style = st
            .api_style_override(id)
            .unwrap_or_else(|| crate::providers::default_api_style(id));
        let transport = cur
            .as_ref()
            .filter(|_| is_current)
            .map(|p| match p.transport() {
                crate::llm::Transport::Responses => "responses",
                crate::llm::Transport::Chat => "chat",
            });
        json!({
            "id": id,
            "name": name,
            "baseUrl": base_url,
            "keyUrl": key_url,
            "configured": creds.is_some(),
            "keyHint": creds.map(|c| crate::providers::key_hint(&c.api_key)),
            "current": is_current,
            "custom": id == crate::providers::CUSTOM,
            "apiStyle": style.as_str(),
            "apiStyleDefault": crate::providers::default_api_style(id).as_str(),
            "transport": transport,
        })
    };
    let mut rows: Vec<serde_json::Value> = crate::providers::PRESETS
        .iter()
        .map(|p| row(p.id, p.name, p.base_url.to_string(), Some(p.key_url)))
        .collect();
    let custom_url = store
        .get(crate::providers::CUSTOM)
        .map(|c| c.base_url.clone())
        .unwrap_or_default();
    rows.push(row(
        crate::providers::CUSTOM,
        crate::providers::CUSTOM_NAME,
        custom_url,
        None,
    ));
    Json(json!({ "providers": rows })).into_response()
}

#[derive(Deserialize)]
struct ApiStyleBody {
    /// auto | responses | chat；和预设的一样就当「回到默认」（不单独存）
    style: String,
}

/// `POST /api/providers/{id}/api-style` → 选这家用哪套协议。
async fn set_api_style(
    State(st): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<ApiStyleBody>,
) -> Response {
    if !crate::providers::is_known(&id) {
        return (StatusCode::NOT_FOUND, "没有这个服务商").into_response();
    }
    let style = match body.style.as_str() {
        s @ ("auto" | "responses" | "chat") => crate::llm::ApiStyle::parse(s),
        other => {
            return (StatusCode::BAD_REQUEST, format!("不认识的协议：{other}")).into_response()
        }
    };
    let keep = (style != crate::providers::default_api_style(&id)).then_some(style);
    match tokio::task::spawn_blocking(move || st.set_api_style(&id, keep)).await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderBody {
    /// 空 = 不改（已经配过时，比如只改「其他」的 Base URL）
    #[serde(default)]
    api_key: String,
    /// 只有「其他」用
    #[serde(default)]
    base_url: String,
}

/// `POST /api/providers/{id}` → 存一家的 Key。**先验证**（拉一次 `/models`），
/// 不对就不存。
///
/// 还没有在用的模型（第一次配）、或者改的就是当前这家：顺手切过去 ——
/// 填完 Key 就能直接聊，不用再去选一次模型。
async fn save_provider(
    State(st): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<ProviderBody>,
) -> Response {
    if !crate::providers::is_known(&id) {
        return (StatusCode::NOT_FOUND, "没有这个服务商").into_response();
    }
    let old = st.provider_creds(&id);
    let api_key = match body.api_key.trim() {
        "" => match &old {
            Some(c) => c.api_key.clone(),
            None => return (StatusCode::BAD_REQUEST, "API Key 不能为空").into_response(),
        },
        k => k.to_string(),
    };
    let creds = crate::providers::Creds {
        api_key,
        base_url: body.base_url.trim().trim_end_matches('/').to_string(),
    };
    let Some(probe) = st.provider_for(&id, &creds, "") else {
        return (StatusCode::BAD_REQUEST, "Base URL 不能为空").into_response();
    };
    if let Err(e) = crate::models::verify(&probe).await {
        return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response();
    }

    st.set_provider_creds(&id, Some(creds.clone()));
    let models = st.models_of(&id, &probe, true).await.unwrap_or_default();
    let ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();

    // 第一次配 / 改的就是当前这家 → 切过去（当前这家保留原来选的模型）
    let current = st.llm();
    let current_id = current.as_ref().map(crate::providers::identify);
    let mut switched = false;
    if current.is_none() || current_id == Some(id.as_str()) {
        let model = match &current {
            Some(c) if current_id == Some(id.as_str()) => Some(c.model.clone()),
            _ => crate::providers::pick_default(&id, &ids),
        };
        if let Some(model) = model {
            if let Some(mut p) = st.provider_for(&id, &creds, &model) {
                p.reasoning_effort = current.and_then(|c| c.reasoning_effort);
                switch_provider(&st, &p).await;
                switched = true;
            }
        }
    }
    st.log(
        "info",
        format!(
            "已配置 {}（{} 个模型）",
            crate::providers::display_name(&id),
            ids.len()
        ),
    );
    Json(json!({ "ok": true, "models": ids.len(), "current": switched })).into_response()
}

/// `DELETE /api/providers/{id}` → 删掉一家的 Key。
///
/// 删的是当前在用的那家：切到另一家配好了的（它的首选模型）；一家都不剩
/// 就清空当前 provider。
async fn delete_provider(
    State(st): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    st.set_provider_creds(&id, None);
    let was_current = st
        .llm()
        .is_some_and(|p| crate::providers::identify(&p) == id);
    if was_current {
        let effort = st.llm().and_then(|p| p.reasoning_effort);
        let next = st
            .providers
            .read()
            .ok()
            .and_then(|g| g.iter().next().map(|(k, v)| (k.clone(), v.clone())));
        match next.and_then(|(nid, c)| Some((nid.clone(), st.provider_for(&nid, &c, "")?))) {
            Some((nid, probe)) => {
                let ids: Vec<String> = st
                    .models_of(&nid, &probe, false)
                    .await
                    .unwrap_or_default()
                    .iter()
                    .map(|m| m.id.clone())
                    .collect();
                let mut p = probe;
                p.model = crate::providers::pick_default(&nid, &ids).unwrap_or_default();
                p.reasoning_effort = effort;
                if p.model.is_empty() {
                    st.clear_llm();
                } else {
                    switch_provider(&st, &p).await;
                }
            }
            None => st.clear_llm(),
        }
    }
    Json(json!({ "ok": true })).into_response()
}

/// `POST /api/attachment` → 上传一个附件（图片 / PDF）。
///
/// body 就是文件原始字节（不是 multipart）：文件名走 `x-filename`
/// （percent-encoded，避免非ASCII 头非法），类型服务端按魔数自己认，
/// 不信 `content-type`。处理完落盘并记进 `pending_attachments`，
/// 随后的 `/api/chat` 带着返回的 `id` 把它挂到那条用户消息上。
async fn upload_attachment(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "空文件").into_response();
    }
    // `content-type` 有意**不读**：类型服务端按魔数自己认（见 `store_attachment`）。
    let name = headers
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .map(percent_decode)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "file".into());

    let core = Core::from(st.clone());
    match core.store_attachment(name, &body).await {
        Ok(a) => {
            st.add_pending_attachment(a.clone());
            Json(json!({
                "id": a.id,
                "name": a.name,
                "mime": a.mime,
                "kind": a.kind,
                "url": format!("/api/attachment/{}", a.id),
            }))
            .into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
    }
}

/// `GET /api/attachment/{id}` → 取回附件本体给用户消息气泡展示。
///
/// `id` 必须是裸文件名（`attachment_path` 把这一点钉死在路径拼接之前）。
async fn get_attachment(State(st): State<Arc<AppState>>, UrlPath(id): UrlPath<String>) -> Response {
    let core = Core::from(st);
    let Some(path) = core.attachment_path(&id) else {
        return (StatusCode::NOT_FOUND, "没有这个附件").into_response();
    };
    // 后缀 → mime 只有 `imaging` 那一份表（写下去和取回来必须互相对得上）
    let mime = crate::imaging::mime_of_ext(path.extension().and_then(|e| e.to_str()).unwrap_or(""));
    match tokio::fs::read(&path).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("读附件失败: {e}"),
        )
            .into_response(),
    }
}

/// `GET /api/part?id=<part id>` → 一个 part 的**全文**（所有被截过的字段一起）。
///
/// 首屏那条路（`/api/session`）会把 reasoning / tool 的正文截到 400 字、工具参数
/// 截到 200 字/字段（见 `PART_PREVIEW_CHARS` / `LONG_FIELD_CHARS`），实测能把一份
/// 190 KB 的窗口压到一半以下。用户点开思考 / 工具面板时才来这里取剩下的 ——
/// 本地回环几毫秒，用户感觉不到；远程连的时候也只是一次请求，且只有真正点开才付。
///
/// **一次把所有字段给全**（`{"text"?, "output"?, "input"?}`）：早先按 `?input=1`
/// 分成两条路，输入输出都长的工具点一下会并发两条往返 —— 同一份数据的两个字段，
/// 没理由拆两次。
///
/// `id` 就是视图里的 `r{i}` / `t{i}` / `toolCallId`：前者是 DB 下标（`i` 是
/// `ChatMessage` 的下标），后者是工具调用自己的 id。两种都用同一条路解析 ——
/// 反正最终都是「在那条消息里找那个字段」。
///
/// 走**当前活动会话**：part 的 id 只在会话内有意义，而面板只能从当前会话里点开。
async fn get_part(State(st): State<Arc<AppState>>, Query(q): Query<PartQuery>) -> Response {
    let Some(id) = q.id.filter(|v| !v.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "要带 id").into_response();
    };
    // **必须带 session**：part id（`r3` / `t3`）只在会话内有意义，而服务端
    // 不再有「当前会话」可供兜底（见 `POST /api/chat` 那段）。
    let sid = {
        let store = st.chat.read().await;
        q.session
            .as_deref()
            .and_then(|s| store.get(s))
            .map(|s| s.id.clone())
    };
    let Some(sid) = sid else {
        return (StatusCode::NOT_FOUND, "没有这个会话（要带 session）").into_response();
    };
    if let Err(e) = st.ensure_loaded(&sid).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("读会话失败: {e:#}"),
        )
            .into_response();
    }
    let store = st.chat.read().await;
    let Some(sess) = store.get(&sid) else {
        return (StatusCode::NOT_FOUND, "没有这个会话").into_response();
    };
    match crate::agent::part_full(sess, &id) {
        Some(v) => Json(v).into_response(),
        None => (StatusCode::NOT_FOUND, "没有这个 part").into_response(),
    }
}

#[derive(Deserialize)]
struct PartQuery {
    /// `r3` / `t3` / 工具调用的 id
    id: Option<String>,
    /// 哪个会话。不给 = 当前活动会话（面板只能从当前会话点开）
    #[serde(default)]
    session: Option<String>,
}

/// `POST /api/model` → 在当前 provider 内换模型（不用再传 key）。
///
/// 换完自动重判视觉能力（并落盘）—— 模型能不能看图是它自己的属性。
async fn set_model(State(st): State<Arc<AppState>>, Json(body): Json<ModelBody>) -> Response {
    if body.model.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "model 不能为空").into_response();
    }
    let current = st.llm();
    let current_id = current.as_ref().map(crate::providers::identify);
    let mut p = match (&body.provider, current) {
        // 换到另一家：用设置页存下的那家的 Key，思考强度沿用
        (Some(id), cur) if current_id != Some(id.as_str()) => {
            let Some(creds) = st.provider_creds(id) else {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("{} 还没有配置 API Key", crate::providers::display_name(id)),
                )
                    .into_response();
            };
            let Some(mut p) = st.provider_for(id, &creds, "") else {
                return (StatusCode::BAD_REQUEST, "这家服务商的配置不完整").into_response();
            };
            p.reasoning_effort = cur.and_then(|c| c.reasoning_effort);
            p
        }
        (_, Some(cur)) => cur,
        (_, None) => return (StatusCode::BAD_REQUEST, "还没有配置 LLM").into_response(),
    };
    p.model = body.model.trim().to_string();
    if let Some(e) = body.reasoning_effort {
        p.reasoning_effort = crate::llm::normalize_effort(&e);
    }
    let (vision, pdf) = switch_provider(&st, &p).await;
    Json(json!({
        "ok": true,
        "model": p.model,
        "provider": crate::providers::identify(&p),
        "vision": vision,
        "pdf": pdf,
        "reasoningEffort": p.reasoning_effort,
    }))
    .into_response()
}

/// `GET /api/session?rev=…` → 服务端的会话历史，转成前端 `Message[]` 的形状。
///
/// 前端刷新/重建后用它恢复对话（否则消息只活在 JS 内存里）；agent 在服务端
/// 跑着时前端也会轮询它。
///
/// 轮询带上次拿到的 `rev`：一致就只回一句 `unchanged`。不然每次轮询都要把
/// 整段历史（可能几百 KB）重新拼成 JSON 再传一遍 —— 一段长任务（比如一条
/// 跑几分钟的 `apk add`）期间内容根本没变，而那要传几十次。
///
/// 另外两个参数让它能「只给要显示的那些」：
///
/// - `tail=N`：**只给最后 N 条**（视图消息的条数）。前端一屏只看得到几条，
///   没必要把整段历史（含每个 50KB 的 bash 输出）都传过去 —— 长会话首次打开
///   就是几 MB。不传 / `0` = 整段（脚本、调试那条路照旧）。
/// - `before=<from>`：往前翻一页（`from` 就是上一次响应里的那个字段，原样带回来）。
///   历史是只追加的，往前翻永远是在读**已经定了的**东西，所以这一路不带 rev、
///   不参与增量那一套。
///
/// 响应里的 `from` / `hasMore` 是给客户端的窗口指针：`messages` 是完整视图里
/// `[from, from + messages.len())` 那一段，`hasMore` = 上面还有没有更早的。
async fn get_session(State(st): State<Arc<AppState>>, Query(q): Query<SessionQuery>) -> Response {
    // **必须带 id**：服务端不再有「当前会话」这个概念 —— 前端手里一直有 id
    //（地址栏 `/s/<id>`），带过来就行。`sessionId` 为空的那一小段（刚点「新对话」、
    // 还没建）前端本来也不会来问。
    let id = {
        let store = st.chat.read().await;
        q.id.as_deref()
            .and_then(|id| store.get(id))
            .map(|s| s.id.clone())
    };
    let Some(id) = id else {
        return need_session("id");
    };

    // 往前翻一页（用户往上滚）：只要那一窗消息
    if let Some(before) = q.before {
        return Json(session_page_body(&st, &id, before, q.window()).await).into_response();
    }

    let mut v = session_body(&st, &id, &q.rev, q.tail.unwrap_or(0), q.from).await;
    // 哪个会话：前端按它过滤排队那几条
    v["session"] = json!(id);
    // 上一个回合是怎么失败的（没在跑时才报）。排队消息接着开的回合没有人订阅它的流，
    // 错误只有这一条路能让界面看见；前台回合的错误刷新之后也还在
    if !st.is_busy(&id) {
        if let Some(e) = st.turn_error(&id) {
            v["turnError"] = json!(e);
        }
    }
    Json(v).into_response()
}

#[derive(Deserialize)]
struct SessionStreamQuery {
    #[serde(default)]
    id: Option<String>,
}

/// `GET /api/session/stream?id=<sid>` → 附着到某个会话当前正在跑的回合流。
///
/// 用于：
/// - `continue_with_queued` 续跑的回合（没有原始 `POST /api/chat` 连接订阅）；
/// - 刷新页面、切后台回来、LRU 淘汰后重新切回、或多设备同时看同一会话。
///
/// 如果该会话当前没有活跃回合，返回 200 SSE 并立即发 `[DONE]`，由前端调用
/// `/api/session` 对齐最终历史状态。
async fn session_stream(
    State(st): State<Arc<AppState>>,
    Query(q): Query<SessionStreamQuery>,
) -> Response {
    let Some(id) = q.id.filter(|s| !s.is_empty()) else {
        return need_session("id");
    };
    match st.active_turn(&id) {
        Some(turn) => sse_from_subscription(turn.stream.subscribe(true)),
        None => sse_from_subscription(crate::turn_stream::Subscription {
            base_view_index: None,
            replay: Vec::new(),
            snapshot_seq: 0,
            live: None,
            include_base: false,
        }),
    }
}

/// 往前翻一页的正文（`?before=<from>`）：`before` 是客户端手上那窗的起点。
///
/// 只回 `messages` / `from` / `hasMore` —— 排队、用量、rev 那些是**当前**的事，
/// 跟一页历史没关系；混在一起发反而要让客户端去分辨哪些能用。
async fn session_page_body(st: &AppState, id: &str, before: usize, limit: usize) -> Value {
    if let Err(e) = st.ensure_loaded(id).await {
        return json!({ "messages": [], "from": before, "hasMore": true, "error": format!("{e:#}") });
    }
    let store = st.chat.read().await;
    let Some(sess) = store.get(id) else {
        return json!({ "messages": [], "from": 0, "hasMore": false });
    };
    if !sess.resident() {
        // 刚读完又被 gc 放掉了（极少见）：这一页先不发，让客户端下次再要 ——
        // 回 hasMore: true 而不是 false，不然那一截历史就静悄悄地看不到了
        return json!({ "messages": [], "from": before, "hasMore": true });
    }
    let (start, end) = crate::agent::session_page(sess, before, limit);
    let from = crate::agent::session_view_count_before(sess, start);
    // **和首屏同一套截断**。以前这里走的是不截断的 `session_view_range`：
    // 一页就能把几个 50KB 的 bash 输出原样传回去，而且不截断的 part 没有
    // `truncated` / `chars`，前端“点开看全文”的折叠条件（`MessageList.svelte`）
    // 对它们不成立 —— 同一段历史从首屏看是折叠的、从翻页进来是整段展开。
    json!({
        "messages": crate::agent::session_view_range_clipped(
            sess,
            start,
            end,
            crate::agent::PART_PREVIEW_CHARS,
        ),
        "from": from,
        "hasMore": from > 0,
    })
}

/// `get_session` 的正文（不含 `session` / `turnError` 这两个每条路都要带的字段）。
///
/// `tail` = 尾部窗口的条数（`0` = 整段）；`client_from` = 客户端手上那窗的起点
/// （增量补丁的下标要按它翻译，见下）。
async fn session_body(
    st: &AppState,
    id: &str,
    client_rev: &str,
    tail: usize,
    client_from: Option<usize>,
) -> Value {
    // 「进行中」看的是**这个**会话：别的会话在跑不影响这里发消息
    let busy = st.is_busy(id);
    // 不活跃的会话消息不在内存里，先读回来
    if let Err(e) = st.ensure_loaded(id).await {
        return json!({ "messages": [], "queued": [], "rev": "", "busy": busy, "error": format!("{e:#}") });
    }

    // 读锁一直持到拼完 —— rev 和它对应的那份 messages 必须来自同一个瞬间，
    // 不然客户端会存下一个「对不上的 rev」，之后就永远以为自己是最新的。
    // 排队等着交给模型的那些（界面上的「排队中」）。**每次都要带**：它们的变化
    // 不进 `rev`（那是消息的版本号），光看 rev 是看不出「这条交出去了」的。
    let queued = crate::agent::queued_view(&st.queued_list(id));
    // token 用量（输入框那个上下文圆环）。`unchanged` 那条路不带它（它只在有 LLM
    // 调用时才变，那时 rev 也一定变了）。在拿会话读锁**之前**取：缓存没命中时
    // 要去阻塞池读库，别拿着锁等。
    let usage = st.usage_of(id).await;

    let default_workdir = st
        .linux()
        .filter(|sb| sb.is_native())
        .and_then(|sb| sb.workspace())
        .map(|w| w.display().to_string());
    let is_native = default_workdir.is_some();

    let store = st.chat.read().await;
    let Some(sess) = store.get(id) else {
        return json!({
            "messages": [], "queued": queued, "rev": "", "busy": false, "from": 0, "hasMore": false,
            "workdir": default_workdir,
        });
    };
    let workdir = if is_native {
        sess.workdir.clone().or(default_workdir)
    } else {
        None
    };
    if !sess.resident() {
        // 读进来之后、拿锁之前又被放掉了（极少见）：让客户端下次再来
        return json!({ "unchanged": true, "queued": queued, "rev": client_rev, "busy": busy, "workdir": workdir });
    }
    let rev = session_rev(sess);
    if !client_rev.is_empty() && client_rev == rev {
        return json!({ "unchanged": true, "queued": queued, "rev": rev, "busy": busy, "workdir": workdir });
    }

    // 增量：客户端上次的 rev 里有 (会话 id, epoch, 已存消息数)。同一个会话、
    // **同一个 epoch**（没被清空过）、且它手上的消息数没超过当前 → 只补差的那段，
    // 见 `session_patch`。
    //
    // epoch 不能省：清空之后长度可能在两次轮询之间又长过旧值（另一个标签页/脚本
    // `/api/reset` 之后又聊了几句），只看长度会把“整段换了”当成“接着长”。
    //
    // **下标要翻译**：补丁里的 `replaceFrom` 是整段视图的下标，而客户端手上可能只有
    // 尾部那一窗（`tail=N`）—— 它那边的下标比整段的小 `client_from`。落点在它手上
    // 那窗之外（说明它离得太远，比如从冻住里醒来）就退到下面「重发尾部窗口」。
    // 不带 `client_from` 的（脚本、老客户端）按整段算，和以前一模一样。
    // 客户端拿的是**清空之前**的历史（epoch 对不上）：这一份是全量，而且前端
    // 不能拿它跟本地那条按 id 合并 —— 清空后 DB 下标从 0 重新数，`u1`/`a2` 这些
    // id 会和旧消息撞上，靠 id 复用对象会把旧内容留在屏幕上（见 `reset` 字段）。
    let mut reset = false;
    if let Some((cid, client_epoch, client_len)) = parse_rev(client_rev) {
        if cid == sess.id && client_epoch != sess.epoch {
            reset = true;
        }
        if cid == sess.id && client_epoch == sess.epoch && client_len <= sess.messages.len() {
            let p = crate::agent::session_patch(sess, client_len);
            let base = client_from.unwrap_or(0);
            if p.replace_from >= base {
                drop(store);
                return json!({
                    "messages": p.messages,
                    "queued": queued,
                    "rev": rev,
                    "busy": busy,
                    "append": true,
                    "replaceFrom": p.replace_from - base,
                    "keepParts": p.keep_parts,
                    "usage": usage,
                    "workdir": workdir,
                });
            }
        }
    }

    // 尾部窗口（`tail = 0` 就是整段）。起点落在回合边界上，见 `session_tail_start`。
    let start = crate::agent::session_tail_start(sess, tail);
    let from = crate::agent::session_view_count_before(sess, start);
    // **界面这条路截断**：reasoning / tool 正文各留 400 字，带上 `truncated` +
    // `chars`，点开面板时走 `/api/part` 取全文。实测一个 10 条消息的窗口能到
    // 190 KB，其中 96% 是屏幕上不显示的 reasoning / tool 输出（reasoning 只渲染
    // 一行摘要、tool 只有一个折叠行）。截完大约 20 KB。
    //
    // 调试脚本要全文的那条路（`/api/debug/session`）不走这里，见它的 `full`。
    let msgs = crate::agent::session_view_range_clipped(
        sess,
        start,
        sess.messages.len(),
        crate::agent::PART_PREVIEW_CHARS,
    );
    drop(store);

    // busy 让前端知道「服务端还在跑」—— App 切到后台时 agent 不会停，
    // 切回来要能看出还在进行中，而不是以为卡住了。
    json!({
        "messages": msgs,
        "queued": queued,
        "rev": rev,
        "busy": busy,
        "usage": usage,
        "from": from,
        "hasMore": from > 0,
        // 整段换过了（`/api/reset`）：前端要**整份换掉**，不能按 id 和旧消息合并
        // —— 清空后下标从 0 重数，id 会和旧消息撞上。
        "reset": reset,
        "workdir": workdir,
    })
}

/// 从 rev 里解出 (会话 id, epoch, 已存消息数)。格式见 `session_rev`。
fn parse_rev(rev: &str) -> Option<(&str, u32, usize)> {
    let mut it = rev.split(':');
    let id = it.next()?;
    let epoch = it.next()?.parse().ok()?;
    let len = it.next()?.parse().ok()?;
    if id.is_empty() {
        return None;
    }
    Some((id, epoch, len))
}

/// `GET /api/debug/request?session=<id>` 的参数
#[derive(Deserialize)]
struct DebugReqQuery {
    #[serde(default)]
    session: Option<String>,
}

#[derive(Deserialize)]
struct SessionQuery {
    /// 客户端上次拿到的版本号。空 = 全量要一份。
    #[serde(default)]
    rev: String,
    /// 要哪个会话。**必填**（服务端没有「当前会话」了）。
    #[serde(default)]
    id: Option<String>,
    /// 只给最后 `tail` 条视图消息（`0` / 不给 = 整段）。界面首屏就带它。
    #[serde(default)]
    tail: Option<usize>,
    /// 往前翻一页：要「视图下标 < before」那一窗（`before` = 上一次响应里的 `from`）。
    #[serde(default)]
    before: Option<usize>,
    /// 客户端手上那窗的起点（`from`）。增量补丁的下标按它翻译。
    #[serde(default)]
    from: Option<usize>,
}

impl SessionQuery {
    /// 一窗多大（往前翻一页的默认档；前端每次都带 `tail`，这儿只是它没带时的兑底）。
    ///
    /// 和前端那个 `MSG_WINDOW` 同一个数：两侧对不上的话，要么白传（服务端
    /// 给多了）要么半天翻不出一屏（给少了）。
    fn window(&self) -> usize {
        self.tail.filter(|n| *n > 0).unwrap_or(10)
    }
}

/// 会话版本号。**只看元数据，不碰消息内容**，所以便宜。
///
/// 带 `id`：切换会话时长度和时间戳很容易撞车，撞了客户端就会一直拿着
/// 上一个会话的消息不动。
///
/// 带 `epoch`：`/api/reset` 之后长度可能又长过旧值，只看 (id, len, updated_at)
/// 认不出「整段换了」—— DB 层的 `plan()` 用同一个字段防的就是这件事。
/// 最后一个 `updated_at` 只用来让 rev 变化（不参与解析）。
fn session_rev(sess: &crate::agent::ChatSession) -> String {
    format!(
        "{}:{}:{}:{}",
        sess.id,
        sess.epoch,
        sess.message_count(),
        sess.updated_at
    )
}

// ---------------------------------------------------------------------------
// 调试接口（`/api/debug/*`）
// ---------------------------------------------------------------------------
//
// 存在的理由只有一个：**从电脑上对着真机调，不用重装 APK、也不用手点手机屏幕**。
// 服务本身只听 127.0.0.1（连手机要 `adb forward`，见 scripts/agentctl.py），
// 所以这些接口不会暴露到网上。

/// `GET /api/debug/state` → 一眼看全运行时状态。
///
/// 原本要敲六个接口（health / sessions / linux / llm …）才能拼出来，
/// 而调试时最想要的就是「现在到底什么情况」。前端不用它。
async fn debug_state(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let provider = st.llm();
    let sessions = {
        let store = st.chat.read().await;
        json!({
            "count": store.sessions.len(),
        })
    };

    Json(json!({
        "version": VERSION,
        "git": crate::state::GIT,
        "platform": std::env::consts::OS,
        "port": st.port.load(std::sync::atomic::Ordering::Relaxed),
        "device": st.device().map(|d| d.name()),
        "busySessions": st.busy_sessions(),
        "sessions": sessions,
        "linux": st.linux().map(|s| json!({
            "rootfs": s.rootfs().display().to_string(),
            "host": s.is_native(),
            "sharedStorage": s.has_shared_storage(),
        })),
        "browser": st.browser().map(|b| b.describe()),
        // 持久化目录（安卓上是 <filesDir>）。调试时要 adb pull 会话库就用它，不用猜路径。
        "dataDir": st
            .data_dir
            .read()
            .ok()
            .and_then(|g| g.clone())
            .map(|p| p.display().to_string()),
        "llm": provider.map(|p| json!({
            "name": p.name,
            "model": p.model,
            "baseUrl": p.base_url,
            "reasoningEffort": p.reasoning_effort,
        })),
        "systemPrompt": {
            "chars": st.system_prompt().chars().count(),
            "overridden": st.system_prompt_overridden(),
        },
        // 内存：`rss` 是内核看到的，`inUse` 是业务真在用的。两者差的那一大块
        // 是分配器攥着的碎片（不是泄漏）—— 只看 RSS 会去优化一个不存在的问题。
        // 单位统一用 MB（留一位小数）。glibc（桌面 Linux）上 `inUse`/`free` 都问得到；
        // macOS / 安卓问不到，给 `null`。见 `mem` 模块。
        "memory": memory_json(),
    }))
}

/// `mem::report()` 的 JSON 形状（`/api/debug/state` 的 `memory`）。
fn memory_json() -> Value {
    let r = crate::mem::report();
    let mb = |b: Option<u64>| b.map(|b| (b as f64 / 1048576.0 * 10.0).round() / 10.0);
    json!({
        "rss": mb(r.rss),
        "inUse": mb(r.in_use),
        "free": mb(r.free),
    })
}

/// `GET /api/debug/request` → **下一次**会发给 provider 的完整请求体。
///
/// 调提示词、查 prompt cache 的时候不用猜：它就是模型将看到的东西
/// （`messages[0]` 是历史里的系统提示词，`tools` 是当前工具表）。
///
/// 说是「预测」是因为真的发的时候，历史里可能先补上一条新的系统提示词
/// （`ensure_system_prompt`）—— 这里也照做，所以和实际发送一致。
async fn debug_request(
    State(st): State<Arc<AppState>>,
    Query(q): Query<DebugReqQuery>,
) -> Response {
    let Some(p) = st.llm() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "未配置 LLM provider").into_response();
    };

    // **要带 session**：服务端没有「当前会话」了（见 `POST /api/chat` 那段）。
    // 调提示词的人（`agentctl`）本来就知道自己在看哪条。
    let Some(sid) = q.session.filter(|s| !s.is_empty()) else {
        return need_session("session");
    };
    let exists = st.chat.read().await.get(&sid).is_some();
    if !exists {
        return (StatusCode::NOT_FOUND, format!("没有这个会话: {sid}")).into_response();
    }
    if let Err(e) = st.ensure_loaded(&sid).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
    }
    let mut sess = {
        let store = st.chat.read().await;
        // 拷一份：不想持着锁做拼装，而这是手动的调试接口，不在乎这点开销
        match store.get(&sid) {
            Some(s) => s.clone(),
            None => return (StatusCode::NOT_FOUND, "没有这个会话").into_response(),
        }
    };
    crate::agent::ensure_system_prompt(&mut sess, &st.system_prompt());

    // 和真正发出去的一致：按解析出来的协议偏好给请求体
    let images = st.cached_supports_images(&p);
    let files = st.cached_supports_files(&p);
    let body = match p.transport() {
        crate::llm::Transport::Responses => crate::agent::build_responses_request(
            &sess,
            st.platform(),
            &p.model,
            images,
            files,
            p.reasoning_effort.as_deref(),
        )
        .and_then(|r| Ok(serde_json::to_value(&r)?)),
        crate::llm::Transport::Chat => crate::agent::build_request(
            &sess,
            st.platform(),
            &p.model,
            images,
            files,
            p.reasoning_effort.as_deref(),
        )
        .and_then(|r| Ok(serde_json::to_value(&r)?)),
    };
    match body {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

/// `GET /api/debug/tools` → 当前工具表（就是发给模型的 `tools` 字段）。
///
/// 存在的意义：沙箱里的 `agent tools` 靠它回答「我自己有哪些工具」，
/// 不用去翻整份请求体。给的是 Chat Completions 的形态（嵌套 `function`）。
async fn debug_tools(State(st): State<Arc<AppState>>) -> Response {
    match serde_json::to_value(crate::agent::tool_definitions(st.platform())) {
        Ok(v) => Json(json!({ "tools": v })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

#[derive(Deserialize)]
struct SystemPromptBody {
    /// **原样**使用（不做 trim）：调提示词时字节必须可控。
    /// 空串 = 恢复成编译进二进制的那一版。
    #[serde(default)]
    text: String,
}

/// `POST /api/debug/system-prompt` → 运行时换一份系统提示词。
///
/// 不重装 APK 就能调提示词，只改内存（重启回到编译进去的那份，`prompt::system_prompt`）。
///
/// 换提示词**不会动老会话的前缀**：`ensure_system_prompt` 会把新的作为一条
/// system 消息追加在历史末尾，老前缀原样保留、缓存照命中
/// （见 docs/03-prompt-cache.md §3.1）。
///
/// ```sh
/// curl -s localhost:8787/api/debug/system-prompt \
///   -H 'content-type: application/json' \
///   -d "$(python3 -c 'import json,sys;print(json.dumps({"text":open("p.txt").read()}))')"
/// ```
async fn debug_set_system_prompt(
    State(st): State<Arc<AppState>>,
    Json(body): Json<SystemPromptBody>,
) -> impl IntoResponse {
    let on = !body.text.is_empty();
    st.set_system_prompt(if on { Some(body.text) } else { None });
    let chars = st.system_prompt().chars().count();
    // 覆盖是内存态、重启就没了，但当时必须是看得见的 —— 否则
    // “为什么它的表现和代码里写的不一样”能查半天。
    st.log(
        "warn",
        if on {
            format!("系统提示词已被运行时覆盖（{chars} 字符），重启后回到编译进去的那版")
        } else {
            "系统提示词已恢复成编译进去的那版".to_string()
        },
    );
    Json(json!({ "ok": true, "overridden": on, "chars": chars }))
}

/// `GET /api/sessions?tail=…&before=…` → 侧边栏的「最近对话」列表（游标分页）。
///
/// 一页 20 条（`tail` 不给时）。不分页的话一千条会话就是 150 KB，而抽屉一屏只看
/// 得见十条 —— 手机上那是几百毫秒的白等，前端还要一次挂一千个节点。
///
/// 游标是上一页最后一条的 `(createdAt, id)`（`before` = `"<createdAt>:<id>"`）：
/// 排序是创建时间倒序 + id 倒序，所以「后面那页」就是二元组更小的那些。不用
/// offset —— 新建会话会插到最前面，offset 分页在那种情况下会重复 / 漏行。
#[derive(Deserialize)]
struct SessionsQuery {
    /// 一页多少条。`0` / 不给 = 全给（CLI、脚本、老的调用方）
    #[serde(default)]
    tail: Option<usize>,
    /// 从哪一条之后接着给：上一页最后一条的 `"<createdAt>:<id>"`
    #[serde(default)]
    before: Option<String>,
}

/// 一页多少条（`tail` 不给时的默认档）。一屏十条左右，留一屏余量。
const SESSIONS_PAGE: usize = 20;

async fn list_sessions(
    State(st): State<Arc<AppState>>,
    Query(q): Query<SessionsQuery>,
) -> impl IntoResponse {
    let busy = st.busy_sessions();
    let limit = q.tail.unwrap_or(SESSIONS_PAGE);
    // 游标拆成 `(createdAt, id)`。拆不开（老的 / 手写的）就当没给：从头来
    let before = q.before.as_deref().and_then(|b| {
        b.split_once(':').and_then(|(ts, id)| {
            let ts: u64 = ts.parse().ok()?;
            let id = id.trim();
            (!id.is_empty()).then_some((ts, id))
        })
    });
    let store = st.chat.read().await;
    let (mut list, has_more, next) = store.list_page(before, limit);
    // 会话总数（`agentctl doctor` 的「会话库 N 个会话」还要它，一页看不出总数）
    let total = store.sessions.iter().filter(|s| s.has_content()).count();
    drop(store);
    // 抽屉里给正在跑的会话打个点：切走了也知道它还在干活
    for s in &mut list {
        let running = s["id"]
            .as_str()
            .is_some_and(|id| busy.iter().any(|b| b == id));
        s["busy"] = json!(running);
    }
    Json(json!({
        "sessions": list,
        // 还有更早的吗（侧边栏滚到底就按 `next` 再要一页）
        "hasMore": has_more,
        // 下一页的游标：`?before=<它>`。`null` = 到底了
        "next": next,
        "total": total,
    }))
}

/// `GET /api/search?q=…` → 跨会话搜消息正文。
///
/// 侧边栏顶上那个搜索框就靠它。命中回 `{ id, title, role, snippet, updatedAt }`
/// （见 `SessionStore::search`），点一下就是普通的切会话（纯前端动作：改地址 +
/// 按 id 拉消息，不通知服务端 —— 服务端根本没有「当前会话」这个概念）。
#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

async fn search_sessions(
    State(st): State<Arc<AppState>>,
    Query(SearchQuery { q }): Query<SearchQuery>,
) -> impl IntoResponse {
    // 第一阶段：持有会话读锁，**只扫内存里的**（纯 CPU，不碰盘）。
    //
    // 以前整个搜索都在锁里做，而它会为每个不在内存里的会话读一次库 —— 读库期间
    // 所有 `append()`（每个工具结果都走）全部排队。抽屉搜索是 180ms 去抖的，
    // 打字快一点就是连续几次。
    let plan = {
        let store = st.chat.read().await;
        // 每个会话最多 3 条、总共 60 条：侧边栏不是搜索页，再多也看不过来
        store.search(&q, 3, 60)
    };
    // 锁已放：需要读库的那几条在阻塞池里补。仍然是串行的（一个会话一整段 JSON，
    // 几十个会话全并行反而把 4 个阻塞线程占满）。
    let db = st.db();
    let hits = tokio::task::spawn_blocking(move || {
        plan.finish(3, 60, |id| {
            db.as_ref().and_then(|d| d.load_messages(id).ok())
        })
    })
    .await
    .unwrap_or_default();
    Json(json!({ "q": q, "hits": hits }))
}

#[derive(Deserialize, Default)]
struct NewSessionBody {
    #[serde(default)]
    workdir: Option<String>,
}

/// `POST /api/sessions` → 新建会话
///
/// 只是建一条空会话并回它的 id（可选带 `workdir` 初始化桌面工作目录）。
/// **不动任何「当前会话」** —— 服务端已经没有那个概念了（见 `SessionStore` 的注释）。
async fn new_session(State(st): State<Arc<AppState>>, body: axum::body::Bytes) -> Response {
    let parsed: NewSessionBody = if body.iter().all(|b| b.is_ascii_whitespace()) {
        NewSessionBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(b) => b,
            Err(e) => return bad_request(&format!("请求体 JSON 无效: {e}")),
        }
    };
    let req_workdir = parsed
        .workdir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let workdir = if let Some(raw) = req_workdir {
        let Some(sb) = st.linux() else {
            return bad_request("Linux 环境尚未就绪");
        };
        if !sb.is_native() {
            return bad_request("只有桌面原生模式支持切换工作目录");
        }
        let home = sb.home_dir();
        let target = match expand_tilde(&raw, home.as_deref()) {
            Ok(p) => p,
            Err(e) => return bad_request(&e),
        };
        match tokio::task::spawn_blocking(move || {
            sb.validate_workspace(target)
                .map(|p| p.display().to_string())
                .map_err(|e| format!("{e:#}"))
        })
        .await
        {
            Ok(Ok(c)) => Some(c),
            Ok(Err(e)) => return bad_request(&e),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
        }
    } else {
        None
    };

    let mut store = st.chat.write().await;
    let id = store.create();
    if let Some(ref wd) = workdir {
        if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == id) {
            sess.workdir = Some(wd.clone());
        }
    }
    drop(store);
    st.mark_sessions_dirty();
    Json(json!({ "id": id, "workdir": workdir })).into_response()
}

#[derive(Deserialize)]
struct RenameBody {
    id: String,
    title: String,
}

/// `POST /api/sessions/rename` → 重命名会话
async fn rename_session(State(st): State<Arc<AppState>>, Json(body): Json<RenameBody>) -> Response {
    let mut store = st.chat.write().await;
    match store.sessions.iter_mut().find(|s| s.id == body.id) {
        Some(s) => {
            let t = body.title.trim();
            s.title = t.chars().take(60).collect();
            drop(store);
            st.mark_sessions_dirty();
            Json(json!({ "ok": true })).into_response()
        }
        None => (StatusCode::NOT_FOUND, "没有这个会话").into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteBody {
    id: String,
}

#[derive(Deserialize)]
struct ReadBody {
    id: String,
}

/// `POST /api/sessions/read` → 标成已读（侧边栏那个「已完成未读」绿点消失）。
///
/// 服务端不记「用户正在看哪条」，所以「看过了」由前端在切会话 / 回合收尾时
/// 显式报过来。
async fn mark_session_read(
    State(st): State<Arc<AppState>>,
    Json(body): Json<ReadBody>,
) -> Response {
    let changed = {
        let mut store = st.chat.write().await;
        match store.sessions.iter_mut().find(|s| s.id == body.id) {
            Some(s) => {
                let was = s.unread;
                s.unread = false;
                was
            }
            None => return (StatusCode::NOT_FOUND, "没有这个会话").into_response(),
        }
    };
    if changed {
        st.mark_sessions_dirty();
    }
    Json(json!({ "ok": true })).into_response()
}

/// `POST /api/sessions/delete` → 删除会话
async fn delete_session(State(st): State<Arc<AppState>>, Json(body): Json<DeleteBody>) -> Response {
    st.delete_session(&body.id).await;
    #[cfg(not(target_os = "android"))]
    st.browser_hub.cleanup_session_tabs(&body.id);
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct UnqueueBody {
    session: String,
    id: String,
}

/// `POST /api/sessions/unqueue` → 撤掉一条**还在排队**的用户消息。
///
/// 界面上「排队中」那条气泡左边那个 ×。已经交给模型的撤不掉（那时它是历史了），
/// 这时回 `removed: false` —— 不是什么错误，界面刷新一下就看到它已经落进正文了。
async fn unqueue(State(st): State<Arc<AppState>>, Json(body): Json<UnqueueBody>) -> Response {
    let removed = st.unqueue(&body.session, &body.id).await;
    Json(json!({ "ok": true, "removed": removed })).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForkBody {
    session: String,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    view_index: Option<usize>,
}

/// `POST /api/sessions/fork` → 从某条已发送的用户消息处分支出一条新会话。
///
/// 新会话保留该用户消息之前的所有历史和 `workdir`，原会话原封不动；
/// 如果那条用户消息带了附件，把附件重新放进 `pending_attachments` 并返回给前端，
/// 紧接着发送编辑后的消息时就能无缝继承原附件。
async fn fork_session(State(st): State<Arc<AppState>>, Json(body): Json<ForkBody>) -> Response {
    let sid = body.session.trim().to_string();
    if sid.is_empty() {
        return need_session("session");
    }
    if let Err(e) = st.ensure_loaded(&sid).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
    }

    let (new_id, workdir, attachments) = {
        let mut store = st.chat.write().await;
        let Some(orig) = store.get(&sid) else {
            return (StatusCode::NOT_FOUND, "没有这个会话").into_response();
        };
        let cut_idx = body
            .message_id
            .as_deref()
            .and_then(|id| id.strip_prefix('u'))
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&i| {
                matches!(
                    orig.messages.get(i),
                    Some(crate::agent::ChatMessage::User { .. })
                )
            })
            .or_else(|| {
                body.view_index.and_then(|v| {
                    crate::agent::session_boundaries(orig)
                        .into_iter()
                        .find(|&(n, i)| {
                            n == v
                                && matches!(
                                    orig.messages.get(i),
                                    Some(crate::agent::ChatMessage::User { .. })
                                )
                        })
                        .map(|(_, i)| i)
                })
            });
        let Some(cut_idx) = cut_idx else {
            return bad_request("找不到要分支的用户消息");
        };

        let attachments = match orig.messages.get(cut_idx) {
            Some(crate::agent::ChatMessage::User { attachments, .. }) => attachments.clone(),
            _ => Vec::new(),
        };

        let mut new_sess = crate::agent::ChatSession::new();
        new_sess.messages = orig.messages[..cut_idx].to_vec();
        new_sess.workdir = orig.workdir.clone();
        let has_prior_user = new_sess
            .messages
            .iter()
            .any(|m| matches!(m, crate::agent::ChatMessage::User { .. }));
        if has_prior_user && !orig.title.is_empty() {
            let base = orig.title.trim_end_matches(" · 分支");
            new_sess.title = format!("{base} · 分支").chars().take(60).collect();
        }

        let new_id = new_sess.id.clone();
        let workdir = new_sess.workdir.clone();
        store.sessions.push(new_sess);
        (new_id, workdir, attachments)
    };

    let mut uploads = Vec::with_capacity(attachments.len());
    for a in attachments {
        uploads.push(json!({
            "id": a.id,
            "name": a.name,
            "mime": a.mime,
            "kind": a.kind,
            "url": format!("/api/attachment/{}", a.id),
        }));
        st.add_pending_attachment(a);
    }

    st.mark_sessions_dirty();
    Json(json!({
        "id": new_id,
        "workdir": workdir,
        "attachments": uploads,
    }))
    .into_response()
}

/// `POST /api/reset?session=<id>` → 清空一条会话的历史。
///
/// **要带 session**：服务端没有「当前会话」了，所以「清空我正看着的那条」
/// 这句话得由调用方说清楚是哪条。
async fn reset(State(st): State<Arc<AppState>>, Query(q): Query<DebugReqQuery>) -> Response {
    let sid = q.session.unwrap_or_default();
    match st.reset_session(&sid).await {
        Ok(()) => {
            st.log("info", "会话已清空");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(why) => (StatusCode::CONFLICT, why).into_response(),
    }
}

/// 一个现生成的 id（客户端没给 `id` 时用：脚本 / agentctl）。
fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// agent loop → SSE 的通道容量。
///
/// 有界的：每一步的正文/思考 delta 都不能丢，满了两端就互相等（背压）；而
/// 阶段性工具输出（`preliminary`）满了直接丢（前端对它是整份替换，见
/// `agent::send`）。以前是无界的 —— 客户端挂着连接不读（WebView 被挂起、
/// 手机网络很慢）时，一条跑几十分钟的命令能把它撑到几百 MB。
const CHUNK_QUEUE: usize = 256;

/// 「这条消息排上队了」的回应：一条只有一帧（`data-queued`）的流。
///
/// 刻意**和正常回合同一种形状**（SSE + 同一个 header）：前端那一路就多一个
/// 「先看首帧」的判断，不用为一个状态分出一条 HTTP 分支。
fn queued_response(id: &str) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<serde_json::Value>(1);
    let _ = tx.try_send(sse::queued(id));
    drop(tx); // 通道关掉 → 转发任务补上 [DONE]
    sse_response(rx)
}

/// 把 chunk 通道包成带正确 header 的 SSE 响应，并在结束时补 `[DONE]`。
///
/// 上游是**有界**通道（见 `CHUNK_QUEUE`）：正文/思考 delta 有背压，阶段性
/// 工具输出（每 120ms 一份、每份最多 64KB 的尾部快照）满了直接丢 —— 这种东西
/// 只有最新的一份有用。每次把积压的一批取出来时，被后来者盖掉的快照也扔掉
/// （`coalesce`）。
fn sse_response(mut rx: tokio::sync::mpsc::Receiver<serde_json::Value>) -> Response {
    let (out_tx, out_rx) =
        tokio::sync::mpsc::channel::<Result<SseEvent, std::convert::Infallible>>(64);

    tokio::spawn(async move {
        while let Some(first) = rx.recv().await {
            let mut batch = vec![first];
            while let Ok(v) = rx.try_recv() {
                batch.push(v);
            }
            for v in coalesce(batch) {
                if out_tx
                    .send(Ok(SseEvent::default().data(v.to_string())))
                    .await
                    .is_err()
                {
                    return; // 客户端断开
                }
            }
        }
        // 上游通道关闭 = 回合结束
        let _ = out_tx.send(Ok(SseEvent::default().data(sse::DONE))).await;
    });

    let mut res = Sse::new(ReceiverStream::new(out_rx))
        .keep_alive(KeepAlive::default())
        .into_response();
    res.headers_mut().insert(
        sse::STREAM_HEADER,
        HeaderValue::from_static(sse::STREAM_HEADER_VALUE),
    );
    res
}

/// 把 `TurnStream::subscribe` 拿到的「快照 + 实时广播」包成 SSE 响应，结束时补 `[DONE]`。
fn sse_from_subscription(sub: crate::turn_stream::Subscription) -> Response {
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Result<SseEvent, Infallible>>(64);

    tokio::spawn(async move {
        if sub.include_base {
            if let Some(idx) = sub.base_view_index {
                let base = sse::data_part("stream-base", json!({ "viewIndex": idx }));
                if out_tx
                    .send(Ok(SseEvent::default().data(base.to_string())))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        for v in sub.replay {
            if out_tx
                .send(Ok(SseEvent::default().data(v.to_string())))
                .await
                .is_err()
            {
                return;
            }
        }
        if let Some(mut rx) = sub.live {
            // 慢客户端落后（Lagged）或回合结束（Closed）→ 退出循环，
            // 补 [DONE] 让前端重连或对账
            while let Ok((seq, first)) = rx.recv().await {
                let mut batch = Vec::new();
                if seq >= sub.snapshot_seq
                    && (sub.include_base || !crate::turn_stream::is_stream_base(&first))
                {
                    batch.push(first);
                }
                while let Ok((s, v)) = rx.try_recv() {
                    if s >= sub.snapshot_seq
                        && (sub.include_base || !crate::turn_stream::is_stream_base(&v))
                    {
                        batch.push(v);
                    }
                }
                for v in coalesce(batch) {
                    if out_tx
                        .send(Ok(SseEvent::default().data(v.to_string())))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
        let _ = out_tx.send(Ok(SseEvent::default().data(sse::DONE))).await;
    });

    let mut res = Sse::new(ReceiverStream::new(out_rx))
        .keep_alive(KeepAlive::default())
        .into_response();
    res.headers_mut().insert(
        sse::STREAM_HEADER,
        HeaderValue::from_static(sse::STREAM_HEADER_VALUE),
    );
    res
}

/// 扔掉一批 chunk 里被盖掉的工具阶段性输出：同一个工具调用后面还有输出
/// （阶段性的或最终的）时，前面那份快照没有意义 —— 前端是整份替换，不是拼接。
fn coalesce(batch: Vec<Value>) -> Vec<Value> {
    let output_of = |v: &Value| -> Option<String> {
        (v["type"] == "tool-output-available")
            .then(|| v["toolCallId"].as_str().map(str::to_string))
            .flatten()
    };
    let mut later: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut keep = vec![true; batch.len()];
    for (i, v) in batch.iter().enumerate().rev() {
        let Some(id) = output_of(v) else { continue };
        if v["preliminary"] == true && later.contains(&id) {
            keep[i] = false;
        }
        later.insert(id);
    }
    batch
        .into_iter()
        .zip(keep)
        .filter_map(|(v, k)| k.then_some(v))
        .collect()
}

// ---------------------------------------------------------------------------
// WebSocket
// ---------------------------------------------------------------------------

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    State(st): State<Arc<AppState>>,
) -> Response {
    // WebSocket 不受 CORS 管：手机浏览器里随便一个网页都能连
    // ws://127.0.0.1:<端口>，然后给设备下指令。只放行本机来源（App 自己、
    // Vite 开发服务器）、**同源**的页面（局域网里用手机浏览器开电脑上的核心时，
    // 来源是 `http://192.168.x.x:8787`，就是我们自己），和不带 Origin 的非浏览器
    // 客户端。沙箱里的 HTML 是 opaque origin（Origin: null），也挡在外面；
    // `sandbox.localhost` 那个源和 Host 对不上，同样挡住。
    if let Some(origin) = headers.get(axum::http::header::ORIGIN) {
        let origin = origin.to_str().unwrap_or("");
        let host = headers
            .get(axum::http::header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if !is_loopback_origin(origin) && !is_same_origin(origin, host) {
            return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
        }
    }
    ws.on_upgrade(move |socket| ws_loop(socket, st))
}

/// 内置 Chrome 扩展的 WebSocket 入口（`/api/browser/ws`）。
///
/// 只允许来自 Chrome 扩展（`Origin: chrome-extension://...`）或不带 Origin 的
/// 本机客户端接入，拒绝普通网页源，防止任意网页劫持浏览器控制通道。
#[cfg(not(target_os = "android"))]
async fn browser_ws_upgrade(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    State(st): State<Arc<AppState>>,
) -> Response {
    if let Some(origin) = headers.get(axum::http::header::ORIGIN) {
        let origin = origin.to_str().unwrap_or("");
        if !origin.starts_with("chrome-extension://") {
            return (
                StatusCode::FORBIDDEN,
                "only chrome extension origin allowed",
            )
                .into_response();
        }
    }
    let hub = st.browser_hub.clone();
    ws.on_upgrade(move |socket| hub.handle_socket(socket))
}

#[cfg(target_os = "android")]
async fn browser_ws_upgrade() -> Response {
    (StatusCode::NOT_FOUND, "not available on android").into_response()
}

#[cfg(not(target_os = "android"))]
async fn browser_status(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(st.browser_hub.status())
}

#[cfg(target_os = "android")]
async fn browser_status(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "connected": st.browser().is_some(),
        "backend": "webview",
        "android": true,
    }))
}

/// 一次性读取待上传给浏览器扩展的本地文件（`GET /api/browser/upload-file/{id}`）。
#[cfg(not(target_os = "android"))]
async fn browser_upload_file(
    State(st): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let Some((path, _filename, mime_type)) = st.browser_hub.take_staged_file(&id) else {
        return (
            StatusCode::NOT_FOUND,
            "staged upload file not found or expired",
        )
            .into_response();
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (StatusCode::OK, [(header::CONTENT_TYPE, mime_type)], bytes).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("read failed: {e}"),
        )
            .into_response(),
    }
}

#[cfg(target_os = "android")]
async fn browser_upload_file(
    State(_st): State<Arc<AppState>>,
    UrlPath(_id): UrlPath<String>,
) -> Response {
    (StatusCode::NOT_FOUND, "not supported on android").into_response()
}

#[cfg(not(target_os = "android"))]
fn virtual_desktop_json(st: &AppState) -> Value {
    if let Some(vd) = st.virtual_desktop() {
        return serde_json::to_value(vd.status()).unwrap_or(Value::Null);
    }
    crate::vdesktop::probe_status()
        .and_then(|s| serde_json::to_value(s).ok())
        .unwrap_or(Value::Null)
}

#[cfg(target_os = "android")]
fn virtual_desktop_json(_st: &AppState) -> Value {
    Value::Null
}

/// 虚拟桌面状态（`/api/desktop/status`）。
async fn desktop_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    let v = virtual_desktop_json(&st);
    if v.is_null() {
        Json(json!({
            "available": false,
            "active": false,
            "display": Value::Null,
            "vnc": false,
            "geometry": Value::Null,
            "backend": Value::Null,
            "wm": Value::Null,
            "hint": Value::Null,
        }))
    } else {
        Json(v)
    }
}

/// 按需启动虚拟桌面（`POST /api/desktop/start`）。幂等：已启动直接返回当前状态。
#[cfg(not(target_os = "android"))]
async fn desktop_start(State(st): State<Arc<AppState>>) -> Json<Value> {
    if let Some(vd) = st.virtual_desktop() {
        if vd.vnc_port().is_some() {
            return Json(serde_json::to_value(vd.status()).unwrap_or(Value::Null));
        }
    }
    let vd = tokio::task::spawn_blocking(crate::vdesktop::VirtualDesktop::start_now)
        .await
        .ok();
    let Some(vd) = vd else {
        return Json(virtual_desktop_json(&st));
    };
    let status = vd.status();
    if let Some(disp) = vd.display() {
        if let Some(sb) = st.linux() {
            sb.set_display(Some(disp.to_string()));
        }
        tracing::info!("虚拟桌面已按需启动: DISPLAY={disp} (vnc={})", status.vnc);
        st.set_virtual_desktop(Arc::new(vd));
    } else if let Some(hint) = status.hint.as_deref() {
        tracing::warn!("{hint}");
    }
    Json(serde_json::to_value(status).unwrap_or(Value::Null))
}

#[cfg(target_os = "android")]
async fn desktop_start(State(st): State<Arc<AppState>>) -> Json<Value> {
    desktop_status(State(st)).await
}

/// 关闭虚拟桌面并释放 Xvnc / WM 进程（`POST /api/desktop/stop`）。
#[cfg(not(target_os = "android"))]
async fn desktop_stop(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.clear_virtual_desktop();
    if let Some(sb) = st.linux() {
        sb.set_display(None);
    }
    tracing::info!("虚拟桌面已停止");
    desktop_status(State(st)).await
}

#[cfg(target_os = "android")]
async fn desktop_stop(State(st): State<Arc<AppState>>) -> Json<Value> {
    desktop_status(State(st)).await
}

#[derive(Deserialize, Default)]
struct DesktopChromeReq {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

/// 在虚拟桌面里一键启动 / 查看 / 关闭托管 Chrome（`POST /api/desktop/chrome`，`agent chrome` 走它）。
#[cfg(not(target_os = "android"))]
async fn desktop_chrome(
    State(st): State<Arc<AppState>>,
    Json(req): Json<DesktopChromeReq>,
) -> Response {
    let action = req.action.as_deref().unwrap_or("start");
    match action {
        "status" => {
            let vd = st.virtual_desktop();
            let running = vd.as_ref().is_some_and(|v| v.chrome_running());
            let disp = vd
                .as_ref()
                .and_then(|v| v.display().map(str::to_string))
                .unwrap_or_else(|| "未启动".to_string());
            let ext_connected = st.browser_hub.status()["connected"]
                .as_bool()
                .unwrap_or(false);
            plain(format!(
                "虚拟桌面：{disp}\n托管 Chrome：{}\n内置扩展连接：{}",
                if running { "运行中" } else { "未运行" },
                if ext_connected {
                    "已连接"
                } else {
                    "未连接"
                }
            ))
        }
        "stop" => {
            let stopped = st.virtual_desktop().is_some_and(|v| v.stop_chrome());
            if stopped {
                plain("已关闭托管 Chrome".to_string())
            } else {
                plain("当前没有运行中的托管 Chrome".to_string())
            }
        }
        "start" => {
            // 1. 确保虚拟桌面已启动（按需拉起）
            let vd = if let Some(existing) = st.virtual_desktop().filter(|v| v.display().is_some())
            {
                existing
            } else {
                let started =
                    tokio::task::spawn_blocking(crate::vdesktop::VirtualDesktop::start_now)
                        .await
                        .ok();
                let Some(started) = started else {
                    return plain("错误：启动虚拟桌面失败".to_string());
                };
                let Some(disp) = started.display().map(str::to_string) else {
                    let hint = started
                        .status()
                        .hint
                        .unwrap_or_else(|| "虚拟桌面未能启动".to_string());
                    return plain(format!("错误：{hint}"));
                };
                if let Some(sb) = st.linux() {
                    sb.set_display(Some(disp));
                }
                let arc = Arc::new(started);
                st.set_virtual_desktop(arc.clone());
                arc
            };

            // 2. 在该虚拟桌面里启动托管 Chrome
            let url = req.url.clone();
            let vd2 = vd.clone();
            let res = tokio::task::spawn_blocking(move || vd2.launch_chrome(url.as_deref()))
                .await
                .map_err(|e| format!("启动任务异常：{e}"))
                .and_then(|r| r);

            match res {
                Ok(info) => {
                    if info.already_running {
                        if let Some(u) = req.url.as_deref().filter(|s| !s.trim().is_empty()) {
                            plain(format!(
                                "已在运行中的 Chrome（{}，{}）打开：{u}",
                                info.display, info.binary
                            ))
                        } else {
                            plain(format!(
                                "Chrome 已在虚拟桌面 {} 运行（{}）",
                                info.display, info.binary
                            ))
                        }
                    } else {
                        plain(format!(
                            "Chrome 已在虚拟桌面 {} 启动（{}，可在 Web UI 顶栏「远程桌面」查看和接管）",
                            info.display, info.binary
                        ))
                    }
                }
                Err(e) => plain(format!("错误：{e}")),
            }
        }
        other => plain(format!(
            "错误：不支持的动作「{other}」（可选：start / status / stop）"
        )),
    }
}

#[cfg(target_os = "android")]
async fn desktop_chrome(
    State(_st): State<Arc<AppState>>,
    Json(_req): Json<DesktopChromeReq>,
) -> Response {
    plain("错误：Android 不支持虚拟桌面 Chrome，请直接使用 agent browser".to_string())
}

/// 虚拟桌面 VNC 的 WebSocket 桥接入口（`/api/desktop/ws`）。
///
/// 走与 `/api/ws` 相同的同源 / 本机 Origin 校验，并且受外层 `require_auth` 保护；
/// 本机 VNC 端口只监听 127.0.0.1，不直接暴露到网卡。
#[cfg(not(target_os = "android"))]
async fn desktop_ws_upgrade(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    State(st): State<Arc<AppState>>,
) -> Response {
    if let Some(origin) = headers.get(axum::http::header::ORIGIN) {
        let origin = origin.to_str().unwrap_or("");
        let host = headers
            .get(axum::http::header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if !is_loopback_origin(origin) && !is_same_origin(origin, host) {
            return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
        }
    }
    let Some(port) = st.virtual_desktop().and_then(|vd| vd.vnc_port()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "virtual desktop VNC is not available",
        )
            .into_response();
    };
    ws.on_upgrade(move |socket| desktop_ws_bridge(socket, port))
}

#[cfg(target_os = "android")]
async fn desktop_ws_upgrade(
    _ws: WebSocketUpgrade,
    _headers: axum::http::HeaderMap,
    State(_st): State<Arc<AppState>>,
) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "virtual desktop is not supported on android",
    )
        .into_response()
}

#[cfg(not(target_os = "android"))]
async fn desktop_ws_bridge(mut socket: WebSocket, port: u16) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Ok(mut tcp) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else {
        let _ = socket.send(Message::Close(None)).await;
        return;
    };
    let _ = tcp.set_nodelay(true);
    let mut buf = vec![0u8; 64 * 1024];

    loop {
        tokio::select! {
            ws_msg = socket.recv() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if tcp.write_all(&data).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
            n = tcp.read(&mut buf) => {
                match n {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if socket.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

/// `Origin`（`http://host:port`）和请求的 `Host` 头是不是同一个地址。
fn is_same_origin(origin: &str, host: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    !host.is_empty() && rest.trim_end_matches('/').eq_ignore_ascii_case(host)
}

fn is_loopback_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    let host = match host.rfind(':') {
        Some(i) if !host.ends_with(']') => &host[..i],
        _ => host,
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

// ---------------------------------------------------------------------------
// 沙箱文件：`preview:` 协议的落点
// ---------------------------------------------------------------------------
//
// AI 在回复里写 `[报告](preview:/root/report.html)` 或
// `![图](preview:/root/chart.png)`，前端把它改写成 `/sandbox/root/…`
// 打到这里。按 URL 路径直接映射，所以 HTML 里的相对路径（css/js/图片）
// 天然能用。
//
// 安全：这些文件是 AI 写的（内容和脚本可能来自网上）。它们要是和 App 同源，
// 页面里的任何脚本都能带着 App 的凭据 cookie 调 `/api/linux` —— 在挂着整个
// 内部存储的沙箱里跑命令。两条路：
//
// - **`sandbox.localhost:<端口>`（网页就该在这里开）**：独立的源（见
//   `SANDBOX_HOST` / `split_origins`），碰不到 App 的凭据，所以不加 CSP
//   sandbox —— localStorage / IndexedDB 这些正常能用。查看器的 iframe 和
//   agent 的浏览器都开这个。
// - `127.0.0.1:<端口>`（和 App 同源）：图片 / 音视频 / 文本这些 App 自己取的
//   还走这里。一律加 `Content-Security-Policy: sandbox` —— 页面是 opaque
//   origin，读不到 /api/*、连不上 WebSocket（见 ws_upgrade 的 Origin 检查）。
//
// 路径越界和符号链接逃逸由 LinuxSandbox::resolve_path 挡。

/// 路径上的沙箱钥匙对不对（见 `state::Auth`）。不对一律 404，不说为什么。
fn sandbox_key_ok(st: &AppState, key: &str) -> bool {
    same_secret(key, &st.sandbox_key())
}

async fn sandbox_root(State(st): State<Arc<AppState>>, UrlPath(key): UrlPath<String>) -> Response {
    if !sandbox_key_ok(&st, &key) {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_sandbox(&st, &key, "/workspace/", true, None).await
}

async fn sandbox_file(
    State(st): State<Arc<AppState>>,
    UrlPath((key, path)): UrlPath<(String, String)>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if !sandbox_key_ok(&st, &key) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // 目录要带结尾斜杠，否则页面里的相对链接会解析到上一级
    let trailing = uri.path().ends_with('/');
    let range = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    serve_sandbox(&st, &key, &format!("/{path}"), trailing, range).await
}

/// 沙箱文件的 Content-Type。
///
/// ⚠️ **不能直接信 `mime_guess`**：`.sh` → `application/x-sh`、`.py` →
/// `text/x-python`、`.json` → `application/json` —— 这些类型 WebView 不保证
/// 当文本渲染，iframe 里就是一片空白（点开一个 `.sh` 链接是空的）。
///
/// 规则：
/// - 网页**和它要的子资源**（html/css/js/json/xml）按原样 —— 生成的网页靠这个能跑
/// - 图片 / 音视频 / 字体 / pdf 按原样 —— 浏览器认识
/// - 其余一律 `text/plain`（先嗅一下像不像文本；不像就 octet-stream 让它下载）
async fn sandbox_mime(host: &std::path::Path, name: &str) -> String {
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    let e = mime.essence_str();
    let keep = e == "text/html"
        || e == "application/xhtml+xml"
        || e == "text/css"
        || e == "application/javascript"
        || e == "text/javascript"
        || e == "application/json"
        || e.ends_with("+json")
        || e == "application/xml"
        || e == "text/xml"
        || e.starts_with("image/")
        || e.starts_with("audio/")
        || e.starts_with("video/")
        || e.starts_with("font/")
        || e == "application/pdf"
        || e == "application/wasm";
    if keep {
        return if e.starts_with("text/") || e.ends_with("json") || e.ends_with("xml") {
            format!("{e}; charset=utf-8")
        } else {
            e.to_string()
        };
    }
    if looks_like_text(host).await {
        "text/plain; charset=utf-8".to_string()
    } else {
        "application/octet-stream".to_string()
    }
}

/// 开头这 4KB 像不像文本：没有 NUL、也没有 \n \r \t 之外的控制字符。
///
/// 用「像不像文本」而不是扩展名白名单：代码文件的后缀太多太杂
/// （`.sh` `.py` `.rs` `.toml` `.env` `.gitignore` …），而二进制倒是很好认。
async fn looks_like_text(host: &std::path::Path) -> bool {
    use tokio::io::AsyncReadExt;
    let Ok(mut f) = tokio::fs::File::open(host).await else {
        return false;
    };
    let mut buf = vec![0u8; 4096];
    let n = match f.read(&mut buf).await {
        Ok(n) => n,
        Err(_) => return false,
    };
    buf[..n]
        .iter()
        .all(|&b| b == b'\n' || b == b'\r' || b == b'\t' || b >= 0x20)
}

/// 沙箱里的错误页（找不到 / 越界 / 沙箱没起来）。
///
/// 为什么要 HTML 而不是一行 `text/plain`：这东西多数时候是给**查看器里的用户**
/// 看的（iframe 里）。一行小字很容易被当成「网页打开是空白」，也说不清为什么没了。
/// 所以页面上直接写明：哪个路径、可能的原因，以及**东西该放哪**。
fn sandbox_error(status: StatusCode, guest: &str, reason: &str) -> Response {
    let title = match status {
        StatusCode::NOT_FOUND => "沙箱里没有这个文件",
        StatusCode::FORBIDDEN => "不能访问这个路径",
        StatusCode::SERVICE_UNAVAILABLE => "沙箱没起来",
        _ => "读不了这个文件",
    };
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'>\
         <meta name=color-scheme content='dark light'>\
         <title>{title}</title><style>body{{font:15px/1.7 system-ui;background:#000000;color:#f9f9f7;\
         margin:0;padding:26px 20px}}code{{background:#262624;padding:2px 6px;border-radius:6px;\
         word-break:break-all}}h3{{margin:0 0 12px}}p{{color:#9c9a92;margin:12px 0}}\
         b{{color:#f9f9f7}}\
         /* 浅色：和前端一套色（见 web/src/app.css）—— 这页开在 App 的 WebView 里，\
            不跟就成了一整页黑压在白界面里 */\
         @media (prefers-color-scheme:light){{body{{background:#fcfcfb;color:#1c1c1b}}\
         code{{background:#eae9e4}}p{{color:#5f5e5a}}b{{color:#1c1c1b}}}}</style>\
         <h3>{title}</h3>\
         <p><code>{path}</code></p>\
         <p>{reason}</p>\
         <p><b>App 重装或清数据会清空沙箱内部</b>（<code>/root</code>、<code>/usr</code> 这些）；\
         放在 <code>/workspace</code>（手机内部存储的 Agent 文件夹）里的东西不会丢。\
         让 agent 重新生成一次就行。</p>",
        title = title,
        path = esc(guest),
        reason = esc(reason),
    );
    let mut res = (status, axum::response::Html(html)).into_response();
    sandbox_headers(&mut res, "text/html; charset=utf-8");
    res
}

/// 沙箱页面统一的响应头
fn sandbox_headers(res: &mut Response, mime: &str) {
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(mime) {
        h.insert(axum::http::header::CONTENT_TYPE, v);
    }
    h.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "sandbox allow-scripts allow-forms allow-modals allow-popups allow-downloads",
        ),
    );
    // 文件随时会被 AI 改写，别缓存
    h.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
}

async fn serve_sandbox(
    st: &Arc<AppState>,
    key: &str,
    guest: &str,
    trailing: bool,
    range: Option<String>,
) -> Response {
    let Some(sb) = st.linux() else {
        return sandbox_error(
            StatusCode::SERVICE_UNAVAILABLE,
            guest,
            "Linux 沙箱没有初始化。",
        );
    };
    // URL 路径总以 `/` 开头，但 `resolve_path` 里的家目录写法是不带前导 `/` 的 `~` / `~/...`。
    let resolve_guest = if guest == "/~" || guest.starts_with("/~/") {
        &guest[1..]
    } else {
        guest
    };
    let host = match sb.resolve_path(resolve_guest) {
        Ok(p) => p,
        Err(e) => return sandbox_error(StatusCode::FORBIDDEN, guest, &format!("{e:#}")),
    };

    let meta = match tokio::fs::metadata(&host).await {
        Ok(m) => m,
        Err(_) => {
            return sandbox_error(
                StatusCode::NOT_FOUND,
                guest,
                "它可能被删过，或者路径写错了。",
            )
        }
    };

    if meta.is_dir() {
        if !trailing {
            let to = format!("/sandbox/{key}{}/", guest.trim_end_matches('/'));
            return axum::response::Redirect::to(&to).into_response();
        }
        let index = host.join("index.html");
        if index.is_file() {
            return serve_bytes(&index, "index.html", None).await;
        }
        return dir_listing(guest, &host).await;
    }

    serve_bytes(&host, guest, range).await
}

/// 流式返回文件，支持 `Range`。
///
/// 音视频必须支持区间请求：<video> 拖进度条就是发 Range，服务端不认
/// 的话只能从头播、拖不动。顺带大文件也不再整个读进内存。
async fn serve_bytes(host: &std::path::Path, name: &str, range: Option<String>) -> Response {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let mut file = match tokio::fs::File::open(host).await {
        Ok(f) => f,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let len = file.metadata().await.map_or(0, |m| m.len());

    let mime = sandbox_mime(host, name).await;

    let span = match range.as_deref().map(|r| parse_range(r, len)) {
        Some(Some(s)) => Some(s),
        Some(None) => {
            let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{len}")) {
                res.headers_mut()
                    .insert(axum::http::header::CONTENT_RANGE, v);
            }
            return res;
        }
        None => None,
    };

    let (status, start, count) = match span {
        Some((a, b)) => (StatusCode::PARTIAL_CONTENT, a, b - a + 1),
        None => (StatusCode::OK, 0, len),
    };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let stream = tokio_util::io::ReaderStream::new(file.take(count));
    let mut res = (status, axum::body::Body::from_stream(stream)).into_response();
    sandbox_headers(&mut res, &mime);
    let h = res.headers_mut();
    h.insert(
        axum::http::header::ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    if let Ok(v) = HeaderValue::from_str(&count.to_string()) {
        h.insert(axum::http::header::CONTENT_LENGTH, v);
    }
    if let Some((a, b)) = span {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {a}-{b}/{len}")) {
            h.insert(axum::http::header::CONTENT_RANGE, v);
        }
    }
    res
}

/// `bytes=a-b` / `bytes=a-` / `bytes=-n` → 闭区间 `[a, b]`。
/// 不满足（越界、多段）返回 None。
fn parse_range(header: &str, len: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || len == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            (len.saturating_sub(n), len - 1)
        }
        (a, "") => (a.parse().ok()?, len - 1),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.min(len - 1)),
    };
    (a <= b && a < len).then_some((a, b))
}

/// 没有 index.html 的目录：给一个简单的文件列表
async fn dir_listing(guest: &str, host: &std::path::Path) -> Response {
    let mut entries: Vec<(String, bool)> = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(host).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let dir = e.file_type().await.is_ok_and(|t| t.is_dir());
            entries.push((e.file_name().to_string_lossy().into_owned(), dir));
        }
    }
    entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let mut html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'>\
         <meta name=color-scheme content='dark light'>\
         <title>{t}</title><style>body{{font:15px system-ui;background:#000000;color:#f9f9f7;\
         margin:0;padding:12px 16px}}a{{color:inherit;text-decoration:none;display:block;\
         padding:10px 0;border-bottom:1px solid #262624}}.d{{color:#9c9a92}}\
         /* 浅色：和前端一套色（见 web/src/app.css）*/\
         @media (prefers-color-scheme:light){{body{{background:#fcfcfb;color:#1c1c1b}}\
         a{{border-bottom-color:#e7e6e1}}.d{{color:#5f5e5a}}}}</style>\
         <p class=d>{t}</p>",
        t = esc(guest)
    );
    if !guest.trim_end_matches('/').is_empty() {
        html.push_str("<a href='../' class=d>..</a>");
    }
    for (name, dir) in entries {
        let slash = if dir { "/" } else { "" };
        let _ = write!(
            html,
            "<a href=\"{h}{slash}\">{n}{slash}</a>",
            h = esc(&name),
            n = esc(&name)
        );
    }
    let mut res = html.into_response();
    sandbox_headers(&mut res, "text/html; charset=utf-8");
    res
}

/// 回合状态的 SSE 流（手机壳订阅它：刷通知栏那一行、起停前台服务）。
///
/// 为什么不直接用 `/api/ws`：壳那边（Kotlin）不想为一个「只收不发」的小用途引一个
/// WebSocket 客户端（握手 + 帧解析得自己写）；SSE 就是「HTTP 长连接 + 几行 `data:`」，
/// `HttpURLConnection` 读一行处理一行就完了。两边发的是**同一个 `Event` 的 JSON**。
///
/// 连上先补一帧当前状态（`AppState::turn_snapshot`）：订阅者可能在回合跑了一半才连上
/// （壳刚起、刚从系统冻住里醒来、网络刚回来），而一条 `bash` 可能几分钟不产生变化 ——
/// 不补的话它的通知栏就一直空着。
///
/// 鉴权走和其他 `/api/*` 一样的中间件（token cookie / 配对凭据），所以「手机连电脑上的
/// 核心」那条也能用同一个客户端订阅。
async fn turns_stream(State(st): State<Arc<AppState>>) -> Response {
    let mut rx = st.tx.subscribe();
    let (tx, out_rx) = tokio::sync::mpsc::channel::<Result<SseEvent, Infallible>>(64);

    tokio::spawn(async move {
        for ev in st.turn_snapshot() {
            if send_turn(&tx, &ev).await.is_err() {
                return;
            }
        }
        'stream: loop {
            match rx.recv().await {
                // 只转发回合状态。这条流不是事件总线，日志/设备事件不捎带
                Ok(ev @ (Event::Turn { .. } | Event::TurnActive { .. })) => {
                    if send_turn(&tx, &ev).await.is_err() {
                        break; // 客户端断开
                    }
                }
                Ok(_) => {}
                // 慢了可能正好丢掉 turn(active:false) / turn_active(false)：补一份快照对齐状态
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    for ev in st.turn_snapshot() {
                        if send_turn(&tx, &ev).await.is_err() {
                            break 'stream;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    Sse::new(ReceiverStream::new(out_rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// 把一条事件塞进 SSE 流。
async fn send_turn(
    tx: &tokio::sync::mpsc::Sender<Result<SseEvent, Infallible>>,
    ev: &Event,
) -> Result<(), ()> {
    let Ok(json) = serde_json::to_string(ev) else {
        return Ok(()); // 序列化不了就丢这一帧，不值得把整条流掐了
    };
    tx.send(Ok(SseEvent::default().data(json)))
        .await
        .map_err(|_| ())
}

async fn ws_loop(mut socket: WebSocket, st: Arc<AppState>) {
    let mut rx = st.tx.subscribe();
    // 握手：先告诉前端自己在哪、有没有设备
    let hello = Event::Hello {
        port: st.port.load(std::sync::atomic::Ordering::Relaxed),
        version: VERSION.into(),
        platform: std::env::consts::OS.into(),
    };
    if send_event(&mut socket, &hello).await.is_err() {
        return;
    }
    // 刚连上（含断线重连）补一份当前回合快照，避免重连窗口里错过的开始/结束事件卡死前端状态
    for ev in st.turn_snapshot() {
        if send_event(&mut socket, &ev).await.is_err() {
            return;
        }
    }

    'ws: loop {
        tokio::select! {
            // Rust → 前端
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    if send_event(&mut socket, &ev).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("ws subscriber lagged {n} events");
                    for ev in st.turn_snapshot() {
                        if send_event(&mut socket, &ev).await.is_err() {
                            break 'ws;
                        }
                    }
                }
                Err(_) => break,
            },

            // 前端 → Rust
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if let Err(e) = handle_client_msg(&st, t.as_str()).await {
                        st.log("warn", format!("bad ws message: {e}"));
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {} // ping/pong/binary 忽略
                Some(Err(_)) => break,
            },
        }
    }
}

async fn send_event(socket: &mut WebSocket, ev: &Event) -> Result<(), axum::Error> {
    let s = serde_json::to_string(ev).unwrap_or_else(|_| "{}".into());
    socket.send(Message::Text(s.into())).await
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMsg {
    /// 转发一条指令给设备（页面里点「返回 / home」那类按钮走这条）
    Command { cmd: Command },
    /// 前端发起的日志（调试用）
    Log { level: String, msg: String },
}

async fn handle_client_msg(st: &Arc<AppState>, raw: &str) -> anyhow::Result<()> {
    let msg: ClientMsg = serde_json::from_str(raw)?;
    match msg {
        ClientMsg::Command { cmd } => {
            dispatch(st, cmd).await;
        }
        ClientMsg::Log { level, msg } => st.log(&level, format!("[web] {msg}")),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 共享逻辑（HTTP 和 WS 都走这里；将来 uniffi 导出也复用）
// ---------------------------------------------------------------------------

/// 把指令发给设备执行。设备实现可能阻塞，所以走 `spawn_blocking`。
pub async fn dispatch(st: &Arc<AppState>, cmd: Command) -> serde_json::Value {
    let id = uuid::Uuid::now_v7().to_string();
    let kind = cmd_name(&cmd);

    let res = match (st.device(), &cmd) {
        (Some(dev), _) => {
            let cmd_json = match serde_json::to_string(&cmd) {
                Ok(s) => s,
                Err(e) => {
                    return json!({ "id": id, "ok": false, "detail": format!("序列化失败: {e}") })
                }
            };
            tokio::task::spawn_blocking(move || dev.execute(&cmd_json)).await
        }
        // 打开 URI 不需要无障碍：没有设备实现时交给浏览器那条（它不依赖无障碍，
        // 启动时就注进来了）。`agent open` / `$BROWSER` / `xdg-open` 都落在这里。
        (None, Command::Open { url }) if st.browser().is_some() => {
            let host = st.browser().expect("刚查过");
            let action = json!({ "action": "__open_uri", "url": url }).to_string();
            tokio::task::spawn_blocking(move || host.execute(&action).and_then(browser_reply)).await
        }
        (None, _) => {
            return json!({ "id": id, "ok": false, "detail": "没有设备实现（无障碍服务未连上）" })
        }
    };

    let (ok, detail) = match res {
        Ok(Ok(d)) => (true, d),
        Ok(Err(e)) => (false, e),
        Err(e) => (false, format!("任务失败: {e}")),
    };

    st.log(
        if ok { "debug" } else { "warn" },
        format!("cmd {kind} -> {}", if ok { "ok" } else { "err" }),
    );
    st.emit(Event::Ack {
        id: id.clone(),
        ok,
        detail: detail.clone(),
    });

    json!({ "id": id, "ok": ok, "detail": detail })
}

/// 浏览器那边的回执（`{ok, text, error}`）→ 设备指令的 `Result` 形状。
fn browser_reply(raw: String) -> Result<String, String> {
    let v: Value = serde_json::from_str(&raw).map_err(|_| raw.clone())?;
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        Ok(text("text"))
    } else {
        let why = text("text");
        Err(if why.is_empty() { text("error") } else { why })
    }
}

fn cmd_name(c: &Command) -> &'static str {
    match c {
        Command::TapXy { .. } => "tap_xy",
        Command::Swipe { .. } => "swipe",
        Command::Key { .. } => "key",
        Command::Launch { .. } => "launch",
        Command::Open { .. } => "open",
    }
}

#[cfg(test)]
mod tests {
    use super::{is_loopback_origin, is_same_origin, parse_rev, session_page_body, session_rev};

    /// 一个开着凭据、带一个真 rootfs 目录的核心：rootfs/workspace/site/index.html。
    async fn sandbox_core(
        tag: &str,
    ) -> (std::sync::Arc<crate::state::AppState>, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("agent-http-{tag}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("workspace/site")).unwrap();
        std::fs::write(root.join("workspace/site/index.html"), "<h1>hi</h1>").unwrap();
        let st = crate::state::AppState::new();
        st.set_token(Some("s3cret".into()));
        st.set_linux(std::sync::Arc::new(crate::linux::LinuxSandbox::new(
            crate::linux::SandboxConfig {
                proot: "/nonexistent/proot".into(),
                rootfs: root.clone(),
                binds: vec![],
                tmp: None,
                dns: vec![],
                tz_offset_minutes: None,
                loader: None,
                loader32: None,
                env: Default::default(),
                workspace: None,
                shared: None,
            },
        )));
        (st, root)
    }

    /// 两个源分开：`sandbox.localhost` 上只有沙箱文件，而且不关进 opaque origin
    /// （存储能用）；同一个文件从 `127.0.0.1` 取照旧带 CSP sandbox；
    /// 带着正确凭据也别想在沙箱那个源上开 `/api`、`/auth`、App 页面。
    #[tokio::test]
    async fn the_sandbox_origin_serves_only_sandbox_files_and_unsandboxed() {
        let (st, root) = sandbox_core("origin").await;
        let key = st.sandbox_key();
        let (base, c) = serve(st.clone()).await;
        let port = base.rsplit(':').next().unwrap().to_string();
        let sandbox_host = format!("sandbox.localhost:{port}");
        let file = format!("{base}/sandbox/{key}/workspace/site/index.html");

        let r = c
            .get(&file)
            .header("host", &sandbox_host)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert!(
            r.headers().get("content-security-policy").is_none(),
            "独立的源上不该再关进 opaque origin"
        );
        assert_eq!(r.text().await.unwrap(), "<h1>hi</h1>");

        let r = c.get(&file).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let csp = r.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            csp.starts_with("sandbox") && !csp.contains("allow-same-origin"),
            "{csp}"
        );

        for path in ["/api/health", "/auth?t=s3cret", "/"] {
            let r = c
                .get(format!("{base}{path}"))
                .header("host", &sandbox_host)
                .header("x-agent-token", "s3cret")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 404, "{path}");
        }
        // App 那边照常
        let r = c
            .get(format!("{base}/api/health"))
            .header("x-agent-token", "s3cret")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 起一个真的核心服务，返回 (base, 不跟随跳转的 client)。
    async fn serve(st: std::sync::Arc<crate::state::AppState>) -> (String, reqwest::Client) {
        crate::llm::install_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, super::router(st)).await.unwrap() });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        (format!("http://{addr}"), client)
    }

    /// 手机上别的 App 能连 127.0.0.1：没凭据的请求一律挡在 `/api` 外面。
    #[tokio::test]
    async fn the_api_needs_a_token_and_the_app_gets_it_as_a_cookie() {
        let st = crate::state::AppState::new();
        st.set_token(Some("s3cret".into()));
        let key = st.sandbox_key();
        let (base, c) = serve(st).await;

        let status = |r: reqwest::Response| r.status().as_u16();
        assert_eq!(
            status(c.get(format!("{base}/api/health")).send().await.unwrap()),
            401
        );
        assert_eq!(
            status(
                c.post(format!("{base}/api/linux"))
                    .body("{}")
                    .send()
                    .await
                    .unwrap()
            ),
            401,
            "跑命令的接口尤其不能裸奔"
        );
        assert_eq!(
            status(
                c.get(format!("{base}/api/health"))
                    .header("x-agent-token", "wrong")
                    .send()
                    .await
                    .unwrap()
            ),
            401
        );

        // 沙箱里的 agent 命令 / 调试脚本：带头
        let h: serde_json::Value = c
            .get(format!("{base}/api/health"))
            .header("x-agent-token", "s3cret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(h["sandboxKey"], key.as_str());
        // 「现在连的是哪台机器」：桌面上就是这台机器的主机名 ——
        // 名字和 mDNS 广播 / 配对码那两处取的是同一个（`desktop::computer_name`），
        // 界面上显示的和手机搜到的那台得对得上
        assert_eq!(h["computer"], crate::desktop::computer_name().as_str());

        // App 的 WebView：/auth 种 cookie，再跳回首页
        assert_eq!(
            status(c.get(format!("{base}/auth?t=nope")).send().await.unwrap()),
            403
        );
        let r = c.get(format!("{base}/auth?t=s3cret")).send().await.unwrap();
        assert!(r.status().is_redirection());
        assert_eq!(r.headers()["location"], "/", "地址栏里不该留着 token");
        let cookie = r.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(cookie.starts_with("agent_token=s3cret;"), "{cookie}");
        assert!(cookie.contains("HttpOnly"), "页面里的 JS 不该读得到它");
        let pair = cookie.split(';').next().unwrap();
        assert_eq!(
            status(
                c.get(format!("{base}/api/sessions"))
                    .header("cookie", pair)
                    .send()
                    .await
                    .unwrap()
            ),
            200
        );

        // 前端的静态资源不设防
        assert_ne!(status(c.get(format!("{base}/")).send().await.unwrap()), 401);

        // 沙箱文件看路径上的钥匙：错的就是没有（这里没起沙箱，对的钥匙会走到「沙箱没起来」）
        assert_eq!(
            status(
                c.get(format!("{base}/sandbox/wrong/workspace/a.txt"))
                    .send()
                    .await
                    .unwrap()
            ),
            404
        );
        assert_eq!(
            status(
                c.get(format!("{base}/sandbox/{key}/workspace/a.txt"))
                    .send()
                    .await
                    .unwrap()
            ),
            503
        );
    }

    #[test]
    fn only_loopback_origins_may_open_the_websocket() {
        for ok in [
            "http://127.0.0.1:41209",
            "http://localhost:5173",
            "http://[::1]:8787",
            "http://127.0.0.1",
        ] {
            assert!(is_loopback_origin(ok), "{ok}");
        }
        for bad in [
            "null",
            "https://evil.example",
            "http://127.0.0.1.evil.example",
            "http://192.168.0.2:41209",
            "",
        ] {
            assert!(!is_loopback_origin(bad), "{bad}");
        }
        assert!(
            !is_loopback_origin("http://sandbox.localhost:4000"),
            "沙箱那个源不算本机来源"
        );
        // 局域网里用手机浏览器开电脑上的核心：同源放行，别的源不放
        assert!(is_same_origin(
            "http://192.168.0.5:8787",
            "192.168.0.5:8787"
        ));
        assert!(!is_same_origin(
            "http://evil.example:8787",
            "192.168.0.5:8787"
        ));
        assert!(!is_same_origin("null", "192.168.0.5:8787"));
        assert!(!is_same_origin("http://192.168.0.5:8787", ""));
        assert!(
            !is_same_origin("http://sandbox.localhost:8787", "127.0.0.1:8787"),
            "沙箱网页的源不能连 WebSocket"
        );
    }

    /// 翻页那一页**和首屏用同一套截断**。
    ///
    /// 以前 `session_page_body` 走的是不截断的 `session_view_range`：一页就能把
    /// 几个 50KB 的 bash 输出原样传回去（手机上往上滑是最贵的路径），而且不截断
    /// 的 part 没有 `truncated` / `chars`，前端「点开看全文」的折叠条件对它们不
    /// 成立 —— 同一段历史从首屏看是折叠的、从翻页进来是整段展开。
    #[tokio::test]
    async fn 翻页那一页也截断() {
        use crate::agent::{ChatMessage, RecordedToolCall};
        use serde_json::json;

        let st = crate::state::AppState::new();
        let mut sess = crate::agent::ChatSession::new();
        // 三个回合，每回合 user + assistant（长思考 + 长工具输出）
        for t in 0..3 {
            sess.messages.push(ChatMessage::user(format!("问{t}")));
            sess.messages.push(ChatMessage::Assistant {
                content: format!("答{t}").into(),
                reasoning: "想".repeat(1000).into(),
                tool_calls: vec![RecordedToolCall {
                    id: format!("c{t}"),
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                }],
                reasoning_items: vec![],
            });
            sess.messages.push(ChatMessage::Tool {
                tool_call_id: format!("c{t}"),
                content: "输出行\n".repeat(2000).into(),
                images: vec![],
            });
        }
        let id = sess.id.clone();
        st.chat.write().await.sessions.push(sess);

        // 往前翻一页：`before` = 手上这窗的起点。取整段视图的条数，往前限 2 条。
        let total = {
            let store = st.chat.read().await;
            let sess = store.get(&id).unwrap();
            crate::agent::session_view_count_before(sess, sess.messages.len())
        };
        assert!(total >= 3, "至少三个回合");
        let v = session_page_body(&st, &id, total, 2).await;
        let msgs = v["messages"].as_array().expect("messages");
        assert!(!msgs.is_empty(), "翻页应该拿到内容");

        let assistant = msgs
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("这一页里有 assistant");
        let parts = assistant["parts"].as_array().expect("parts");
        let reasoning = parts
            .iter()
            .find(|p| p["type"] == "reasoning")
            .expect("有 reasoning");
        let tool = parts.iter().find(|p| p["type"] == "tool").expect("有 tool");

        // 和首屏完全一样的两个标记：reasoning 截到 400 字、工具输出一个字不给
        assert_eq!(reasoning["truncated"], json!(true), "{reasoning}");
        assert_eq!(reasoning["chars"], json!(1000), "{reasoning}");
        assert_eq!(tool["output"], json!(""), "{tool}");
        assert_eq!(tool["chars"], json!(8000), "{tool}");
        // 前端靠这两个字段决定要不要显示「点开看全文」—— 少一个就退回整段展开
        assert!(tool.get("failed").is_some(), "{tool}");
    }

    /// `/api/reset` 之后长度可能又长过旧值：`rev` 里没有 epoch 的话，服务端会把
    /// 「整段换了」当成「接着长」，增量补丁就把旧对话和新消息拼在一起。
    #[test]
    fn revision_notices_a_reset_even_when_the_length_comes_back() {
        use crate::agent::{ChatMessage, ChatSession};
        let mut s = ChatSession::new();
        s.messages.push(ChatMessage::user("u1"));
        s.messages.push(ChatMessage::System("a1".into()));
        let before = session_rev(&s);
        let (id, epoch, len) = parse_rev(&before).expect("rev 能解");
        assert_eq!(id, s.id);
        assert_eq!(epoch, 0);
        assert_eq!(len, s.messages.len());

        // 清空（epoch+1）之后又长回**同样的长度**
        s.clear();
        s.messages.push(ChatMessage::user("n1"));
        s.messages.push(ChatMessage::System("n2".into()));
        let after = session_rev(&s);
        let (_, epoch2, len2) = parse_rev(&after).expect("rev 能解");
        assert_eq!(len2, len, "长度一样");
        assert_ne!(epoch2, epoch, "长度一样也必须在 rev 里看出整段换过");
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn session_stream_returns_done_when_idle_and_replays_plus_streams_when_busy() {
        use tower::ServiceExt;

        let st = crate::state::AppState::new();
        let sid = st.chat.write().await.create();
        let app = super::router(st.clone());

        // 空闲会话：直接 200 SSE + [DONE]
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/session/stream?id={sid}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(
            r.headers()
                .get(crate::sse::STREAM_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some(crate::sse::STREAM_HEADER_VALUE)
        );
        let body = String::from_utf8(
            axum::body::to_bytes(r.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("data: [DONE]"), "{body}");

        // 活跃会话：先发一段进 replay，订阅后再推实时帧并关闭
        let turn = st.begin_turn(&sid).expect("begin_turn");
        turn.stream.begin_segment(1);
        turn.stream.push(crate::sse::start("m1"));
        turn.stream.push(crate::sse::text_start("t1"));
        turn.stream.push(crate::sse::text_delta("t1", "前半"));

        let turn_bg = turn.clone();
        let st_bg = st.clone();
        let sid_bg = sid.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            turn_bg.stream.push(crate::sse::text_delta("t1", "后半"));
            turn_bg.stream.push(crate::sse::finish());
            turn_bg.stream.close();
            st_bg.end_turn(&sid_bg);
        });

        let r = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/session/stream?id={sid}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let body = String::from_utf8(
            axum::body::to_bytes(r.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("data-stream-base"), "{body}");
        assert!(body.contains("\"viewIndex\":1"), "{body}");
        assert!(body.contains("前半"), "{body}");
        assert!(body.contains("后半"), "{body}");
        assert!(body.contains("data: [DONE]"), "{body}");
    }

    #[tokio::test]
    async fn workdir_api_lists_and_switches_directory() {
        use tower::ServiceExt;

        let root = std::env::temp_dir().join(format!("agent-workdir-{}", uuid::Uuid::now_v7()));
        let sub_a = root.join("Alpha");
        let sub_b = root.join("beta");
        let sub_hidden = root.join(".secret");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        std::fs::create_dir_all(&sub_hidden).unwrap();
        std::fs::write(root.join("file.txt"), "hi").unwrap();

        let st = crate::state::AppState::new();
        st.set_linux(std::sync::Arc::new(crate::linux::LinuxSandbox::native(
            root.clone(),
        )));
        let app = super::router(st.clone());

        // GET /api/workdir
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/workdir")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(v["configurable"], serde_json::json!(true));
        assert_eq!(v["current"], serde_json::json!(root.display().to_string()));

        // GET /api/workdir/list (default hides dotfiles)
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/workdir/list")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = v["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Alpha", "beta"]);

        // GET /api/workdir/list?hidden=1 includes dotfiles
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/workdir/list?hidden=1")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = v["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&".secret"), "{names:?}");

        // POST /api/workdir switches directory
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/workdir")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "path": sub_a.display().to_string() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let canon_a = std::fs::canonicalize(&sub_a).unwrap();
        assert_eq!(st.linux().unwrap().workspace(), Some(canon_a));

        // Invalid dir returns 400
        let r = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/workdir")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "path": root.join("missing").display().to_string() })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 400);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn workdir_api_is_isolated_per_session_and_notifies_model() {
        use tower::ServiceExt;

        let root =
            std::env::temp_dir().join(format!("agent-sess-workdir-{}", uuid::Uuid::now_v7()));
        let dir_a = root.join("proj-a");
        let dir_b = root.join("proj-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let canon_root = std::fs::canonicalize(&root).unwrap();
        let canon_a = std::fs::canonicalize(&dir_a).unwrap();
        let canon_b = std::fs::canonicalize(&dir_b).unwrap();

        let core = super::Core::new();
        let st = core.state.clone();
        st.set_linux(std::sync::Arc::new(crate::linux::LinuxSandbox::native(
            canon_root.clone(),
        )));
        let (sid1, sid2) = {
            let mut g = st.chat.write().await;
            let s1 = g.create();
            g.get_mut(&s1)
                .unwrap()
                .messages
                .push(crate::agent::ChatMessage::User {
                    text: "hello".into(),
                    attachments: vec![],
                });
            let s2 = g.create();
            (s1, s2)
        };
        let app = super::router(st.clone());

        // 为 sid1 切换目录到 dir_a，不应影响全局默认或 sid2
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/workdir")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "path": dir_a.display().to_string(),
                            "session": sid1,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(v["current"], canon_a.display().to_string());
        assert_eq!(v["changed"], true);

        // 全局默认不变
        assert_eq!(st.linux().unwrap().workspace(), Some(canon_root.clone()));

        // GET /api/workdir?session=sid1 vs sid2
        for (sid, expected) in [(&sid1, &canon_a), (&sid2, &canon_root)] {
            let r = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("/api/workdir?session={sid}"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let v: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap(),
            )
            .unwrap();
            assert_eq!(v["current"], expected.display().to_string());
        }

        // sid1 末尾追加了一条 System 通知；同目录重复设不再追加
        {
            let g = st.chat.read().await;
            let s1 = g.get(&sid1).unwrap();
            assert_eq!(s1.messages.len(), 2);
            assert!(matches!(
                &s1.messages[1],
                crate::agent::ChatMessage::System(txt) if txt.contains(&canon_a.display().to_string())
            ));
        }
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/workdir")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "path": dir_a.display().to_string(),
                            "session": sid1,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(v["changed"], false);
        assert_eq!(st.chat.read().await.get(&sid1).unwrap().messages.len(), 2);

        // POST /api/sessions 支持带 workdir 初始化，也兼容空 body
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/sessions")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "workdir": dir_b.display().to_string() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        let sid3 = v["id"].as_str().unwrap().to_string();
        assert_eq!(v["workdir"], canon_b.display().to_string());

        // GET /api/session 返回该会话的 workdir
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/session?id={sid3}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(v["workdir"], canon_b.display().to_string());

        // POST /api/sessions 空 body + application/json 也能正常创建
        let r = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/sessions")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sandbox_preview_supports_tilde_and_double_slash() {
        use tower::ServiceExt;

        // sandbox_page_url 兼容 preview:~/...、preview://~/...、preview:///~/... 与裸 ~/...
        assert_eq!(
            super::sandbox_page_url("preview:~/.agents/tmp/a.html", 9000, "k").as_deref(),
            Some("http://sandbox.localhost:9000/sandbox/k/~/.agents/tmp/a.html")
        );
        assert_eq!(
            super::sandbox_page_url("preview://~/.agents/tmp/a.html", 9000, "k").as_deref(),
            Some("http://sandbox.localhost:9000/sandbox/k/~/.agents/tmp/a.html")
        );
        assert_eq!(
            super::sandbox_page_url("preview:///~/.agents/tmp/a.html", 9000, "k").as_deref(),
            Some("http://sandbox.localhost:9000/sandbox/k/~/.agents/tmp/a.html")
        );
        assert_eq!(
            super::sandbox_page_url("~/.agents/tmp/a.html", 9000, "k").as_deref(),
            Some("http://sandbox.localhost:9000/sandbox/k/~/.agents/tmp/a.html")
        );
        assert_eq!(
            super::sandbox_page_url("preview:a.html", 9000, "k").as_deref(),
            Some("http://sandbox.localhost:9000/sandbox/k/workspace/a.html")
        );

        // /sandbox/<key>/~/... 在 serve_sandbox 中应展开到家目录
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return;
        };
        let probe_name = format!(".agent-preview-tilde-test-{}.txt", uuid::Uuid::now_v7());
        let probe_path = home.join(&probe_name);
        if std::fs::write(&probe_path, "hello-tilde").is_err() {
            return;
        }

        let core = super::Core::new();
        let st = core.state.clone();
        st.set_linux(std::sync::Arc::new(crate::linux::LinuxSandbox::native(
            std::env::temp_dir(),
        )));
        let key = st.sandbox_key();
        let app = super::router(st);

        let r = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/sandbox/{key}/~/{probe_name}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status().as_u16();
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        let _ = std::fs::remove_file(&probe_path);

        assert_eq!(status, 200);
        assert_eq!(body.as_ref(), b"hello-tilde");
    }

    #[tokio::test]
    async fn schedules_api_crud_and_cli() {
        use tower::ServiceExt;

        let core = super::Core::new();
        *core.state.db.write().unwrap() =
            Some(std::sync::Arc::new(crate::db::Db::in_memory().unwrap()));
        let sid = {
            let mut g = core.state.chat.write().await;
            let id = g.create();
            g.get_mut(&id).unwrap().title = "测试会话".into();
            id
        };
        let app = super::router(core.state.clone());

        // 创建绑定当前会话的每日定时任务
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/schedules")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "name": "每日汇报",
                            "prompt": "总结今天的进度",
                            "kind": "daily",
                            "spec": "09:00",
                            "session_mode": "reuse",
                            "session_id": sid,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let sch_id = v["schedule"]["id"].as_str().unwrap().to_string();
        assert_eq!(v["schedule"]["session_title"], "测试会话");
        assert!(v["schedule"]["next_run_ms"].as_u64().is_some());

        // CLI list 能看到刚创建的任务
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/schedule")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "argv": ["list"], "session": sid }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let txt = String::from_utf8(
            axum::body::to_bytes(r.into_body(), 1 << 16)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(txt.contains(&sch_id));
        assert!(txt.contains("每日汇报"));

        // toggle 关闭再删除
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/api/schedules/{sch_id}/toggle"))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"enabled":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap())
                .unwrap();
        assert_eq!(v["schedule"]["enabled"], false);
        assert!(v["schedule"]["next_run_ms"].is_null());

        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/schedules/{sch_id}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn fork_session_branches_before_target_user_message() {
        use crate::agent::{ChatMessage, ChatSession};
        use tower::ServiceExt;

        let core = super::Core::new();
        let st = core.state.clone();
        let orig_id = {
            let mut g = st.chat.write().await;
            let mut s = ChatSession::new();
            s.title = "原始对话".into();
            s.workdir = Some("/tmp/work".into());
            s.messages.push(ChatMessage::System("sys".into()));
            s.messages.push(ChatMessage::user("第一句"));
            s.messages.push(ChatMessage::Assistant {
                content: "第一答".into(),
                reasoning: String::new().into(),
                tool_calls: vec![],
                reasoning_items: vec![],
            });
            s.messages.push(ChatMessage::user("第二句"));
            s.messages.push(ChatMessage::Assistant {
                content: "第二答".into(),
                reasoning: String::new().into(),
                tool_calls: vec![],
                reasoning_items: vec![],
            });
            let id = s.id.clone();
            g.sessions.push(s);
            id
        };
        let app = super::router(st.clone());

        // 按 messageId="u3" 分支第二句：新会话保留 [System, 第一句, 第一答]，原会话不变
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/sessions/fork")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "session": orig_id,
                            "messageId": "u3",
                            "viewIndex": 2,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap())
                .unwrap();
        let forked_id = v["id"].as_str().unwrap().to_string();
        assert_ne!(forked_id, orig_id);
        assert_eq!(v["workdir"], "/tmp/work");
        {
            let g = st.chat.read().await;
            let orig = g.get(&orig_id).unwrap();
            assert_eq!(orig.messages.len(), 5);
            let forked = g.get(&forked_id).unwrap();
            assert_eq!(forked.messages.len(), 3);
            assert_eq!(forked.title, "原始对话 · 分支");
            assert_eq!(forked.workdir.as_deref(), Some("/tmp/work"));
        }

        // 按 viewIndex=0（模拟刚发送还没有 u{i} id 的第一句）：新会话只保留 System，标题留空
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/sessions/fork")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "session": orig_id,
                            "messageId": "client-tmp-id",
                            "viewIndex": 0,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap())
                .unwrap();
        let forked_first = v["id"].as_str().unwrap().to_string();
        {
            let g = st.chat.read().await;
            let forked = g.get(&forked_first).unwrap();
            assert_eq!(forked.messages.len(), 1);
            assert!(forked.title.is_empty());
        }

        // 无效目标返回 400
        let r = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/sessions/fork")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "session": orig_id,
                            "messageId": "u99",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 400);
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn desktop_ws_bridges_binary_frames_to_local_vnc() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tower::ServiceExt;

        // 1. 模拟本机 VNC server：接受连接后发送 RFB 握手，再原样回显客户端发的 12 字节
        let vnc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vnc_port = vnc_listener.local_addr().unwrap().port();
        let vnc_task = tokio::spawn(async move {
            let (mut s, _) = vnc_listener.accept().await.unwrap();
            s.write_all(b"RFB 003.008\n").await.unwrap();
            let mut req = [0u8; 12];
            s.read_exact(&mut req).await.unwrap();
            s.write_all(&req).await.unwrap();
        });

        let st = crate::state::AppState::new();
        // 未配置虚拟桌面时，/api/desktop/status 返回 active=false，/api/desktop/ws 返回 503
        let r_empty = super::router(st.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/desktop/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_empty.status().as_u16(), 200);
        let body = axum::body::to_bytes(r_empty.into_body(), 4096)
            .await
            .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["active"], false);
        assert_eq!(j["vnc"], false);

        // 注入测试用虚拟桌面
        st.set_virtual_desktop(std::sync::Arc::new(
            crate::vdesktop::VirtualDesktop::for_test(":99", Some(vnc_port)),
        ));

        let r_status = super::router(st.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/desktop/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(r_status.into_body(), 4096)
            .await
            .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["active"], true);
        assert_eq!(j["vnc"], true);
        assert_eq!(j["display"], ":99");

        // 2. 起一个真实 HTTP 监听，走 WebSocket 升级验证双向二进制透传
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let app = super::router(st.clone());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(http_listener, app).await;
        });

        let mut client = tokio::net::TcpStream::connect(http_addr).await.unwrap();
        let upgrade = format!(
            "GET /api/desktop/ws HTTP/1.1\r\n\
             Host: {http_addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        client.write_all(upgrade.as_bytes()).await.unwrap();

        // 读完 HTTP 101 响应头（以及可能粘包在后面的首个 WS 帧）
        let mut raw = Vec::new();
        let mut tmp = [0u8; 256];
        let hdr_end = loop {
            let n = client.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            raw.extend_from_slice(&tmp[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let hdr = std::str::from_utf8(&raw[..hdr_end]).unwrap();
        assert!(hdr.starts_with("HTTP/1.1 101"), "unexpected: {hdr}");

        // 解析服务器发来的第 1 个未掩码二进制帧：b"RFB 003.008\n"
        let mut ws_buf = raw[hdr_end..].to_vec();
        while ws_buf.len() < 2 + 12 {
            let n = client.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            ws_buf.extend_from_slice(&tmp[..n]);
        }
        assert_eq!(ws_buf[0], 0x82); // FIN + Binary
        assert_eq!(ws_buf[1], 12);
        assert_eq!(&ws_buf[2..14], b"RFB 003.008\n");

        // 发送一个掩码二进制帧（b"RFB 003.008\n"）到服务端，应收到回显
        let payload = b"RFB 003.008\n";
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = vec![0x82u8, 0x80 | (payload.len() as u8)];
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        client.write_all(&frame).await.unwrap();

        ws_buf.drain(..14);
        while ws_buf.len() < 2 + 12 {
            let n = client.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            ws_buf.extend_from_slice(&tmp[..n]);
        }
        assert_eq!(ws_buf[0], 0x82);
        assert_eq!(ws_buf[1], 12);
        assert_eq!(&ws_buf[2..14], b"RFB 003.008\n");

        vnc_task.await.unwrap();
        srv.abort();
    }
}
