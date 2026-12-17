//! 页面里注入的 JS：**只有这一份**。
//!
//! 手机（Kotlin 的无头 WebView）注入到页面里的动作级 JS 全收在核心这一侧，
//! Kotlin 通过 uniffi 的 `AgentCore.browserJs(kind, params)` 取（`ffi.rs`）——
//! 它那边只剩「往哪只 WebView 里注」这层宿主逻辑。
//!
//! 与桌面内置 Chrome 扩展（`browser-extension/content.js`）保持能力等价：
//! - 持久化页内运行时 `window.__aab`（同页跨动作保留 `@e1/@e2` 引用表与指针位置，导航自动重置）；
//! - 穿透开放 Shadow DOM 与同源 iframe；
//! - 弹窗/抽屉优先扫描与正文提取；
//! - 拟人执行层（随机落点、贝塞尔鼠标轨迹、短文本逐字输入、平滑滚动；`localhost`/`127.0.0.1` 自动豁免，也支持 `fast: true`）；
//! - 跨 frame / React / Vue / Angular 安全的 `setNativeValue`。
//!
//! 同步 kind（`dom_sig` / `page_info` / `page_html` / `target_fix` / `backbone` /
//! `get_text` / `select` / `find_elements` / `check_text` / `check_selector`）直接返回
//! `JSON.stringify(...)`；异步拟人 kind（`click` / `click_sel` / `click_xy` / `hover` /
//! `type` / `press` / `scroll`）通过 `window.__aabRun` 写入 `window.__aabRes`，由宿主轮询。

use serde_json::{json, Value};

/// 每页开始加载时把「开新窗口」都掰成在当前标签里打开：`target=_blank` 的链接，
/// 以及脚本里的 `window.open(url)`。
const TARGET_FIX_JS: &str = r"
(function() {
  if (window.__agentTargetFix) return;
  window.__agentTargetFix = 1;
  document.addEventListener('click', function(e) {
    var a = e.target && e.target.closest && e.target.closest('a[target]');
    if (a && a.target && a.target !== '_self') a.target = '_self';
  }, true);
  window.open = function(url) {
    if (!url) return null;
    try { location.href = new URL(String(url), location.href).href; } catch (e) { return null; }
    return window;
  };
})()
";

/// 支持哪些 kind（`AgentCore.browserJs` 和测试都看它）
pub const KINDS: &[&str] = &[
    "dom_sig",
    "page_info",
    "backbone",
    "page_html",
    "click",
    "click_sel",
    "click_xy",
    "hover",
    "type",
    "select",
    "get_text",
    "scroll",
    "press",
    "find_elements",
    "check_text",
    "check_selector",
    "target_fix",
];

/// 造一段页面 JS。`params` 是 JSON 对象（没有参数就给 `{}` 或空串）。
///
/// 参数从 JSON 里取而不是按位置传：两边的调用点（Rust / Kotlin）都不用记顺序，
/// 加参数也不会把旧调用点弄坏。
pub fn build(kind: &str, params: &str) -> Result<String, String> {
    let p: Value = if params.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(params).map_err(|e| format!("参数不是 JSON: {e}"))?
    };
    let s = |k: &str| -> Result<String, String> {
        p.get(k)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("{kind} 缺参数 {k}"))
    };
    let opt = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let num = |k: &str, d: i64| p.get(k).and_then(Value::as_i64).unwrap_or(d);
    let fnum = |k: &str| p.get(k).and_then(Value::as_f64);
    let flag = |k: &str| p.get(k).and_then(Value::as_bool).unwrap_or(false);

    Ok(match kind {
        "dom_sig" => DOM_SIG_JS.to_string(),
        "page_info" => PAGE_INFO_JS.to_string(),
        "page_html" => PAGE_HTML_JS.to_string(),
        "target_fix" => TARGET_FIX_JS.to_string(),
        "backbone" => {
            let limit = num("limit", 200).clamp(20, 400);
            sync_call("snapshot", &json!({ "limit": limit }))
        }
        "click" => {
            let sel = opt("selector");
            let x = fnum("x");
            let y = fnum("y");
            if sel.trim().is_empty() && (x.is_none() || y.is_none()) {
                return Err("click 缺参数 selector 或 x/y".to_string());
            }
            async_call(
                "click",
                &json!({
                    "target": sel,
                    "x": x,
                    "y": y,
                    "fast": flag("fast"),
                }),
            )
        }
        "click_sel" => {
            let sel = s("selector")?;
            async_call(
                "click",
                &json!({
                    "target": sel,
                    "fast": flag("fast"),
                }),
            )
        }
        "click_xy" => {
            let x = fnum("x").ok_or("click_xy 缺参数 x")?;
            let y = fnum("y").ok_or("click_xy 缺参数 y")?;
            async_call(
                "click",
                &json!({
                    "x": x,
                    "y": y,
                    "fast": flag("fast"),
                }),
            )
        }
        "hover" => {
            let sel = s("selector")?;
            async_call(
                "hover",
                &json!({
                    "target": sel,
                    "fast": flag("fast"),
                }),
            )
        }
        "type" => {
            let sel = s("selector")?;
            async_call(
                "fill",
                &json!({
                    "target": sel,
                    "text": opt("text"),
                    "submit": flag("submit"),
                    "fast": flag("fast"),
                }),
            )
        }
        "select" => {
            let sel = s("selector")?;
            sync_call(
                "select",
                &json!({
                    "target": sel,
                    "value": opt("value"),
                }),
            )
        }
        "get_text" => {
            let max_len = num("max_length", 12000).clamp(500, 40000);
            sync_call(
                "text",
                &json!({
                    "selector": opt("selector"),
                    "maxLength": max_len,
                }),
            )
        }
        "scroll" => {
            let dir = opt("direction");
            let amount = p.get("amount").and_then(Value::as_i64);
            async_call(
                "scroll",
                &json!({
                    "direction": if dir.is_empty() { "down".to_string() } else { dir },
                    "amount": amount,
                    "selector": opt("selector"),
                    "fast": flag("fast"),
                }),
            )
        }
        "press" => {
            let key = s("key")?;
            async_call(
                "press",
                &json!({
                    "key": key,
                    "target": opt("selector"),
                    "fast": flag("fast"),
                }),
            )
        }
        "find_elements" => {
            let sel = s("selector")?;
            sync_call("findElements", &json!({ "selector": sel }))
        }
        "check_text" => {
            let text = s("text")?;
            sync_call("checkText", &json!({ "text": text }))
        }
        "check_selector" => {
            let sel = s("selector")?;
            let state = opt("state");
            sync_call(
                "checkSelector",
                &json!({
                    "selector": sel,
                    "state": if state.is_empty() { "visible".to_string() } else { state },
                }),
            )
        }
        other => return Err(format!("不认识的 JS: {other}（支持：{}）", KINDS.join(" "))),
    })
}

