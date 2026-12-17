/**
 * Android Agent Browser — Content Script（0 CDP）
 *
 * 独立命名空间（AAB_），与外部 ai-browser-pilot 完全隔离互不冲突。
 * 支持：snapshot（带 @eN 引用）、click、fill、press、scroll、text、html。
 */

(() => {
  if (window.__AAB_CONTENT_LOADED__) return;
  window.__AAB_CONTENT_LOADED__ = true;

  const refMap = new Map();

  const NOISE_TAGS = new Set([
    "SCRIPT",
    "STYLE",
    "NOSCRIPT",
    "TEMPLATE",
    "SVG",
    "HEAD",
    "META",
    "LINK",
  ]);

  const INTERACTIVE_SELECTOR = [
    "a[href]",
    "button",
    "input",
    "textarea",
    "select",
    "summary",
    "[role='button']",
    "[role='link']",
    "[role='textbox']",
    "[role='searchbox']",
    "[role='combobox']",
    "[role='checkbox']",
    "[role='radio']",
    "[role='switch']",
    "[role='tab']",
    "[role='menuitem']",
    "[contenteditable='true']",
    "[contenteditable='']",
  ].join(", ");

  function isVisible(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE) return false;
    if (el.hidden || el.getAttribute("aria-hidden") === "true") return false;
    const style = window.getComputedStyle(el);
    if (style.display === "none" || style.visibility === "hidden" || style.opacity === "0") {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
  }

  function cleanText(str, maxLen = 80) {
    return String(str || "")
      .replace(/\s+/g, " ")
      .trim()
      .slice(0, maxLen);
  }

  function getLabel(el) {
    const aria = el.getAttribute("aria-label");
    if (aria) return cleanText(aria);
    const labelledBy = el.getAttribute("aria-labelledby");
    if (labelledBy) {
      const text = labelledBy
        .split(/\s+/)
        .map((id) => document.getElementById(id)?.innerText || "")
        .join(" ");
      if (text.trim()) return cleanText(text);
    }
    if (el.id) {
      const lbl = document.querySelector(`label[for="${CSS.escape(el.id)}"]`);
      if (lbl) return cleanText(lbl.innerText);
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
      const key = raw.startsWith("@") ? raw.toLowerCase() : `@${raw.toLowerCase()}`;
      const el = refMap.get(key);
      if (!el || !el.isConnected) {
        throw new Error(`引用 ${key} 已失效或不存在，请先重新执行 get_backbone`);
      }
      return el;
    }

    let el = null;
    try {
      el = document.querySelector(raw);
    } catch (e) {
      throw new Error(`无效的 CSS 选择器 "${raw}"：${e.message}`);
    }
    if (!el) {
      throw new Error(`找不到元素：${raw}`);
    }
    return el;
  }

  function setNativeValue(el, value) {
    const proto =
      el.tagName === "TEXTAREA"
        ? window.HTMLTextAreaElement.prototype
        : window.HTMLInputElement.prototype;
    const desc = Object.getOwnPropertyDescriptor(proto, "value");
    if (desc && desc.set) {
      desc.set.call(el, value);
    } else {
      el.value = value;
    }
  }

  function cmdSnapshot(params = {}) {
    refMap.clear();
    const limit = Math.min(400, Math.max(20, Number(params.limit) || 200));
    const lines = [
      `Page: ${document.title || "(untitled)"}`,
      `URL: ${location.href}`,
      "---",
    ];

    // 提取主要标题帮助定位页面结构
    const headings = Array.from(document.querySelectorAll("h1, h2, h3")).filter(isVisible).slice(0, 15);
    for (const h of headings) {
      const txt = cleanText(h.innerText, 100);
      if (txt) lines.push(`${h.tagName.toLowerCase()}: ${txt}`);
    }

    const elements = Array.from(document.querySelectorAll(INTERACTIVE_SELECTOR)).filter(isVisible);
    let idx = 0;
    for (const el of elements) {
      if (idx >= limit) break;
      idx += 1;
      const ref = `@e${idx}`;
      refMap.set(ref, el);

      const tag = el.tagName.toLowerCase();
      const role = el.getAttribute("role") || (tag === "input" ? `input:${el.type || "text"}` : tag);
      const label = getLabel(el);
      const extras = [];
      if (tag === "input" || tag === "textarea" || tag === "select") {
        const val = cleanText(el.value || "", 40);
        if (val) extras.push(`value="${val}"`);
        if (el.type === "checkbox" || el.type === "radio") {
          extras.push(el.checked ? "[checked]" : "[unchecked]");
        }
      }
      if (tag === "a" && el.getAttribute("href")) {
        const href = cleanText(el.getAttribute("href"), 60);
        if (href && !href.startsWith("javascript:")) extras.push(`href="${href}"`);
      }
      const suffix = extras.length ? ` ${extras.join(" ")}` : "";
      lines.push(`[${ref}] <${role}> "${label}"${suffix}`);
    }

    if (elements.length > limit) {
      lines.push(`… 还有 ${elements.length - limit} 个可交互元素未列出`);
    }

    return {
      ok: true,
      data: {
        title: document.title || "",
        url: location.href,
        count: idx,
        formatted: lines.join("\n"),
      },
    };
  }

  async function cmdClick(params = {}) {
    const el = resolveElement(params.target);
    el.scrollIntoView({ behavior: "instant", block: "center", inline: "center" });
    const rect = el.getBoundingClientRect();
    const init = {
      bubbles: true,
      cancelable: true,
      view: window,
      clientX: rect.left + rect.width / 2,
      clientY: rect.top + rect.height / 2,
    };
    el.dispatchEvent(new PointerEvent("pointerdown", init));
    el.dispatchEvent(new MouseEvent("mousedown", init));
    if (typeof el.focus === "function") el.focus();
    el.dispatchEvent(new PointerEvent("pointerup", init));
    el.dispatchEvent(new MouseEvent("mouseup", init));
    el.click();

    const data = {
      clicked: params.target,
      tag: el.tagName.toLowerCase(),
      label: getLabel(el),
      url: location.href,
      title: document.title || "",
    };
    if (el.tagName === "INPUT" && (el.type === "checkbox" || el.type === "radio")) {
      await new Promise((r) => setTimeout(r, 30));
      data.checked = Boolean(el.checked);
    }
    return { ok: true, data };
  }

  async function cmdFill(params = {}) {
    const el = resolveElement(params.target);
    const text = String(params.text ?? "");
    const shouldSubmit = Boolean(params.submit);

    el.scrollIntoView({ behavior: "instant", block: "center", inline: "center" });
    if (typeof el.focus === "function") el.focus();

    const isInput = el.tagName === "INPUT" || el.tagName === "TEXTAREA";
    const isEditable = Boolean(el.isContentEditable);
    if (!isInput && !isEditable) {
      throw new Error(`目标元素 <${el.tagName.toLowerCase()}> 不支持输入`);
    }

    if (isInput) {
      setNativeValue(el, text);
      el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertReplacementText", data: text }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
    } else {
      const sel = window.getSelection();
      const range = document.createRange();
      range.selectNodeContents(el);
      sel.removeAllRanges();
      sel.addRange(range);
      if (!document.execCommand("insertText", false, text)) {
        el.innerText = text;
      }
      el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertReplacementText", data: text }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
    }

    if (shouldSubmit) {
      const keyInit = { key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true };
      el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
      el.dispatchEvent(new KeyboardEvent("keypress", keyInit));
      el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
      if (el.form && typeof el.form.requestSubmit === "function") {
        el.form.requestSubmit();
      }
    }

    await new Promise((r) => setTimeout(r, 20));
    const actual = isInput ? String(el.value ?? "") : String(el.innerText ?? "");
    return {
      ok: true,
      data: {
        target: params.target,
        length: actual.length,
        matched: actual === text,
      },
    };
  }

  function cmdPress(params = {}) {
    const key = String(params.key || "Enter");
    const targetEl = params.target
      ? resolveElement(params.target)
      : document.activeElement || document.body;

    const keyInit = {
      key,
      code: key,
      keyCode: key === "Enter" ? 13 : key === "Escape" ? 27 : key === "Tab" ? 9 : 0,
      bubbles: true,
      cancelable: true,
    };
    targetEl.dispatchEvent(new KeyboardEvent("keydown", keyInit));
    targetEl.dispatchEvent(new KeyboardEvent("keypress", keyInit));
    targetEl.dispatchEvent(new KeyboardEvent("keyup", keyInit));

    if (key === "Enter" && targetEl.form && typeof targetEl.form.requestSubmit === "function") {
      targetEl.form.requestSubmit();
    }
    return { ok: true, data: { key } };
  }

  function cmdScroll(params = {}) {
    const direction = String(params.direction || "down").toLowerCase();
    const amount = Number(params.amount) || Math.round(window.innerHeight * 0.8);
    if (direction === "top") {
      window.scrollTo({ top: 0, behavior: "instant" });
    } else if (direction === "bottom") {
      window.scrollTo({ top: document.documentElement.scrollHeight, behavior: "instant" });
    } else if (direction === "up") {
      window.scrollBy({ top: -amount, behavior: "instant" });
    } else {
      window.scrollBy({ top: amount, behavior: "instant" });
    }
    return {
      ok: true,
      data: {
        direction,
        scrollY: Math.round(window.scrollY),
        scrollHeight: document.documentElement.scrollHeight,
      },
    };
  }

  function cmdText(params = {}) {
    const maxLen = Math.min(30000, Math.max(500, Number(params.maxLength) || 12000));
    const root =
      document.querySelector("main") ||
      document.querySelector('[role="main"]') ||
      document.body;
    const parts = [];
    const walker = document.createTreeWalker(root || document.body, NodeFilter.SHOW_TEXT);
    let node = walker.nextNode();
    let total = 0;
    while (node && total < maxLen) {
      const parent = node.parentElement;
      if (parent && !NOISE_TAGS.has(parent.tagName) && isVisible(parent)) {
        const s = node.nodeValue?.replace(/\s+/g, " ").trim();
        if (s) {
          parts.push(s);
          total += s.length + 1;
        }
      }
      node = walker.nextNode();
    }
    return {
      ok: true,
      data: {
        title: document.title || "",
        url: location.href,
        text: parts.join("\n").slice(0, maxLen),
      },
    };
  }

  function cmdHtml(params = {}) {
    const maxLen = Math.min(500000, Math.max(1000, Number(params.maxLength) || 200000));
    const raw = document.documentElement?.outerHTML || "";
    return {
      ok: true,
      data: {
        title: document.title || "",
        url: location.href,
        length: raw.length,
        truncated: raw.length > maxLen,
        html: raw.length > maxLen ? raw.slice(0, maxLen) : raw,
      },
    };
  }

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || msg.type !== "AAB_DOM_COMMAND") return false;
    (async () => {
      switch (msg.action) {
        case "snapshot":
          return cmdSnapshot(msg.params);
        case "click":
          return await cmdClick(msg.params);
        case "fill":
          return await cmdFill(msg.params);
        case "press":
          return cmdPress(msg.params);
        case "scroll":
          return cmdScroll(msg.params);
        case "text":
          return cmdText(msg.params);
        case "html":
          return cmdHtml(msg.params);
        default:
          return { ok: false, error: `未知页面动作：${msg.action}` };
      }
    })()
      .then((res) => sendResponse(res))
      .catch((err) => sendResponse({ ok: false, error: err?.message || String(err) }));
    return true;
  });
})();
