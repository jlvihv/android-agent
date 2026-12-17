/**
 * Android Agent Browser — Content Script（0 CDP）
 *
 * 独立命名空间（AAB_），与外部 ai-browser-pilot 完全隔离互不冲突。
 * 支持穿透开放 Shadow DOM 与同源 iframe。
 * 动作：snapshot（@eN 引用）、click、hover、fill、select、press、scroll、text、html、wait_text、wait_selector。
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

  function getDocRoots(root = document, seen = new Set(), out = []) {
    if (!root || seen.has(root)) return out;
    seen.add(root);
    out.push(root);

    let elements;
    try {
      elements = root.querySelectorAll("*");
    } catch {
      return out;
    }

    for (const el of elements) {
      if (el.shadowRoot) {
        getDocRoots(el.shadowRoot, seen, out);
      }
      if (el.tagName === "IFRAME" || el.tagName === "FRAME") {
        try {
          if (el.contentDocument) {
            getDocRoots(el.contentDocument, seen, out);
          }
        } catch {
          // 跨域 iframe 无法访问，静默跳过
        }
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
          if (!seen.has(el)) {
            seen.add(el);
            results.push(el);
          }
        }
      } catch {
        // 忽略单个 root 上的选择器异常
      }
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
          throw new Error(`无效的 CSS 选择器 "${selector}"：${e.message}`);
        }
      }
    }
    return null;
  }

  function isVisible(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE) return false;
    if (el.hidden || el.getAttribute("aria-hidden") === "true") return false;
    const win = el.ownerDocument?.defaultView || window;
    const style = win.getComputedStyle(el);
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
    const doc = el.ownerDocument || document;
    const labelledBy = el.getAttribute("aria-labelledby");
    if (labelledBy) {
      const text = labelledBy
        .split(/\s+/)
        .map((id) => doc.getElementById(id)?.innerText || "")
        .join(" ");
      if (text.trim()) return cleanText(text);
    }
    if (el.id) {
      const lbl = doc.querySelector(`label[for="${CSS.escape(el.id)}"]`);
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

    const el = queryFirstDeep(raw);
    if (!el) {
      throw new Error(`找不到元素：${raw}`);
    }
    return el;
  }

  function setNativeValue(el, value) {
    const win = el.ownerDocument?.defaultView || window;
    const proto =
      el.tagName === "TEXTAREA"
        ? win.HTMLTextAreaElement.prototype
        : win.HTMLInputElement.prototype;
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

    const headings = queryAllDeep("h1, h2, h3").filter(isVisible).slice(0, 15);
    for (const h of headings) {
      const txt = cleanText(h.innerText, 100);
      if (txt) lines.push(`${h.tagName.toLowerCase()}: ${txt}`);
    }

    const elements = queryAllDeep(INTERACTIVE_SELECTOR).filter(isVisible);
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
      if (el.ownerDocument !== document) {
        extras.push("[iframe]");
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

  // -------------------------------------------------------------------------
  // 拟人执行层（随机落点、曲线鼠标轨迹、逐字打字、分段平滑滚动；本地调试自动豁免）
  // -------------------------------------------------------------------------

  const lastPointer = { x: null, y: null };
  const HUMAN_TYPE_MAX_CHARS = 80;

  function sleep(ms) {
    return new Promise((r) => setTimeout(r, ms));
  }

  function randBetween(min, max) {
    return min + Math.random() * (max - min);
  }

  function randInt(min, max) {
    return Math.round(randBetween(min, max));
  }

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
    if (fast || rect.width < 6 || rect.height < 6) {
      return { x: cx, y: cy };
    }
    // 避开元素外缘 15%，用两段均匀分布相加模拟中心偏置的自然落点
    const jitterX = (Math.random() + Math.random() - 1) * rect.width * 0.35;
    const jitterY = (Math.random() + Math.random() - 1) * rect.height * 0.35;
    return {
      x: Math.round((cx + jitterX) * 10) / 10,
      y: Math.round((cy + jitterY) * 10) / 10,
    };
  }

  async function scrollElementIntoViewHuman(el, fast) {
    const rect = el.getBoundingClientRect();
    const inView =
      rect.top >= 0 &&
      rect.left >= 0 &&
      rect.bottom <= window.innerHeight &&
      rect.right <= window.innerWidth;
    if (inView) return;
    if (fast) {
      el.scrollIntoView({ behavior: "instant", block: "center", inline: "center" });
      return;
    }
    el.scrollIntoView({ behavior: "smooth", block: "center", inline: "center" });
    await sleep(randInt(140, 280));
  }

  async function movePointerHuman(el, win, targetX, targetY, fast) {
    const doc = el.ownerDocument || document;
    const baseInit = {
      bubbles: true,
      cancelable: true,
      view: win,
      pointerType: "mouse",
      isPrimary: true,
    };

    if (!fast) {
      const startX =
        lastPointer.x !== null
          ? lastPointer.x
          : Math.max(4, Math.min(win.innerWidth - 4, targetX + randBetween(-140, 140)));
      const startY =
        lastPointer.y !== null
          ? lastPointer.y
          : Math.max(4, Math.min(win.innerHeight - 4, targetY + randBetween(-110, 110)));

      // 二次贝塞尔曲线控制点，带一点自然弧度
      const midX = (startX + targetX) / 2 + randBetween(-35, 35);
      const midY = (startY + targetY) / 2 + randBetween(-28, 28);
      const steps = randInt(5, 9);

      for (let i = 1; i <= steps; i++) {
        const t = i / steps;
        const inv = 1 - t;
        const x = inv * inv * startX + 2 * inv * t * midX + t * t * targetX;
        const y = inv * inv * startY + 2 * inv * t * midY + t * t * targetY;
        const moveInit = { ...baseInit, clientX: x, clientY: y };
        const overEl = doc.elementFromPoint(x, y) || el;
        overEl.dispatchEvent(new PointerEvent("pointermove", moveInit));
        overEl.dispatchEvent(new MouseEvent("mousemove", moveInit));
        await sleep(randInt(12, 26));
      }
    }

    lastPointer.x = targetX;
    lastPointer.y = targetY;

    const finalInit = { ...baseInit, clientX: targetX, clientY: targetY };
    el.dispatchEvent(new PointerEvent("pointerover", finalInit));
    el.dispatchEvent(new PointerEvent("pointerenter", { ...finalInit, bubbles: false }));
    el.dispatchEvent(new MouseEvent("mouseover", finalInit));
    el.dispatchEvent(new MouseEvent("mouseenter", { ...finalInit, bubbles: false }));
    el.dispatchEvent(new PointerEvent("pointermove", finalInit));
    el.dispatchEvent(new MouseEvent("mousemove", finalInit));
    return finalInit;
  }

  async function cmdClick(params = {}) {
    const el = resolveElement(params.target);
    const win = el.ownerDocument?.defaultView || window;
    const fast = isFastMode(params);

    await scrollElementIntoViewHuman(el, fast);
    const rect = el.getBoundingClientRect();
    const { x, y } = pickHumanPoint(rect, fast);
    const init = await movePointerHuman(el, win, x, y, fast);

    if (!fast) {
      await sleep(randInt(30, 85));
    }

    el.dispatchEvent(new PointerEvent("pointerdown", { ...init, button: 0, buttons: 1 }));
    el.dispatchEvent(new MouseEvent("mousedown", { ...init, button: 0, buttons: 1 }));
    if (typeof el.focus === "function") el.focus();

    if (!fast) {
      await sleep(randInt(45, 125));
    }

    el.dispatchEvent(new PointerEvent("pointerup", { ...init, button: 0, buttons: 0 }));
    el.dispatchEvent(new MouseEvent("mouseup", { ...init, button: 0, buttons: 0 }));
    el.click();

    const data = {
      clicked: params.target,
      tag: el.tagName.toLowerCase(),
      label: getLabel(el),
      url: location.href,
      title: document.title || "",
    };
    if (el.tagName === "INPUT" && (el.type === "checkbox" || el.type === "radio")) {
      await sleep(30);
      data.checked = Boolean(el.checked);
    }
    return { ok: true, data };
  }

  async function cmdHover(params = {}) {
    const el = resolveElement(params.target);
    const win = el.ownerDocument?.defaultView || window;
    const fast = isFastMode(params);

    await scrollElementIntoViewHuman(el, fast);
    const rect = el.getBoundingClientRect();
    const { x, y } = pickHumanPoint(rect, fast);
    await movePointerHuman(el, win, x, y, fast);

    return {
      ok: true,
      data: {
        target: params.target,
        tag: el.tagName.toLowerCase(),
        label: getLabel(el),
      },
    };
  }

  async function cmdFill(params = {}) {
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
      throw new Error(`目标元素 <${el.tagName.toLowerCase()}> 不支持输入`);
    }

    if (!fast) {
      const rect = el.getBoundingClientRect();
      const { x, y } = pickHumanPoint(rect, false);
      const init = await movePointerHuman(el, win, x, y, false);
      el.dispatchEvent(new PointerEvent("pointerdown", { ...init, button: 0, buttons: 1 }));
      el.dispatchEvent(new MouseEvent("mousedown", { ...init, button: 0, buttons: 1 }));
      if (typeof el.focus === "function") el.focus();
      await sleep(randInt(35, 90));
      el.dispatchEvent(new PointerEvent("pointerup", { ...init, button: 0, buttons: 0 }));
      el.dispatchEvent(new MouseEvent("mouseup", { ...init, button: 0, buttons: 0 }));
      el.click();
      await sleep(randInt(40, 110));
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
          const isPauseChar = ch === " " || /[.,，。!?！？\n]/.test(ch);
          const delay = isPauseChar || Math.random() < 0.08 ? randInt(130, 230) : randInt(35, 105);
          await sleep(delay);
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
          const delay = ch === " " || Math.random() < 0.08 ? randInt(130, 230) : randInt(35, 105);
          await sleep(delay);
        }
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } else {
        if (!doc.execCommand("insertText", false, text)) {
          el.innerText = text;
        }
        el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertReplacementText", data: text }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
      }
    }

    if (shouldSubmit) {
      if (!fast) await sleep(randInt(120, 260));
      const keyInit = { key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true };
      el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
      el.dispatchEvent(new KeyboardEvent("keypress", keyInit));
      if (!fast) await sleep(randInt(35, 85));
      el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
      if (el.form && typeof el.form.requestSubmit === "function") {
        el.form.requestSubmit();
      }
    }

    await sleep(20);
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

  function cmdSelect(params = {}) {
    const el = resolveElement(params.target);
    if (el.tagName !== "SELECT") {
      throw new Error(`目标元素 <${el.tagName.toLowerCase()}> 不是 <select> 下拉框`);
    }
    const want = String(params.value ?? "");
    const options = Array.from(el.options);
    const match =
      options.find((o) => o.value === want) ||
      options.find((o) => o.text.trim() === want) ||
      options.find((o) => o.text.trim().toLowerCase().includes(want.toLowerCase()));
    if (!match) {
      const available = options.slice(0, 15).map((o) => `${o.value} (${o.text.trim()})`).join(", ");
      throw new Error(`下拉框中找不到选项 "${want}"。可选：${available}`);
    }
    el.value = match.value;
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    return {
      ok: true,
      data: {
        target: params.target,
        value: match.value,
        label: match.text.trim(),
      },
    };
  }

  async function cmdPress(params = {}) {
    const key = String(params.key || "Enter");
    const fast = isFastMode(params);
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
    if (!fast) await sleep(randInt(35, 90));
    targetEl.dispatchEvent(new KeyboardEvent("keyup", keyInit));

    if (key === "Enter" && targetEl.form && typeof targetEl.form.requestSubmit === "function") {
      targetEl.form.requestSubmit();
    }
    return { ok: true, data: { key } };
  }

  async function cmdScroll(params = {}) {
    const direction = String(params.direction || "down").toLowerCase();
    const fast = isFastMode(params);
    const baseAmount = Number(params.amount) || Math.round(window.innerHeight * 0.8);

    if (fast) {
      if (direction === "top") {
        window.scrollTo({ top: 0, behavior: "instant" });
      } else if (direction === "bottom") {
        window.scrollTo({ top: document.documentElement.scrollHeight, behavior: "instant" });
      } else if (direction === "up") {
        window.scrollBy({ top: -baseAmount, behavior: "instant" });
      } else {
        window.scrollBy({ top: baseAmount, behavior: "instant" });
      }
    } else {
      let totalDelta;
      if (direction === "top") {
        totalDelta = -window.scrollY;
      } else if (direction === "bottom") {
        totalDelta = Math.max(0, document.documentElement.scrollHeight - window.innerHeight - window.scrollY);
      } else {
        const jittered = Math.round(baseAmount * randBetween(0.85, 1.15));
        totalDelta = direction === "up" ? -jittered : jittered;
      }

      if (Math.abs(totalDelta) > 0) {
        const steps = randInt(6, 11);
        let moved = 0;
        for (let i = 1; i <= steps; i++) {
          const progress = i / steps;
          // 平滑缓动曲线（先加速后减速）
          const eased = 0.5 - 0.5 * Math.cos(Math.PI * progress);
          const targetMoved = Math.round(totalDelta * eased);
          const step = targetMoved - moved;
          if (step !== 0) {
            window.scrollBy(0, step);
            moved = targetMoved;
          }
          await sleep(randInt(18, 38));
        }
      }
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

  function collectText(root, parts, state, maxLen) {
    if (!root || state.total >= maxLen) return;
    const doc = root.ownerDocument || document;
    const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    let node = walker.nextNode();
    while (node && state.total < maxLen) {
      const parent = node.parentElement;
      if (parent && !NOISE_TAGS.has(parent.tagName) && isVisible(parent)) {
        const s = node.nodeValue?.replace(/\s+/g, " ").trim();
        if (s) {
          parts.push(s);
          state.total += s.length + 1;
        }
      }
      node = walker.nextNode();
    }
  }

  function cmdText(params = {}) {
    const maxLen = Math.min(30000, Math.max(500, Number(params.maxLength) || 12000));
    const parts = [];
    const state = { total: 0 };

    const mainRoot =
      document.querySelector("main") ||
      document.querySelector('[role="main"]') ||
      document.body;
    collectText(mainRoot, parts, state, maxLen);

    // 追加同源 iframe / 开放 shadowRoot 中的文本
    for (const root of getDocRoots(document)) {
      if (root === document) continue;
      const body = root.body || root;
      collectText(body, parts, state, maxLen);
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

  async function cmdWaitText(params = {}) {
    const needle = String(params.text || "").trim();
    if (!needle) throw new Error("缺少等待的文本参数");
    const timeoutMs = Math.min(30000, Math.max(500, Number(params.timeout) || 10000));
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      for (const root of getDocRoots(document)) {
        const body = root.body || root;
        const txt = String(body.innerText || body.textContent || "");
        if (txt.includes(needle)) {
          return {
            ok: true,
            data: { text: needle, elapsedMs: Date.now() - start, url: location.href, title: document.title || "" },
          };
        }
      }
      await new Promise((r) => setTimeout(r, 150));
    }
    throw new Error(`等待文本 "${needle}" 超时（${timeoutMs}ms）`);
  }

  async function cmdWaitSelector(params = {}) {
    const selector = String(params.selector || "").trim();
    if (!selector) throw new Error("缺少等待的选择器参数");
    const wantHidden = String(params.state || "visible").toLowerCase() === "hidden";
    const timeoutMs = Math.min(30000, Math.max(500, Number(params.timeout) || 10000));
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      const el = queryFirstDeep(selector);
      const visible = Boolean(el && isVisible(el));
      if (wantHidden ? !visible : visible) {
        return {
          ok: true,
          data: {
            selector,
            state: wantHidden ? "hidden" : "visible",
            elapsedMs: Date.now() - start,
            url: location.href,
            title: document.title || "",
          },
        };
      }
      await new Promise((r) => setTimeout(r, 150));
    }
    throw new Error(`等待选择器 "${selector}" (${wantHidden ? "隐藏" : "可见"}) 超时（${timeoutMs}ms）`);
  }

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || msg.type !== "AAB_DOM_COMMAND") return false;
    (async () => {
      switch (msg.action) {
        case "snapshot":
          return cmdSnapshot(msg.params);
        case "click":
          return await cmdClick(msg.params);
        case "hover":
          return await cmdHover(msg.params);
        case "fill":
          return await cmdFill(msg.params);
        case "select":
          return cmdSelect(msg.params);
        case "press":
          return await cmdPress(msg.params);
        case "scroll":
          return await cmdScroll(msg.params);
        case "text":
          return cmdText(msg.params);
        case "html":
          return cmdHtml(msg.params);
        case "wait_text":
          return await cmdWaitText(msg.params);
        case "wait_selector":
          return await cmdWaitSelector(msg.params);
        default:
          return { ok: false, error: `未知页面动作：${msg.action}` };
      }
    })()
      .then((res) => sendResponse(res))
      .catch((err) => sendResponse({ ok: false, error: err?.message || String(err) }));
    return true;
  });
})();