/// 把 serde_json::Value 序列化为可安全嵌入 JS 源码的字面量。
fn js_json(v: &Value) -> String {
    serde_json::to_string(v)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// 同步调用 `window.__aab.<method>(params)` 并返回 `JSON.stringify(...)`。
fn sync_call(method: &str, params: &Value) -> String {
    let args = js_json(params);
    format!(
        "(function(){{{RUNTIME_JS}\ntry{{return JSON.stringify(window.__aab.{method}({args}));}}catch(e){{return JSON.stringify({{error:String((e&&e.message)||e)}});}}}})()"
    )
}

/// 异步调用 `window.__aab.<method>(params)`：先在 `window.__aabRes` 写入 `{__pending:1}`，
/// 完成后写回结果对象或 `{error:...}`，宿主轮询 `window.__aabRes` 即可。
fn async_call(method: &str, params: &Value) -> String {
    let args = js_json(params);
    format!(
        "(function(){{{RUNTIME_JS}\nwindow.__aabRes={{__pending:1}};(async function(){{try{{window.__aabRes=await window.__aab.{method}({args});}}catch(e){{window.__aabRes={{error:String((e&&e.message)||e)}};}}}})();return 'started';}})()"
    )
}

/// DOM 指纹：元素个数 + 可见文字长度 + 滚动高度。变了就说明还没稳。
const DOM_SIG_JS: &str = "(function(){var b=document.body;if(!b)return 'null';\
     return document.querySelectorAll('*').length+':'+(b.innerText||'').length+':'+\
     (document.documentElement.scrollHeight||0);})()";

const PAGE_INFO_JS: &str = r"
(function() {
  return JSON.stringify({
    url: location.href,
    title: document.title,
    ready: document.readyState,
    scrollY: Math.round(window.scrollY),
    scrollHeight: document.documentElement.scrollHeight,
    innerWidth: window.innerWidth,
    innerHeight: window.innerHeight,
    elements: document.querySelectorAll('*').length
  });
})()
";

/// 取渲染后的整页 HTML（`get_readable` 用：抽正文在核心里做，和 `agent readable`
/// 同一套，见 `readable.rs`）。
const PAGE_HTML_JS: &str = r"
(function() {
  var marked = [];
  var root = document.body || document.documentElement;
  var walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {
    acceptNode: function(el) {
      if (el.hasAttribute('hidden')) return NodeFilter.FILTER_REJECT;
      var st = getComputedStyle(el);
      if (st.display === 'none' || st.visibility === 'hidden') {
        marked.push(el);
        return NodeFilter.FILTER_REJECT;
      }
      return NodeFilter.FILTER_ACCEPT;
    }
  });
  while (walker.nextNode()) {}
  var html;
  try {
    for (var i = 0; i < marked.length; i++) marked[i].setAttribute('hidden', '');
    html = document.documentElement.outerHTML;
  } finally {
    for (var i = 0; i < marked.length; i++) marked[i].removeAttribute('hidden');
  }
  return JSON.stringify({html: html, hidden: marked.length, title: document.title, url: location.href});
})()
";

