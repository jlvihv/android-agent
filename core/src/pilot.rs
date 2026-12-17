//! 桌面上的浏览器后端：**本机真实浏览器（通过 `ai-browser-pilot` Bridge）**。
//!
//! 完全替代旧的无头 Chrome + CDP 方案（0 CDP）：直接通过 `ai-browser-pilot`
//! 的本地 HTTP Bridge（默认 127.0.0.1:18792，路径 `/api/command`）驱动用户
//! 已经登录的本机 Chrome 扩展，复用真实 Cookie / 登录态 / 插件环境。
//!
//! 环境变量（均为可选，约定大于配置）：
//! - `BROWSER_PILOT_URL`：完整 Bridge 基址（默认本机 18792 端口）
//! - `BROWSER_PILOT_PORT`：端口（默认 `18792`，与 `ai-browser-pilot` 一致）
//! - `AGENT_BROWSER_PILOT=off`（或 `0` / `false`）：显式关闭桌面浏览器后端

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::gc::ShotDir;
use crate::state::BrowserApi;

/// 默认 Bridge 端口（与 `ai-browser-pilot/bridge/config.js` 一致）
const DEFAULT_PORT: u16 = 18792;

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
    "type",
    "get_text",
    "get_readable",
    "wait_for_dom_stable",
    "scroll",
    "screenshot",
    "back",
    "press",
    "find_elements",
    "set_user_agent",
    "js",
    "new_tab",
    "list_tabs",
    "switch_tab",
    "close_tab",
];

/// 发送一条命令到 `ai-browser-pilot` Bridge 的传输层抽象。
/// 生产环境走 HTTP `POST /api/command`；单元测试可注入内存桩，无需绑定端口。
type Transport = Arc<dyn Fn(&str, Value, u64) -> Result<Value, String> + Send + Sync>;

/// 基于 `ai-browser-pilot` 本地 Bridge 的桌面浏览器实现。
pub struct PilotBrowser {
    endpoint: String,
    shots: ShotDir,
    cancelled: AtomicBool,
    transport: Transport,
}