/// 页内持久化运行时（幂等安装到 `window.__aab`，同页复用 `refMap` 与 `lastPointer`）。
/// 与 `browser-extension/content.js`（v1.4.0）核心算法保持一致。
const RUNTIME_JS: &str = r#"
if (!window.__aab) {
  const refMap = new Map();
  const lastPointer = { x: null, y: null };
  const HUMAN_TYPE_MAX_CHARS = 80;

  const NOISE_TAGS = new Set([
    "SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "SVG", "HEAD", "META", "LINK"
  ]);

  const INTERACTIVE_SELECTOR = [
    "a[href]", "button", "input", "textarea", "select", "summary", "label",
    "[role='button']", "[role='link']", "[role='textbox']", "[role='searchbox']",
    "[role='combobox']", "[role='checkbox']", "[role='radio']", "[role='switch']",
    "[role='tab']", "[role='menuitem']", "[role='option']", "[role='treeitem']",
    "[tabindex]:not([tabindex='-1'])", "[contenteditable='true']", "[contenteditable='']"
  ].join(", ");

  const MODAL_SELECTOR = [
    "[role='dialog']", "[role='alertdialog']", "[aria-modal='true']", "dialog[open]",
    ".t-dialog", ".t-drawer", ".ant-modal", ".ant-drawer",
    ".el-dialog", ".el-drawer", ".el-message-box"
  ].join(", ");

  const KEY_CODES = {
    Enter: 13, Tab: 9, Escape: 27, Backspace: 8, Delete: 46, " ": 32,
    ArrowUp: 38, ArrowDown: 40, ArrowLeft: 37, ArrowRight: 39,
    PageUp: 33, PageDown: 34, Home: 36, End: 35
  };

  function getDocRoots(root = document, seen = new Set(), out = []) {
    if (!root || seen.has(root)) return out;
    seen.add(root);
    out.push(root);
    let elements;
    try { elements = root.querySelectorAll("*"); } catch { return out; }
    for (const el of elements) {
      if (el.shadowRoot) getDocRoots(el.shadowRoot, seen, out);
      if (el.tagName === "IFRAME" || el.tagName === "FRAME") {
        try {
          if (el.contentDocument) getDocRoots(el.contentDocument, seen, out);
        } catch {}
      }
    }
    return out;
  }

  function queryAllDeep(selector) {
    const results = [];
    const seen = new Set();
    for (const root of getDocRoots(document)) {
      try {
        for (const el of root.querySelectorAll(selector)) {
          if (!seen.has(el)) { seen.add(el); results.push(el); }
        }
      } catch {}
    }
    return results;
  }

  function queryFirstDeep(selector) {
    for (const root of getDocRoots(document)) {
      try {
        const el = root.querySelector(selector);
        if (el) return el;
      } catch (e) {
        if (root === document) {
          throw new Error('无效的 CSS 选择器 "' + selector + '"：' + e.message);
        }
      }
    }
    return null;
  }

  function isVisible(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE) return false;
    if (el.hidden || el.getAttribute("aria-hidden") === "true") return false;
    const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
    const style = win.getComputedStyle(el);
    if (style.display === "none" || style.visibility === "hidden" || style.opacity === "0") {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
  }

  function getVisibleModals() {
    const raw = queryAllDeep(MODAL_SELECTOR).filter(isVisible);
    return raw.filter((el) => !raw.some((other) => other !== el && other.contains(el)));
  }

  function cleanText(str, maxLen = 80) {
    return String(str || "").replace(/\s+/g, " ").trim().slice(0, maxLen);
  }

  function getLabel(el) {
    const aria = el.getAttribute("aria-label");
    if (aria) return cleanText(aria);
    const doc = el.ownerDocument || document;
    const labelledBy = el.getAttribute("aria-labelledby");
    if (labelledBy) {
      const text = labelledBy.split(/\s+/).map((id) => {
        const node = doc.getElementById(id);
        return (node && node.innerText) || "";
      }).join(" ");
      if (text.trim()) return cleanText(text);
    }
    if (el.id) {
      try {
        const esc = (typeof CSS !== "undefined" && CSS.escape) ? CSS.escape(el.id) : el.id.replace(/"/g, '\\"');
        const lbl = doc.querySelector('label[for="' + esc + '"]');
        if (lbl) return cleanText(lbl.innerText);
      } catch {}
    }
    return cleanText(
      el.innerText ||
      el.getAttribute("placeholder") ||
      el.getAttribute("title") ||
      el.getAttribute("alt") ||
      el.getAttribute("name") ||
      el.value ||
      ""
    );
  }

  function resolveElement(target) {
    const raw = String(target || "").trim();
    if (!raw) throw new Error("缺少目标选择器或 @eN 引用");
    if (/^@?e\d+$/i.test(raw)) {
      const key = raw.startsWith("@") ? raw.toLowerCase() : "@" + raw.toLowerCase();
      const el = refMap.get(key);
      if (!el || !el.isConnected) {
        throw new Error("引用 " + key + " 已失效或不存在，请先重新执行 get_backbone");
      }
      return el;
    }
    const el = queryFirstDeep(raw);
    if (!el) throw new Error("找不到元素：" + raw);
    return el;
  }

  function parseCoordString(s) {
    const m = String(s || "").trim().match(/^(-?\d+(?:\.\d+)?)\s*[,，]\s*(-?\d+(?:\.\d+)?)$/);
    if (!m) return null;
    const x = Number(m[1]), y = Number(m[2]);
    return (Number.isFinite(x) && Number.isFinite(y)) ? { x, y } : null;
  }

  function resolveElementAtPoint(x, y) {
    let doc = document, cx = x, cy = y;
    let el = doc.elementFromPoint(cx, cy);
    for (let depth = 0; depth < 3 && el && (el.tagName === "IFRAME" || el.tagName === "FRAME"); depth++) {
      try {
        const innerDoc = el.contentDocument;
        if (!innerDoc) break;
        const rect = el.getBoundingClientRect();
        cx -= rect.left; cy -= rect.top;
        const inner = innerDoc.elementFromPoint(cx, cy);
        if (!inner) break;
        doc = innerDoc; el = inner;
      } catch { break; }
    }
    return { el, x: cx, y: cy };
  }

  function setNativeValue(el, value) {
    try {
      let proto = Object.getPrototypeOf(el);
      while (proto && proto !== Object.prototype) {
        const desc = Object.getOwnPropertyDescriptor(proto, "value");
        if (desc && typeof desc.set === "function") {
          desc.set.call(el, value);
          return;
        }
        proto = Object.getPrototypeOf(proto);
      }
    } catch {}
    el.value = value;
  }

  function isMeaningfulInteractive(el, inModal) {
    if (!isVisible(el)) return false;
    const tag = el.tagName;
    if (tag === "LABEL") {
      if (el.getAttribute("for") || el.querySelector("input, select, textarea")) return true;
      const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
      return win.getComputedStyle(el).cursor === "pointer" && cleanText(el.innerText, 80).length > 0;
    }
    if (el.hasAttribute("tabindex") && !el.matches("a[href], button, input, textarea, select, summary, [role]")) {
      const rect = el.getBoundingClientRect();
      if (rect.width > window.innerWidth * 0.7 && rect.height > window.innerHeight * 0.5) return false;
      const lbl = getLabel(el);
      if (!lbl && !inModal) return false;
    }
    return true;
  }

  function collectModalClickableExtras(modal, existingSet) {
    const extras = [];
    const win = (modal.ownerDocument && modal.ownerDocument.defaultView) || window;
    for (const el of modal.querySelectorAll("div, span, li, p")) {
      if (existingSet.has(el) || !isVisible(el)) continue;
      if (el.querySelector("button, a[href], input, select, textarea, [role='button'], [role='radio'], [role='checkbox']")) {
        continue;
      }
      const style = win.getComputedStyle(el);
      if (style.cursor !== "pointer") continue;
      const txt = cleanText(el.innerText, 60);
      if (!txt || txt.length > 40) continue;
      const rect = el.getBoundingClientRect();
      if (rect.width < 12 || rect.height < 12 || rect.height > 120) continue;
      existingSet.add(el);
      extras.push(el);
    }
    return extras;
  }

  function formatInteractiveLine(el, ref, inModal) {
    const tag = el.tagName.toLowerCase();
    let role = el.getAttribute("role") || (tag === "input" ? "input:" + (el.type || "text") : tag);
    const label = getLabel(el);
    const extras = [];
    if (inModal) extras.push("[modal]");
    if (tag === "input" || tag === "textarea" || tag === "select") {
      const val = el.type === "password" ? "[redacted]" : cleanText(el.value || "", 40);
      if (val) extras.push('value="' + val + '"');
      if (el.type === "checkbox" || el.type === "radio") {
        extras.push(el.checked ? "[checked]" : "[unchecked]");
      }
    } else if (tag === "label") {
      const innerInput = el.querySelector("input[type='radio'], input[type='checkbox']");
      if (innerInput) {
        role = innerInput.type;
        extras.push(innerInput.checked ? "[checked]" : "[unchecked]");
      }
    }
    const ariaChecked = el.getAttribute("aria-checked");
    if (ariaChecked === "true" && !extras.includes("[checked]")) extras.push("[checked]");
    if (ariaChecked === "false" && !extras.includes("[unchecked]")) extras.push("[unchecked]");
    if (tag === "a" && el.getAttribute("href")) {
      const href = cleanText(el.getAttribute("href"), 60);
      if (href && !href.startsWith("javascript:")) extras.push('href="' + href + '"');
    }
    if (el.ownerDocument !== document) extras.push("[iframe]");
    const suffix = extras.length ? " " + extras.join(" ") : "";
    return "[" + ref + "] <" + role + '> "' + label + '"' + suffix;
  }

  function sleep(ms) { return new Promise((r) => setTimeout(r, ms)); }
  function randBetween(min, max) { return min + Math.random() * (max - min); }
  function randInt(min, max) { return Math.round(randBetween(min, max)); }

  function isFastMode(params = {}) {
    if (params && params.fast === true) return true;
    try {
      if (location.protocol === "file:") return true;
      const h = location.hostname || "";
      if (h === "localhost" || h === "127.0.0.1" || h === "::1" || h === "[::1]" || h.endsWith(".localhost")) {
        return true;
      }
    } catch {}
    return false;
  }

  function pickHumanPoint(rect, fast) {
    const cx = rect.left + rect.width / 2;
    const cy = rect.top + rect.height / 2;
    if (fast || rect.width < 6 || rect.height < 6) return { x: cx, y: cy };
    const jitterX = (Math.random() + Math.random() - 1) * rect.width * 0.35;
    const jitterY = (Math.random() + Math.random() - 1) * rect.height * 0.35;
    return {
      x: Math.round((cx + jitterX) * 10) / 10,
      y: Math.round((cy + jitterY) * 10) / 10
    };
  }

  async function scrollElementIntoViewHuman(el, fast) {
    const rect = el.getBoundingClientRect();
    const inView = rect.top >= 0 && rect.left >= 0 &&
      rect.bottom <= window.innerHeight && rect.right <= window.innerWidth;
    if (inView) return;
    if (fast) {
      el.scrollIntoView({ behavior: "instant", block: "center", inline: "center" });
      return;
    }
    el.scrollIntoView({ behavior: "smooth", block: "center", inline: "center" });
    await sleep(randInt(120, 240));
  }

  async function movePointerHuman(el, win, targetX, targetY, fast) {
    const doc = el.ownerDocument || document;
    const baseInit = {
      bubbles: true, cancelable: true, view: win,
      pointerType: "mouse", isPrimary: true
    };
    if (!fast) {
      const startX = lastPointer.x !== null ? lastPointer.x
        : Math.max(4, Math.min(win.innerWidth - 4, targetX + randBetween(-140, 140)));
      const startY = lastPointer.y !== null ? lastPointer.y
        : Math.max(4, Math.min(win.innerHeight - 4, targetY + randBetween(-110, 110)));
      const midX = (startX + targetX) / 2 + randBetween(-35, 35);
      const midY = (startY + targetY) / 2 + randBetween(-28, 28);
      const steps = randInt(4, 7);
      for (let i = 1; i <= steps; i++) {
        const t = i / steps, inv = 1 - t;
        const x = inv * inv * startX + 2 * inv * t * midX + t * t * targetX;
        const y = inv * inv * startY + 2 * inv * t * midY + t * t * targetY;
        const moveInit = { ...baseInit, clientX: x, clientY: y };
        const overEl = doc.elementFromPoint(x, y) || el;
        try { overEl.dispatchEvent(new PointerEvent("pointermove", moveInit)); } catch {}
        overEl.dispatchEvent(new MouseEvent("mousemove", moveInit));
        await sleep(randInt(10, 22));
      }
    }
    lastPointer.x = targetX;
    lastPointer.y = targetY;
    const finalInit = { ...baseInit, clientX: targetX, clientY: targetY };
    try {
      el.dispatchEvent(new PointerEvent("pointerover", finalInit));
      el.dispatchEvent(new PointerEvent("pointerenter", { ...finalInit, bubbles: false }));
    } catch {}
    el.dispatchEvent(new MouseEvent("mouseover", finalInit));
    el.dispatchEvent(new MouseEvent("mouseenter", { ...finalInit, bubbles: false }));
    try { el.dispatchEvent(new PointerEvent("pointermove", finalInit)); } catch {}
    el.dispatchEvent(new MouseEvent("mousemove", finalInit));
    return finalInit;
  }

  function collectText(root, parts, state, maxLen, skipContainers = []) {
    if (!root || state.total >= maxLen) return;
    const doc = root.ownerDocument || document;
    const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    let node = walker.nextNode();
    while (node && state.total < maxLen) {
      const parent = node.parentElement;
      if (
        parent &&
        !NOISE_TAGS.has(parent.tagName) &&
        !skipContainers.some((c) => c.contains(parent)) &&
        isVisible(parent)
      ) {
        const s = (node.nodeValue || "").replace(/\s+/g, " ").trim();
        if (s) {
          parts.push(s);
          state.total += s.length + 1;
        }
      }
      node = walker.nextNode();
    }
  }

  window.__aab = {
    snapshot(params = {}) {
      refMap.clear();
      const limit = Math.min(400, Math.max(20, Number(params.limit) || 200));
      const lines = [
        "Page: " + (document.title || "(untitled)"),
        "URL: " + location.href,
        "---"
      ];
      const headings = queryAllDeep("h1, h2, h3").filter(isVisible).slice(0, 15);
      for (const h of headings) {
        const txt = cleanText(h.innerText, 100);
        if (txt) lines.push(h.tagName.toLowerCase() + ": " + txt);
      }
      const modals = getVisibleModals();
      const ordered = [];
      const seen = new Set();
      for (const modal of modals) {
        for (const el of modal.querySelectorAll(INTERACTIVE_SELECTOR)) {
          if (!seen.has(el) && isMeaningfulInteractive(el, true)) {
            seen.add(el); ordered.push({ el, inModal: true });
          }
        }
        for (const el of collectModalClickableExtras(modal, seen)) {
          ordered.push({ el, inModal: true });
        }
      }
      for (const el of queryAllDeep(INTERACTIVE_SELECTOR)) {
        if (!seen.has(el) && isMeaningfulInteractive(el, false)) {
          seen.add(el); ordered.push({ el, inModal: false });
        }
      }
      let idx = 0;
      let modalHeaderAdded = false;
      for (const { el, inModal } of ordered) {
        if (idx >= limit) break;
        if (inModal && !modalHeaderAdded) {
          lines.push("--- 弹窗/抽屉内元素（优先） ---");
          modalHeaderAdded = true;
        } else if (!inModal && modalHeaderAdded) {
          lines.push("--- 页面元素 ---");
          modalHeaderAdded = false;
        }
        idx += 1;
        const ref = "@e" + idx;
        refMap.set(ref, el);
        lines.push(formatInteractiveLine(el, ref, inModal));
      }
      if (ordered.length > limit) {
        lines.push("… 还有 " + (ordered.length - limit) + " 个可交互元素未列出");
      }
      return {
        title: document.title || "",
        url: location.href,
        count: idx,
        nodes: idx,
        text: lines.join("\n")
      };
    },

    async click(params = {}) {
      const fast = isFastMode(params);
      const targetStr = String(params.target || "").trim();
      const parsedCoord = targetStr ? parseCoordString(targetStr) : null;
      const hasCoords =
        parsedCoord !== null ||
        (params.x !== null && params.x !== undefined &&
         params.y !== null && params.y !== undefined &&
         Number.isFinite(Number(params.x)) && Number.isFinite(Number(params.y)));

      let el, x, y, clickedDesc;
      if (parsedCoord || (hasCoords && !targetStr)) {
        const cx = parsedCoord ? parsedCoord.x : Number(params.x);
        const cy = parsedCoord ? parsedCoord.y : Number(params.y);
        const hit = resolveElementAtPoint(cx, cy);
        if (!hit.el) throw new Error("坐标 (" + cx + ", " + cy + ") 处没有元素");
        el = hit.el; x = hit.x; y = hit.y;
        clickedDesc = cx + "," + cy;
      } else {
        el = resolveElement(targetStr);
        if (el.disabled) throw new Error("元素是 disabled 的");
        await scrollElementIntoViewHuman(el, fast);
        const rect = el.getBoundingClientRect();
        const pt = pickHumanPoint(rect, fast);
        x = pt.x; y = pt.y;
        clickedDesc = targetStr;
      }

      const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
      const init = await movePointerHuman(el, win, x, y, fast);
      if (!fast) await sleep(randInt(25, 70));

      try { el.dispatchEvent(new PointerEvent("pointerdown", { ...init, button: 0, buttons: 1 })); } catch {}
      el.dispatchEvent(new MouseEvent("mousedown", { ...init, button: 0, buttons: 1 }));
      if (typeof el.focus === "function") el.focus();
      if (!fast) await sleep(randInt(40, 100));

      try { el.dispatchEvent(new PointerEvent("pointerup", { ...init, button: 0, buttons: 0 })); } catch {}
      el.dispatchEvent(new MouseEvent("mouseup", { ...init, button: 0, buttons: 0 }));
      el.click();

      const data = {
        clicked: clickedDesc,
        tag: el.tagName.toLowerCase(),
        label: getLabel(el),
        text: getLabel(el),
        url: location.href,
        title: document.title || ""
      };
      const checkTarget =
        el.tagName === "INPUT" && (el.type === "checkbox" || el.type === "radio")
          ? el
          : el.tagName === "LABEL"
            ? el.querySelector("input[type='checkbox'], input[type='radio']")
            : null;
      if (checkTarget) {
        await Promise.resolve();
        data.checked = Boolean(checkTarget.checked);
      }
      return data;
    },

    async hover(params = {}) {
      const el = resolveElement(params.target);
      const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
      const fast = isFastMode(params);
      await scrollElementIntoViewHuman(el, fast);
      const rect = el.getBoundingClientRect();
      const { x, y } = pickHumanPoint(rect, fast);
      await movePointerHuman(el, win, x, y, fast);
      return {
        target: params.target,
        tag: el.tagName.toLowerCase(),
        label: getLabel(el)
      };
    },

    async fill(params = {}) {
      const el = resolveElement(params.target);
      const doc = el.ownerDocument || document;
      const win = doc.defaultView || window;
      const text = String(params.text ?? "");
      const shouldSubmit = Boolean(params.submit);
      const fast = isFastMode(params);

      await scrollElementIntoViewHuman(el, fast);
      const isInput = el.tagName === "INPUT" || el.tagName === "TEXTAREA";
      const isEditable = Boolean(el.isContentEditable);
      if (!isInput && !isEditable) {
        throw new Error("目标元素 <" + el.tagName.toLowerCase() + "> 不支持输入");
      }

      if (!fast) {
        const rect = el.getBoundingClientRect();
        const { x, y } = pickHumanPoint(rect, false);
        const init = await movePointerHuman(el, win, x, y, false);
        try { el.dispatchEvent(new PointerEvent("pointerdown", { ...init, button: 0, buttons: 1 })); } catch {}
        el.dispatchEvent(new MouseEvent("mousedown", { ...init, button: 0, buttons: 1 }));
        if (typeof el.focus === "function") el.focus();
        await sleep(randInt(30, 80));
        try { el.dispatchEvent(new PointerEvent("pointerup", { ...init, button: 0, buttons: 0 })); } catch {}
        el.dispatchEvent(new MouseEvent("mouseup", { ...init, button: 0, buttons: 0 }));
        el.click();
        await sleep(randInt(35, 90));
      } else if (typeof el.focus === "function") {
        el.focus();
      }

      const chars = Array.from(text);
      const useHumanType = !fast && chars.length > 0 && chars.length <= HUMAN_TYPE_MAX_CHARS;

      if (isInput) {
        if (useHumanType) {
          setNativeValue(el, "");
          let cur = "";
          for (const ch of chars) {
            const keyInit = { key: ch, bubbles: true, cancelable: true };
            el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
            cur += ch;
            setNativeValue(el, cur);
            el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: ch }));
            el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
            const isPause = ch === " " || /[.,，。!?！？\n]/.test(ch);
            await sleep(isPause || Math.random() < 0.08 ? randInt(110, 200) : randInt(30, 90));
          }
          el.dispatchEvent(new Event("change", { bubbles: true }));
        } else {
          setNativeValue(el, text);
          el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertReplacementText", data: text }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        }
      } else {
        const sel = doc.getSelection();
        const range = doc.createRange();
        range.selectNodeContents(el);
        sel.removeAllRanges();
        sel.addRange(range);
        if (useHumanType) {
          doc.execCommand("delete", false);
          for (const ch of chars) {
            const keyInit = { key: ch, bubbles: true, cancelable: true };
            el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
            if (!doc.execCommand("insertText", false, ch)) {
              el.innerText = (el.innerText || "") + ch;
            }
            el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: ch }));
            el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
            await sleep(ch === " " || Math.random() < 0.08 ? randInt(110, 200) : randInt(30, 90));
          }
          el.dispatchEvent(new Event("change", { bubbles: true }));
        } else {
          if (!doc.execCommand("insertText", false, text)) el.innerText = text;
          el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertReplacementText", data: text }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        }
      }

      try {
        if (win.angular) {
          const ng = win.angular.element(el);
          const sc = (ng.scope && ng.scope()) || (ng.injector && ng.injector().get("$rootScope"));
          if (sc && !sc.$$phase) sc.$apply();
        }
      } catch {}
      try { if (el.__vue__) el.__vue__.$forceUpdate(); } catch {}

      if (shouldSubmit) {
        if (!fast) await sleep(randInt(100, 220));
        const keyInit = { key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true };
        el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
        el.dispatchEvent(new KeyboardEvent("keypress", keyInit));
        if (!fast) await sleep(randInt(30, 75));
        el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
        const form = el.form || (el.closest && el.closest("form"));
        if (form) {
          try {
            if (typeof form.requestSubmit === "function") form.requestSubmit();
            else {
              const btn = form.querySelector("button[type=submit], input[type=submit]");
              if (btn) btn.click();
            }
          } catch {}
        }
      }

      await Promise.resolve();
      const actual = isInput ? String(el.value ?? "") : String(el.innerText ?? "");
      return {
        typed: true,
        target: params.target,
        length: actual.length,
        matched: actual === text
      };
    },

    select(params = {}) {
      const el = resolveElement(params.target);
      if (el.tagName !== "SELECT") {
        throw new Error("目标元素 <" + el.tagName.toLowerCase() + "> 不是 <select> 下拉框");
      }
      const want = String(params.value ?? "");
      const options = Array.from(el.options);
      const match =
        options.find((o) => o.value === want) ||
        options.find((o) => o.text.trim() === want) ||
        options.find((o) => o.text.trim().toLowerCase().includes(want.toLowerCase()));
      if (!match) {
        const available = options.slice(0, 15).map((o) => o.value + " (" + o.text.trim() + ")").join(", ");
        throw new Error('下拉框中找不到选项 "' + want + '"。可选：' + available);
      }
      el.value = match.value;
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
      return {
        target: params.target,
        value: match.value,
        label: match.text.trim()
      };
    },

    async press(params = {}) {
      const name = String(params.key || "Enter");
      const fast = isFastMode(params);
      const el = params.target ? resolveElement(params.target) : (document.activeElement || document.body);
      if (params.target && typeof el.focus === "function") el.focus();
      const code = KEY_CODES[name] !== undefined ? KEY_CODES[name] : 0;
      const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
      function mk(type) {
        const e = new KeyboardEvent(type, {
          key: name, code: name, keyCode: code, which: code,
          bubbles: true, cancelable: true, view: win
        });
        try {
          Object.defineProperty(e, "keyCode", { get: () => code });
          Object.defineProperty(e, "which", { get: () => code });
        } catch {}
        return e;
      }
      const target = (el === document.body) ? document : el;
      target.dispatchEvent(mk("keydown"));
      target.dispatchEvent(mk("keypress"));
      if (!fast) await sleep(randInt(30, 80));
      target.dispatchEvent(mk("keyup"));

      let acted = "";
      if (name === "Enter") {
        const form = el.form || (el.closest && el.closest("form"));
        if (form) {
          try {
            if (typeof form.requestSubmit === "function") { form.requestSubmit(); acted = "已提交表单"; }
            else {
              const b = form.querySelector("button[type=submit], input[type=submit]");
              if (b) { b.click(); acted = "已点提交键"; }
            }
          } catch (err) { acted = "提交表单失败: " + err.message; }
        }
      } else if (name === "Tab") {
        const all = queryAllDeep("a[href], button, input, select, textarea, [tabindex]");
        const list = all.filter((e2) => !e2.disabled && e2.tabIndex >= 0 && isVisible(e2));
        const at = list.indexOf(el);
        if (list.length) {
          const next = list[(at + 1 + list.length) % list.length];
          try { next.focus(); acted = "焦点移到 <" + next.tagName + ">"; } catch {}
        }
      } else if (name === "Escape" && document.activeElement && document.activeElement.blur) {
        try { document.activeElement.blur(); acted = "已取消焦点"; } catch {}
      }
      return { pressed: name, tag: el.tagName.toLowerCase(), acted };
    },

    async scroll(params = {}) {
      const direction = String(params.direction || "down").toLowerCase();
      const fast = isFastMode(params);
      const baseAmount = Number(params.amount) || Math.round(window.innerHeight * 0.8);
      const selStr = String(params.selector || "").trim();

      if (selStr) {
        const el = resolveElement(selStr);
        if (direction === "top") el.scrollTop = 0;
        else if (direction === "bottom") el.scrollTop = el.scrollHeight;
        else el.scrollBy(0, direction === "up" ? -baseAmount : baseAmount);
        return {
          scrolled: true, direction, element: selStr,
          scrollY: Math.round(el.scrollTop), scrollHeight: el.scrollHeight
        };
      }

      const beforeY = window.scrollY;
      if (fast) {
        if (direction === "top") window.scrollTo({ top: 0, behavior: "instant" });
        else if (direction === "bottom") window.scrollTo({ top: document.documentElement.scrollHeight, behavior: "instant" });
        else window.scrollBy({ top: direction === "up" ? -baseAmount : baseAmount, behavior: "instant" });
      } else {
        let totalDelta;
        if (direction === "top") totalDelta = -window.scrollY;
        else if (direction === "bottom") totalDelta = Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY);
        else {
          const jittered = Math.round(baseAmount * randBetween(0.85, 1.15));
          totalDelta = direction === "up" ? -jittered : jittered;
        }
        if (Math.abs(totalDelta) > 0) {
          const steps = randInt(5, 9);
          let moved = 0;
          for (let i = 1; i <= steps; i++) {
            const eased = 0.5 - 0.5 * Math.cos(Math.PI * (i / steps));
            const targetMoved = Math.round(totalDelta * eased);
            const step = targetMoved - moved;
            if (step !== 0) { window.scrollBy(0, step); moved = targetMoved; }
            await sleep(randInt(16, 32));
          }
        }
      }

      if (window.scrollY !== beforeY || document.documentElement.scrollHeight <= window.innerHeight + 2) {
        return {
          scrolled: true, direction, element: "window",
          scrollY: Math.round(window.scrollY), scrollHeight: document.documentElement.scrollHeight
        };
      }

      // 回退：主文档没动时，找面积最大的内部可滚动容器
      let best = null, bestArea = 0;
      for (const e of document.body.querySelectorAll("*")) {
        const st = getComputedStyle(e);
        if ((st.overflowY === "auto" || st.overflowY === "scroll") && e.scrollHeight > e.clientHeight + 5) {
          const area = e.clientWidth * e.clientHeight;
          if (area > bestArea) { best = e; bestArea = area; }
        }
      }
      if (best) {
        if (direction === "top") best.scrollTop = 0;
        else if (direction === "bottom") best.scrollTop = best.scrollHeight;
        else best.scrollBy(0, direction === "up" ? -baseAmount : baseAmount);
        return {
          scrolled: true, direction, element: best.tagName.toLowerCase(),
          scrollY: Math.round(best.scrollTop), scrollHeight: best.scrollHeight
        };
      }
      return {
        scrolled: false, direction,
        scrollY: Math.round(window.scrollY), scrollHeight: document.documentElement.scrollHeight
      };
    },

    text(params = {}) {
      const maxLen = Math.min(40000, Math.max(500, Number(params.maxLength) || 12000));
      const selStr = String(params.selector || "").trim();
      if (selStr) {
        const el = resolveElement(selStr);
        const t = (el.innerText || el.textContent || "").trim();
        return { text: t.slice(0, maxLen), length: t.length, url: location.href, title: document.title || "" };
      }
      const parts = [];
      const state = { total: 0 };
      const modals = getVisibleModals();
      for (const modal of modals) {
        const before = parts.length;
        collectText(modal, parts, state, maxLen);
        if (parts.length > before) parts.splice(before, 0, "[弹窗内容]");
      }
      const mainRoot = document.querySelector("main") || document.querySelector('[role="main"]') || document.body;
      collectText(mainRoot, parts, state, maxLen, modals);
      if (mainRoot !== document.body && state.total < 120) {
        collectText(document.body, parts, state, maxLen, [...modals, mainRoot]);
      }
      for (const root of getDocRoots(document)) {
        if (root === document) continue;
        collectText(root.body || root, parts, state, maxLen, modals);
      }
      const joined = parts.join("\n").slice(0, maxLen);
      return { text: joined, length: joined.length, url: location.href, title: document.title || "" };
    },

    findElements(params = {}) {
      const all = queryAllDeep(String(params.selector || ""));
      const sy = window.scrollY || 0;
      const items = [];
      const limit = Math.min(all.length, 20);
      for (let i = 0; i < limit; i++) {
        const el = all[i];
        const r = el.getBoundingClientRect();
        items.push({
          i,
          tag: el.tagName.toLowerCase(),
          text: cleanText(el.innerText || el.value || "", 80),
          href: String(el.href || "").slice(0, 200),
          x: Math.round(r.x + r.width / 2),
          y: Math.round(r.y + r.height / 2),
          w: Math.round(r.width),
          h: Math.round(r.height),
          pageY: Math.round(r.top + sy),
          visible: isVisible(el) && r.bottom > 0 && r.top < window.innerHeight
        });
      }
      return { count: all.length, shown: limit, items, scrollY: Math.round(sy) };
    },

    checkText(params = {}) {
      const needle = String(params.text || "").trim();
      if (!needle) throw new Error("缺少等待的文本参数");
      for (const root of getDocRoots(document)) {
        const body = root.body || root;
        const txt = String((body && (body.innerText || body.textContent)) || "");
        if (txt.includes(needle)) {
          return { found: true, url: location.href, title: document.title || "" };
        }
      }
      return { found: false };
    },

    checkSelector(params = {}) {
      const selector = String(params.selector || "").trim();
      if (!selector) throw new Error("缺少等待的选择器参数");
      const wantHidden = String(params.state || "visible").toLowerCase() === "hidden";
      const el = queryFirstDeep(selector);
      const visible = Boolean(el && isVisible(el));
      const matched = wantHidden ? !visible : visible;
      return {
        matched,
        url: location.href,
        title: document.title || ""
      };
    }
  };
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_all_declared_kinds() {
        for &kind in KINDS {
            let params = match kind {
                "click" | "click_sel" | "hover" | "find_elements" => r#"{"selector":"@e1"}"#,
                "click_xy" => r#"{"x":120,"y":340}"#,
                "type" => r#"{"selector":"@e2","text":"hello","submit":true,"fast":true}"#,
                "select" => r#"{"selector":"@e3","value":"opt1"}"#,
                "press" => r#"{"key":"Enter","selector":"@e2"}"#,
                "scroll" => r#"{"direction":"bottom","fast":true}"#,
                "check_text" => r#"{"text":"登录成功"}"#,
                "check_selector" => r#"{"selector":".modal","state":"hidden"}"#,
                _ => "{}",
            };
            let js = build(kind, params).unwrap_or_else(|e| panic!("{kind} failed: {e}"));
            assert!(!js.is_empty(), "{kind} produced empty JS");
        }
    }

    #[test]
    fn click_accepts_coord_string_and_xy() {
        let s1 = build("click", r#"{"selector":"735,695"}"#).unwrap();
        assert!(s1.contains("window.__aab.click"));
        assert!(s1.contains("735,695"));

        let s2 = build("click", r#"{"x":100,"y":200,"fast":true}"#).unwrap();
        assert!(s2.contains(r#""x":100.0"#) || s2.contains(r#""x":100"#));
        assert!(s2.contains(r#""fast":true"#));

        assert!(build("click", "{}").is_err());
    }

    #[test]
    fn unknown_kind_errors() {
        assert!(build("nonexistent", "{}").is_err());
    }
}