impl PilotBrowser {
    /// 从环境变量构造。默认开启，指向本机 18792 端口；
    /// 只有显式设 `AGENT_BROWSER_PILOT=off|0|false` 时才返回 `None`。
    pub fn from_env(shots: ShotDir) -> Option<Self> {
        if let Ok(flag) = std::env::var("AGENT_BROWSER_PILOT") {
            let v = flag.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "off" | "0" | "false" | "no") {
                return None;
            }
        }
        let endpoint = resolve_endpoint();
        Some(Self::new(endpoint, shots))
    }

    pub fn new(endpoint: String, shots: ShotDir) -> Self {
        let base = endpoint.trim_end_matches('/').to_string();
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let transport = make_http_transport(base.clone(), client);
        Self {
            endpoint: base,
            shots,
            cancelled: AtomicBool::new(false),
            transport,
        }
    }

    #[cfg(test)]
    fn with_transport(endpoint: &str, shots: ShotDir, transport: Transport) -> Self {
        Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            shots,
            cancelled: AtomicBool::new(false),
            transport,
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn call(&self, action: &str, params: Value, timeout_ms: u64) -> Result<Value, String> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err("浏览器动作已取消".into());
        }
        (self.transport)(action, params, timeout_ms)
    }

    fn run(&self, name: &str, a: &Value) -> Result<Value, String> {
        let tab = a.get("tab").and_then(Value::as_i64);
        match name {
            "navigate" => self.act_navigate(a, tab),
            "get_backbone" => self.act_backbone(tab),
            "click" => self.act_click(a, tab),
            "type" => self.act_type(a, tab),
            "get_text" => self.act_get_text(a, tab),
            "get_readable" => self.act_get_readable(tab),
            "wait_for_dom_stable" => self.act_wait_stable(a, tab),
            "scroll" => self.act_scroll(a, tab),
            "screenshot" => self.act_screenshot(a, tab),
            "back" => self.act_back(tab),
            "press" => self.act_press(a, tab),
            "find_elements" => self.act_find_elements(a, tab),
            "set_user_agent" => Err(
                "当前桌面浏览器后端是本机真实 Chrome（ai-browser-pilot），不支持动态切换 UA/视口；请直接按当前浏览器窗口操作"
                    .into(),
            ),
            "js" => self.act_js(a, tab),
            "new_tab" => self.act_new_tab(a),
            "list_tabs" => self.act_list_tabs(),
            "switch_tab" => self.act_switch_tab(a),
            "close_tab" => self.act_close_tab(a),
            other => Err(format!("未知动作: {other}（支持：{}）", ACTIONS.join(" "))),
        }
    }

    fn act_navigate(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let raw = a.get("url").and_then(Value::as_str).unwrap_or("").trim();
        if raw.is_empty() {
            return Err("缺少参数 url".into());
        }
        let target = normalize_url(raw).ok_or_else(|| format!("只支持 http/https：{raw}"))?;
        let data = self.call(
            "open",
            with_tab(json!({ "url": target, "wait": true }), tab),
            LONG_TIMEOUT_MS,
        )?;
        let real = str_field(&data, "url");
        let url = if real.is_empty() { target } else { real };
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
        if let Some(id) = data.get("id").and_then(Value::as_i64).or(tab) {
            out["tab"] = json!(id);
        }
        Ok(out)
    }

    fn act_backbone(&self, tab: Option<i64>) -> Result<Value, String> {
        let data = self.call("snapshot", with_tab(json!({}), tab), DEFAULT_TIMEOUT_MS)?;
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
        attach_page_meta(&mut out, &data, tab);
        Ok(out)
    }

    fn act_click(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let sel = a.get("selector").and_then(Value::as_str).unwrap_or("").trim();
        if !sel.is_empty() {
            let data = self.call(
                "click",
                with_tab(json!({ "target": sel }), tab),
                DEFAULT_TIMEOUT_MS,
            )?;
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
            let mut out = json!({ "ok": true, "text": text });
            attach_page_meta(&mut out, &data, tab);
            return Ok(out);
        }

        if let (Some(x), Some(y)) = (
            a.get("x").and_then(Value::as_i64),
            a.get("y").and_then(Value::as_i64),
        ) {
            let code = format!(
                "(() => {{ \
                    const el = document.elementFromPoint({x}, {y}); \
                    if (!el) return {{ error: '坐标 ({x}, {y}) 处没有元素' }}; \
                    el.click(); \
                    return {{ tag: el.tagName.toLowerCase(), text: (el.innerText || el.getAttribute('aria-label') || '').trim().slice(0, 80), url: location.href, title: document.title }}; \
                }})()"
            );
            let res = self.eval_main(&code, tab, DEFAULT_TIMEOUT_MS)?;
            if let Some(err) = res.get("error").and_then(Value::as_str) {
                return Err(err.to_string());
            }
            let tag = str_field(&res, "tag");
            let label = str_field(&res, "text");
            let mut out = json!({
                "ok": true,
                "text": format!("已点击 ({x}, {y}) <{tag}> {label}"),
            });
            attach_page_meta(&mut out, &res, tab);
            return Ok(out);
        }

        Err("click 需要 selector（或 @eN 引用），或者 x + y".into())
    }

    fn act_type(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let sel = a.get("selector").and_then(Value::as_str).unwrap_or("").trim();
        if sel.is_empty() {
            return Err("缺少参数 selector".into());
        }
        let text = a.get("text").and_then(Value::as_str).unwrap_or("");
        let submit = a.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let data = self.call(
            "fill",
            with_tab(json!({ "target": sel, "text": text, "submit": submit }), tab),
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
        if let Some(t) = tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_get_text(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let sel = a.get("selector").and_then(Value::as_str).unwrap_or("").trim();
        if sel.is_empty() {
            let data = self.call(
                "text",
                with_tab(json!({ "maxLength": TEXT_MAX_CHARS }), tab),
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
            attach_page_meta(&mut out, &data, tab);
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
        let res = self.eval_main(&code, tab, DEFAULT_TIMEOUT_MS)?;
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
        attach_page_meta(&mut out, &res, tab);
        Ok(out)
    }

    /// 只取渲染后的整页 HTML：抽正文和溢出截断统一在 `Core::browser` 里走 `readable_reply`。
    fn act_get_readable(&self, tab: Option<i64>) -> Result<Value, String> {
        let code = "({ html: document.documentElement ? document.documentElement.outerHTML : '', url: location.href, title: document.title })";
        if let Ok(res) = self.eval_main(code, tab, DEFAULT_TIMEOUT_MS) {
            let html = str_field(&res, "html");
            if !html.is_empty() {
                let mut out = json!({
                    "ok": true,
                    "html": html,
                });
                attach_page_meta(&mut out, &res, tab);
                return Ok(out);
            }
        }
        // 兜底：若页面启用了 Trusted Types 禁止 eval，退回 content script 的 html 命令
        let data = self.call(
            "html",
            with_tab(json!({ "maxLength": 50_000 }), tab),
            DEFAULT_TIMEOUT_MS,
        )?;
        let html = str_field(&data, "html");
        let mut out = json!({
            "ok": true,
            "html": html,
        });
        attach_page_meta(&mut out, &data, tab);
        Ok(out)
    }

    fn act_wait_stable(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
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
        match self.eval_main(&code, tab, budget_ms + 5_000) {
            Ok(res) => {
                let moved = res.get("moved").and_then(Value::as_bool).unwrap_or(false);
                let mut out = json!({
                    "ok": true,
                    "text": if moved { "页面已经安定（内容有更新）" } else { "页面已经安定（内容没变）" },
                });
                attach_page_meta(&mut out, &res, tab);
                Ok(out)
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(600));
                let mut out = json!({
                    "ok": true,
                    "text": "已等待页面安定",
                });
                if let Some(t) = tab {
                    out["tab"] = json!(t);
                }
                Ok(out)
            }
        }
    }

    fn act_scroll(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let dir = a.get("direction").and_then(Value::as_str).unwrap_or("down");
        let amount = a.get("amount").and_then(Value::as_i64);
        let sel = a.get("selector").and_then(Value::as_str).unwrap_or("").trim();

        if sel.is_empty() {
            let mut params = json!({ "direction": dir });
            if let Some(amt) = amount {
                params["amount"] = json!(amt);
            }
            let data = self.call("scroll", with_tab(params, tab), DEFAULT_TIMEOUT_MS)?;
            let y = data.get("scrollY").and_then(Value::as_i64).unwrap_or(0);
            let h = data.get("scrollHeight").and_then(Value::as_i64).unwrap_or(0);
            let mut out = json!({
                "ok": true,
                "text": format!("滚动 window（{dir}）：y={y} / {h}"),
            });
            if let Some(t) = tab {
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
        let res = self.eval_main(&code, tab, DEFAULT_TIMEOUT_MS)?;
        if let Some(err) = res.get("error").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        let y = res.get("scrollY").and_then(Value::as_i64).unwrap_or(0);
        let h = res.get("scrollHeight").and_then(Value::as_i64).unwrap_or(0);
        let mut out = json!({
            "ok": true,
            "text": format!("滚动 {sel}（{dir}）：y={y} / {h}"),
        });
        if let Some(t) = tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_screenshot(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let full = a
            .get("full_page")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let data = self.call(
            "screenshot",
            with_tab(json!({ "quality": 80 }), tab),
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
            "当前视口（本机扩展模式仅支持可视区域截图）"
        } else {
            "当前视口"
        };
        let mut out = json!({
            "ok": true,
            "image": guest,
            "text": format!("已截图（{note}，{} KB）", bytes.len() / 1024),
        });
        attach_page_meta(
            &mut out,
            &data,
            tab.or_else(|| data.get("tabId").and_then(Value::as_i64)),
        );
        Ok(out)
    }

    fn act_back(&self, tab: Option<i64>) -> Result<Value, String> {
        let data = self.call("back", with_tab(json!({}), tab), LONG_TIMEOUT_MS)?;
        let mut out = json!({
            "ok": true,
            "text": "已后退",
        });
        if let Some(id) = data.get("id").and_then(Value::as_i64).or(tab) {
            out["tab"] = json!(id);
        }
        Ok(out)
    }

    fn act_press(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let key = a.get("key").and_then(Value::as_str).unwrap_or("").trim();
        if key.is_empty() {
            return Err("缺少参数 key".into());
        }
        let mut params = json!({ "key": key });
        if let Some(target) = a
            .get("selector")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            params["target"] = json!(target);
        }
        let _ = self.call("press", with_tab(params, tab), DEFAULT_TIMEOUT_MS)?;
        let mut out = json!({
            "ok": true,
            "text": format!("已按 {key}"),
        });
        if let Some(t) = tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_find_elements(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let sel = a.get("selector").and_then(Value::as_str).unwrap_or("").trim();
        if sel.is_empty() {
            return Err("缺少参数 selector".into());
        }
        let sel_json = serde_json::to_string(sel).map_err(|e| format!("selector 编码失败: {e}"))?;
        let code = format!(
            "(() => {{ \
                const all = Array.from(document.querySelectorAll({sel_json})); \
                const items = all.slice(0, 20).map((el, i) => {{ \
                    const r = el.getBoundingClientRect(); \
                    const st = getComputedStyle(el); \
                    const visible = st.display !== 'none' && st.visibility !== 'hidden' && r.width > 0 && r.height > 0; \
                    return {{ \
                        i, \
                        tag: el.tagName.toLowerCase(), \
                        text: (el.innerText || el.getAttribute('aria-label') || el.getAttribute('placeholder') || '').trim().replace(/\\s+/g, ' ').slice(0, 60), \
                        x: Math.round(r.left + r.width / 2), \
                        y: Math.round(r.top + r.height / 2), \
                        w: Math.round(r.width), \
                        h: Math.round(r.height), \
                        visible \
                    }}; \
                }}); \
                return {{ count: all.length, items }}; \
            }})()"
        );
        let res = self.eval_main(&code, tab, DEFAULT_TIMEOUT_MS)?;
        let count = res.get("count").and_then(Value::as_i64).unwrap_or(0);
        let items = res
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut text = format!("匹配到 {count} 个（列前 {} 个）：", items.len());
        for it in &items {
            let _ = write!(
                text,
                "\n  [{}] <{}> {}  {}x{} @ {},{} {}",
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
            );
        }
        let mut out = json!({ "ok": true, "text": text });
        if let Some(t) = tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_js(&self, a: &Value, tab: Option<i64>) -> Result<Value, String> {
        let script = a.get("script").and_then(Value::as_str).unwrap_or("");
        if script.trim().is_empty() {
            return Err("缺少参数 script".into());
        }
        let data = self.call(
            "eval",
            with_tab(json!({ "code": script, "world": "main" }), tab),
            DEFAULT_TIMEOUT_MS,
        )?;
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
        if let Some(t) = tab {
            out["tab"] = json!(t);
        }
        Ok(out)
    }

    fn act_new_tab(&self, a: &Value) -> Result<Value, String> {
        let raw = a.get("url").and_then(Value::as_str).unwrap_or("").trim();
        let target = if raw.is_empty() {
            "about:blank".to_string()
        } else {
            normalize_url(raw).ok_or_else(|| format!("只支持 http/https：{raw}"))?
        };
        let data = self.call(
            "tab_new",
            json!({ "url": target, "wait": target != "about:blank" }),
            LONG_TIMEOUT_MS,
        )?;
        let opened = data.get("id").and_then(Value::as_i64).unwrap_or(0);
        let url = str_field(&data, "url");
        let title = str_field(&data, "title");
        let total = self
            .call("tabs", json!({}), DEFAULT_TIMEOUT_MS)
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

    fn act_list_tabs(&self) -> Result<Value, String> {
        let data = self.call("tabs", json!({}), DEFAULT_TIMEOUT_MS)?;
        let raw_list = data.as_array().cloned().unwrap_or_default();
        let list: Vec<Value> = raw_list
            .iter()
            .map(|t| {
                let is_current = t.get("isCurrent").and_then(Value::as_bool).unwrap_or(false)
                    || t.get("active").and_then(Value::as_bool).unwrap_or(false);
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

    fn act_switch_tab(&self, a: &Value) -> Result<Value, String> {
        let id = a
            .get("tab")
            .and_then(Value::as_i64)
            .ok_or_else(|| "缺少参数 tab".to_string())?;
        let data = self.call("tab_switch", json!({ "tabId": id }), DEFAULT_TIMEOUT_MS)?;
        Ok(json!({
            "ok": true,
            "tab": data.get("id").and_then(Value::as_i64).unwrap_or(id),
            "url": str_field(&data, "url"),
            "title": str_field(&data, "title"),
        }))
    }

    fn act_close_tab(&self, a: &Value) -> Result<Value, String> {
        let tab = a.get("tab").and_then(Value::as_i64);
        let data = self.call("tab_close", with_tab(json!({}), tab), DEFAULT_TIMEOUT_MS)?;
        let closed = data
            .get("closedTabId")
            .and_then(Value::as_i64)
            .or(tab)
            .unwrap_or(0);
        let remaining = self
            .call("tabs", json!({}), DEFAULT_TIMEOUT_MS)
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

    fn eval_main(&self, code: &str, tab: Option<i64>, timeout_ms: u64) -> Result<Value, String> {
        let data = self.call(
            "eval",
            with_tab(json!({ "code": code, "world": "main" }), tab),
            timeout_ms,
        )?;
        Ok(data.get("result").cloned().unwrap_or(Value::Null))
    }
}

impl BrowserApi for PilotBrowser {
    fn describe(&self) -> String {
        format!("本机 Chrome（ai-browser-pilot）{}", self.endpoint)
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

fn resolve_endpoint() -> String {
    if let Ok(url) = std::env::var("BROWSER_PILOT_URL") {
        let trimmed = url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let port = std::env::var("BROWSER_PILOT_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    format!("{SCHEME_HTTP}://127.0.0.1:{port}")
}

fn make_http_transport(base: String, client: reqwest::Client) -> Transport {
    let url = format!("{base}/api/command");
    Arc::new(move |action: &str, params: Value, timeout_ms: u64| {
        let body = json!({
            "action": action,
            "params": params,
            "timeoutMs": timeout_ms,
        });
        let http_timeout = Duration::from_millis(timeout_ms.saturating_add(5_000));
        let client = client.clone();
        let url = url.clone();
        let base_for_err = base.clone();
        let fut = async move {
            let resp = client
                .post(&url)
                .timeout(http_timeout)
                .json(&body)
                .send()
                .await
                .map_err(|e| {
                    if e.is_connect() {
                        format!(
                            "连不上 ai-browser-pilot Bridge（{base_for_err}）：请先启动 Bridge（如 `browser-pilot serve`）并确认 Chrome 扩展已连接"
                        )
                    } else if e.is_timeout() {
                        format!("ai-browser-pilot 命令超时（{timeout_ms}ms）")
                    } else {
                        format!("请求 ai-browser-pilot 失败: {e}")
                    }
                })?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| format!("读取 ai-browser-pilot 响应失败: {e}"))?;
            let parsed: Value = serde_json::from_str(&text).map_err(|_| {
                format!(
                    "ai-browser-pilot 返回了非 JSON（HTTP {status}）：{}",
                    crate::text::cap(&text, 200)
                )
            })?;
            if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(parsed.get("data").cloned().unwrap_or(Value::Null))
            } else {
                let err = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("ai-browser-pilot 执行失败");
                let hint = parsed
                    .get("hint")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if hint.is_empty() {
                    Err(err.to_string())
                } else {
                    Err(format!("{err}（提示：{hint}）"))
                }
            }
        };

        match tokio::runtime::Handle::try_current() {
            Ok(h) => h.block_on(fut),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("建临时异步运行时失败: {e}"))?
                .block_on(fut),
        }
    })
}

fn with_tab(mut params: Value, tab: Option<i64>) -> Value {
    if let (Some(id), Some(obj)) = (tab, params.as_object_mut()) {
        obj.insert("tabId".to_string(), json!(id));
    }
    params
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn local_base() -> String {
        format!("{SCHEME_HTTP}://127.0.0.1:{DEFAULT_PORT}")
    }

    fn test_shots(tag: &str) -> ShotDir {
        let dir = std::env::temp_dir().join(format!(
            "agent-pilot-test-{tag}-{}",
            uuid::Uuid::now_v7()
        ));
        ShotDir {
            host: dir.clone(),
            guest: dir.display().to_string(),
        }
    }

    #[test]
    fn navigate_and_tab_id_forwarding() {
        let base = local_base();
        let page_url = format!("{base}/page");
        let page_url_ret = page_url.clone();
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = calls.clone();
        let browser = PilotBrowser::with_transport(
            &base,
            test_shots("nav"),
            Arc::new(move |action, params, _| {
                calls_ref.lock().unwrap().push((action.to_string(), params));
                Ok(json!({ "id": 42, "url": page_url_ret, "title": "Local Page" }))
            }),
        );

        let raw = browser
            .execute(r#"{"action":"navigate","url":"127.0.0.1:18792/page","tab":42}"#)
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
            format!("{SCHEME_HTTPS}://127.0.0.1:18792/page")
        );
        assert_eq!(recorded[0].1["tabId"], 42);
    }

    #[test]
    fn list_and_close_tabs_match_browser_reply_shape() {
        let base = local_base();
        let tab_url = format!("{base}/a");
        let tab_url_ret = tab_url.clone();
        let browser = PilotBrowser::with_transport(
            &base,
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

        let close_raw = browser.execute(r#"{"action":"close_tab","tab":102}"#).unwrap();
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
        let page_url = base.clone();
        let browser = PilotBrowser::with_transport(
            &base,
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
        let base = local_base();
        let browser = PilotBrowser::with_transport(
            &base,
            test_shots("readable"),
            Arc::new(|action, _, _| match action {
                "eval" => Err("EVAL_TRUSTED_TYPES".into()),
                "html" => Ok(json!({ "html": "<html><body><article><p>Hello World</p></article></body></html>" })),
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
        let base = local_base();
        let browser = PilotBrowser::with_transport(
            &base,
            test_shots("ua"),
            Arc::new(|_, _, _| Ok(Value::Null)),
        );
        let raw = browser
            .execute(r#"{"action":"set_user_agent","user_agent":"mobile"}"#)
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["text"].as_str().unwrap().contains("ai-browser-pilot"));
    }
}
