/**
 * Android Agent Browser — Content Script（0 CDP）
 *
 * 独立命名空间（AAB_），与外部 ai-browser-pilot 完全隔离互不冲突。
 * 支持穿透开放 Shadow DOM 与同源 iframe。
 * 动作：snapshot（@eN 引用）、click、hover、fill、select、press、scroll、text、html、wait_text、wait_selector。
 */

(() => {
  const CONTENT_VERSION = "1.12.0";
  if (window.__AAB_CONTENT_VERSION__ === CONTENT_VERSION) return;
  if (typeof window.__AAB_CONTENT_CLEANUP__ === "function") {
    try {
      window.__AAB_CONTENT_CLEANUP__();
    } catch {}
  }
  window.__AAB_CONTENT_LOADED__ = true;
  window.__AAB_CONTENT_VERSION__ = CONTENT_VERSION;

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
    "label",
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
    "[role='option']",
    "[role='treeitem']",
    "[tabindex]:not([tabindex='-1'])",
    "[contenteditable='true']",
    "[contenteditable='']",
    "[draggable='true']",
  ].join(", ");

  const MODAL_SELECTOR = [
    "[role='dialog']",
    "[role='alertdialog']",
    "[aria-modal='true']",
    "dialog[open]",
    ".t-dialog",
    ".t-drawer",
    ".ant-modal",
    ".ant-drawer",
    ".el-dialog",
    ".el-drawer",
    ".el-message-box",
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
    if (
      style.display === "none" ||
      style.visibility === "hidden" ||
      style.opacity === "0"
    ) {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
  }

  function getVisibleModals() {
    const raw = queryAllDeep(MODAL_SELECTOR).filter(isVisible);
    // 去掉嵌套在另一个可见弹窗内部的重复外框
    return raw.filter(
      (el) => !raw.some((other) => other !== el && other.contains(el)),
    );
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
        "",
    );
  }

  function resolveElement(target) {
    const raw = String(target || "").trim();
    if (!raw) throw new Error("缺少目标选择器或 @eN 引用");

    if (/^@?e\d+$/i.test(raw)) {
      const key = raw.startsWith("@")
        ? raw.toLowerCase()
        : `@${raw.toLowerCase()}`;
      const el = refMap.get(key);
      if (!el || !el.isConnected) {
        throw new Error(
          `引用 ${key} 已失效或不存在，请先重新执行 get_backbone`,
        );
      }
      return el;
    }

    const el = queryFirstDeep(raw);
    if (!el) {
      throw new Error(`找不到元素：${raw}`);
    }
    return el;
  }

  function resolveElementAtPoint(x, y) {
    let doc = document;
    let cx = x;
    let cy = y;
    let el = doc.elementFromPoint(cx, cy);
    // 若命中同源 iframe，继续向下定位 iframe 内的真实元素
    for (
      let depth = 0;
      depth < 3 && el && (el.tagName === "IFRAME" || el.tagName === "FRAME");
      depth++
    ) {
      try {
        const innerDoc = el.contentDocument;
        if (!innerDoc) break;
        const rect = el.getBoundingClientRect();
        cx -= rect.left;
        cy -= rect.top;
        const inner = innerDoc.elementFromPoint(cx, cy);
        if (!inner) break;
        doc = innerDoc;
        el = inner;
      } catch {
        break;
      }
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
    } catch {
      // 隔离世界或跨 frame 原型链不匹配时安全降级，避免 Illegal invocation
    }
    el.value = value;
  }

  function isMeaningfulInteractive(el, inModal) {
    const tag = el.tagName;
    // 隐藏的 <input type="file"> 在现代前端上传组件里极常见，保留进 backbone 便于 upload 精确指定
    if (tag === "INPUT" && String(el.type || "").toLowerCase() === "file") {
      return !el.disabled;
    }
    if (!isVisible(el)) return false;
    if (tag === "LABEL") {
      // 仅保留关联表单控件或可点击的 label（如 AntD/TDesign 自定义 radio/checkbox 外壳）
      if (el.getAttribute("for") || el.querySelector("input, select, textarea"))
        return true;
      const win = el.ownerDocument?.defaultView || window;
      return (
        win.getComputedStyle(el).cursor === "pointer" &&
        cleanText(el.innerText, 80).length > 0
      );
    }
    if (
      el.hasAttribute("tabindex") &&
      !el.matches("a[href], button, input, textarea, select, summary, [role]")
    ) {
      const rect = el.getBoundingClientRect();
      // 排除整页/整弹窗级别的大容器 wrapper
      if (
        rect.width > window.innerWidth * 0.7 &&
        rect.height > window.innerHeight * 0.5
      )
        return false;
      const lbl = getLabel(el);
      if (!lbl && !inModal) return false;
    }
    return true;
  }

  function collectModalClickableExtras(modal, existingSet) {
    const extras = [];
    const win = modal.ownerDocument?.defaultView || window;
    for (const el of modal.querySelectorAll("div, span, li, p")) {
      if (existingSet.has(el) || !isVisible(el)) continue;
      if (
        el.querySelector(
          "button, a[href], input, select, textarea, [role='button'], [role='radio'], [role='checkbox']",
        )
      ) {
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
    let role =
      el.getAttribute("role") ||
      (tag === "input" ? `input:${el.type || "text"}` : tag);
    let label = getLabel(el);
    const extras = [];
    if (inModal) extras.push("[modal]");
    if (tag === "input" && String(el.type || "").toLowerCase() === "file") {
      extras.push("[file-input]");
      if (el.multiple) extras.push("[multiple]");
      if (el.accept) extras.push(`accept="${cleanText(el.accept, 30)}"`);
      if (!label) {
        const p = el.parentElement;
        const hint = cleanText(
          p?.innerText || p?.parentElement?.innerText || "",
          40,
        );
        if (hint) label = hint;
      }
    } else if (tag === "input" || tag === "textarea" || tag === "select") {
      const val = cleanText(el.value || "", 40);
      if (val) extras.push(`value="${val}"`);
      if (el.type === "checkbox" || el.type === "radio") {
        extras.push(el.checked ? "[checked]" : "[unchecked]");
      }
    } else if (tag === "label") {
      const innerInput = el.querySelector(
        "input[type='radio'], input[type='checkbox']",
      );
      if (innerInput) {
        role = innerInput.type;
        extras.push(innerInput.checked ? "[checked]" : "[unchecked]");
      }
    }
    if (el.getAttribute("draggable") === "true") {
      extras.push("[draggable]");
    }
    const ariaChecked = el.getAttribute("aria-checked");
    if (ariaChecked === "true" && !extras.includes("[checked]"))
      extras.push("[checked]");
    if (ariaChecked === "false" && !extras.includes("[unchecked]"))
      extras.push("[unchecked]");
    if (tag === "a" && el.getAttribute("href")) {
      const href = cleanText(el.getAttribute("href"), 60);
      if (href && !href.startsWith("javascript:"))
        extras.push(`href="${href}"`);
    }
    if (el.ownerDocument !== document) {
      extras.push("[iframe]");
    }
    const suffix = extras.length ? ` ${extras.join(" ")}` : "";
    return `[${ref}] <${role}> "${label}"${suffix}`;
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

    const modals = getVisibleModals();
    const ordered = [];
    const seen = new Set();

    // 1. 存在可见弹窗/抽屉时优先扫描弹窗内元素，避免被底层表格挤出 limit 上限
    for (const modal of modals) {
      for (const el of modal.querySelectorAll(INTERACTIVE_SELECTOR)) {
        if (!seen.has(el) && isMeaningfulInteractive(el, true)) {
          seen.add(el);
          ordered.push({ el, inModal: true });
        }
      }
      for (const el of collectModalClickableExtras(modal, seen)) {
        ordered.push({ el, inModal: true });
      }
    }

    // 2. 扫描页面其余可交互元素
    for (const el of queryAllDeep(INTERACTIVE_SELECTOR)) {
      if (!seen.has(el) && isMeaningfulInteractive(el, false)) {
        seen.add(el);
        ordered.push({ el, inModal: false });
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
      const ref = `@e${idx}`;
      refMap.set(ref, el);
      lines.push(formatInteractiveLine(el, ref, inModal));
    }

    if (ordered.length > limit) {
      lines.push(`… 还有 ${ordered.length - limit} 个可交互元素未列出`);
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
  // 超过 12 字（尤其长中文富文本/React 受控表单）直接走极速原生赋值，避免逐字触发重渲染导致慢或超时
  const HUMAN_TYPE_MAX_CHARS = 12;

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
    // 后台标签页里 Chrome 会把每次 setTimeout 限流到 >=1000ms，跳过拟人分段 sleep 避免 click/type 动辄卡 7~12 秒
    if (document.hidden) return true;
    try {
      if (location.protocol === "file:") return true;
      const h = location.hostname || "";
      if (
        h === "localhost" ||
        h === "127.0.0.1" ||
        h === "::1" ||
        h === "[::1]" ||
        h.endsWith(".localhost")
      ) {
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
      el.scrollIntoView({
        behavior: "instant",
        block: "center",
        inline: "center",
      });
      return;
    }
    el.scrollIntoView({
      behavior: "smooth",
      block: "center",
      inline: "center",
    });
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
          : Math.max(
              4,
              Math.min(win.innerWidth - 4, targetX + randBetween(-140, 140)),
            );
      const startY =
        lastPointer.y !== null
          ? lastPointer.y
          : Math.max(
              4,
              Math.min(win.innerHeight - 4, targetY + randBetween(-110, 110)),
            );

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
    el.dispatchEvent(
      new PointerEvent("pointerenter", { ...finalInit, bubbles: false }),
    );
    el.dispatchEvent(new MouseEvent("mouseover", finalInit));
    el.dispatchEvent(
      new MouseEvent("mouseenter", { ...finalInit, bubbles: false }),
    );
    el.dispatchEvent(new PointerEvent("pointermove", finalInit));
    el.dispatchEvent(new MouseEvent("mousemove", finalInit));
    return finalInit;
  }

  async function cmdClick(params = {}) {
    const fast = isFastMode(params);
    const hasCoords =
      params.x !== undefined &&
      params.y !== undefined &&
      Number.isFinite(Number(params.x)) &&
      Number.isFinite(Number(params.y));

    let el;
    let x;
    let y;
    if (hasCoords && !params.target) {
      const hit = resolveElementAtPoint(Number(params.x), Number(params.y));
      if (!hit.el) {
        throw new Error(`坐标 (${params.x}, ${params.y}) 处没有元素`);
      }
      // 命中跨域 iframe：交还给 background.js 换算子坐标后转发到子 frame 点击
      if (hit.el.tagName === "IFRAME" || hit.el.tagName === "FRAME") {
        const rect = hit.el.getBoundingClientRect();
        return {
          ok: false,
          crossOriginIframe: {
            src: hit.el.src || hit.el.getAttribute("src") || "",
            innerX: hit.x - rect.left,
            innerY: hit.y - rect.top,
            rect: {
              left: rect.left,
              top: rect.top,
              width: rect.width,
              height: rect.height,
            },
          },
        };
      }
      el = hit.el;
      x = hit.x;
      y = hit.y;
    } else {
      el = resolveElement(params.target);
      await scrollElementIntoViewHuman(el, fast);
      const rect = el.getBoundingClientRect();
      const pt = pickHumanPoint(rect, fast);
      x = pt.x;
      y = pt.y;
    }

    const win = el.ownerDocument?.defaultView || window;
    const init = await movePointerHuman(el, win, x, y, fast);

    if (!fast) {
      await sleep(randInt(30, 85));
    }

    el.dispatchEvent(
      new PointerEvent("pointerdown", { ...init, button: 0, buttons: 1 }),
    );
    el.dispatchEvent(
      new MouseEvent("mousedown", { ...init, button: 0, buttons: 1 }),
    );
    if (typeof el.focus === "function") el.focus();

    if (!fast) {
      await sleep(randInt(45, 125));
    }

    el.dispatchEvent(
      new PointerEvent("pointerup", { ...init, button: 0, buttons: 0 }),
    );
    el.dispatchEvent(
      new MouseEvent("mouseup", { ...init, button: 0, buttons: 0 }),
    );
    // 链接 target=_blank（或自定义新窗口 target）时，把它当成「在当前标签里点开」
    // （和手机 WebView 的 target_fix 一样）：改成 _self 再触发原始点击，让浏览器走
    // 正常的同标签导航 —— 这样 Referer / document.referrer / Sec-Fetch-Site /
    // history 都是自然的（用 chrome.tabs.create 开新标签这四样全丢，像直接敲地址）。
    const targetAnchor = el.closest?.("a[href]");
    const rawTarget = targetAnchor?.getAttribute("target") || "";
    const hrefAttr = targetAnchor ? targetAnchor.href || "" : "";
    const opensBlank =
      Boolean(targetAnchor) &&
      rawTarget &&
      !/^_?(self|top|parent)$/i.test(rawTarget) &&
      /^https?:\/\//i.test(hrefAttr);
    if (opensBlank) {
      targetAnchor.setAttribute("target", "_self");
    }
    try {
      if (typeof el.click === "function") {
        // SVG/path/use 等非 HTMLElement 没有 .click()；改派发可冒泡 MouseEvent("click")，避免报 el.click is not a function
        el.click();
      } else {
        el.dispatchEvent(
          new MouseEvent("click", {
            ...init,
            button: 0,
            buttons: 0,
            detail: 1,
          }),
        );
      }
    } finally {
      // 默认动作在 dispatch 里已经决定了（同标签导航已发出），把属性还原，
      // 页面脚本之后读 a.target 还是原来的 _blank
      if (opensBlank) targetAnchor.setAttribute("target", rawTarget);
    }

    const waitMs = Math.min(5000, Math.max(0, Number(params.waitMs) || 0));
    if (waitMs > 0) {
      await sleep(waitMs);
    }

    const linkEl = el.closest?.("a[href]");
    const data = {
      clicked: params.target || `${params.x},${params.y}`,
      tag: el.tagName.toLowerCase(),
      label: getLabel(el),
      url: location.href,
      title: document.title || "",
    };
    if (linkEl && linkEl.href) {
      data.href = linkEl.href;
    }
    const checkTarget =
      el.tagName === "INPUT" && (el.type === "checkbox" || el.type === "radio")
        ? el
        : el.tagName === "LABEL"
          ? el.querySelector("input[type='checkbox'], input[type='radio']")
          : null;
    if (checkTarget) {
      await sleep(30);
      data.checked = Boolean(checkTarget.checked);
    }
    return { ok: true, data };
  }

  async function cmdDrag(params = {}) {
    const fast = isFastMode(params);
    const x1 = Number(params.x1);
    const y1 = Number(params.y1);
    const x2 = Number(params.x2);
    const y2 = Number(params.y2);
    if (![x1, y1, x2, y2].every(Number.isFinite)) {
      throw new Error("drag 需要有效坐标 x1, y1, x2, y2");
    }
    const hit = resolveElementAtPoint(x1, y1);
    if (!hit.el) {
      throw new Error(`起点坐标 (${x1}, ${y1}) 处没有元素`);
    }
    if (hit.el.tagName === "IFRAME" || hit.el.tagName === "FRAME") {
      const rect = hit.el.getBoundingClientRect();
      return {
        ok: false,
        crossOriginIframe: {
          src: hit.el.src || hit.el.getAttribute("src") || "",
          innerX1: hit.x - rect.left,
          innerY1: hit.y - rect.top,
          innerX2: x2 - rect.left,
          innerY2: y2 - rect.top,
          rect: {
            left: rect.left,
            top: rect.top,
            width: rect.width,
            height: rect.height,
          },
        },
      };
    }
    const el = hit.el;
    const sx = hit.x;
    const sy = hit.y;
    const dx = x2 - x1;
    const dy = y2 - y1;
    const ex = sx + dx;
    const ey = sy + dy;
    const doc = el.ownerDocument || document;
    const win = doc.defaultView || window;
    const baseInit = {
      bubbles: true,
      cancelable: true,
      view: win,
      pointerType: "mouse",
      isPrimary: true,
    };

    const dragSrc =
      el.closest?.('[draggable="true"]') || (el.draggable ? el : null);
    const useHtml5 = Boolean(dragSrc || params.html5);
    const dt =
      useHtml5 && typeof DataTransfer === "function"
        ? new DataTransfer()
        : null;

    const startInit = await movePointerHuman(el, win, sx, sy, fast);
    el.dispatchEvent(
      new PointerEvent("pointerdown", { ...startInit, button: 0, buttons: 1 }),
    );
    el.dispatchEvent(
      new MouseEvent("mousedown", { ...startInit, button: 0, buttons: 1 }),
    );
    if (useHtml5 && dt) {
      (dragSrc || el).dispatchEvent(
        new DragEvent("dragstart", {
          bubbles: true,
          cancelable: true,
          clientX: sx,
          clientY: sy,
          dataTransfer: dt,
        }),
      );
    }
    if (!fast) await sleep(randInt(35, 75));

    const steps = Math.max(
      4,
      Math.min(40, Number(params.steps) || (fast ? 8 : 16)),
    );
    let lastOver = null;
    for (let i = 1; i <= steps; i++) {
      const t = i / steps;
      // ease-out 缓动轨迹，更接近真实拖动
      const ease = 1 - Math.pow(1 - t, 2.2);
      const jitterY = !fast && i < steps ? randBetween(-1.5, 1.5) : 0;
      const cx = sx + (ex - sx) * ease;
      const cy = sy + (ey - sy) * ease + jitterY;
      const moveInit = {
        ...baseInit,
        clientX: cx,
        clientY: cy,
        button: 0,
        buttons: 1,
      };
      const over = doc.elementFromPoint(cx, cy) || el;
      el.dispatchEvent(new PointerEvent("pointermove", moveInit));
      win.dispatchEvent(new PointerEvent("pointermove", moveInit));
      over.dispatchEvent(new MouseEvent("mousemove", moveInit));
      win.dispatchEvent(new MouseEvent("mousemove", moveInit));
      if (useHtml5 && dt) {
        if (over !== lastOver) {
          if (lastOver) {
            lastOver.dispatchEvent(
              new DragEvent("dragleave", {
                bubbles: true,
                cancelable: true,
                clientX: cx,
                clientY: cy,
                dataTransfer: dt,
              }),
            );
          }
          over.dispatchEvent(
            new DragEvent("dragenter", {
              bubbles: true,
              cancelable: true,
              clientX: cx,
              clientY: cy,
              dataTransfer: dt,
            }),
          );
          lastOver = over;
        }
        over.dispatchEvent(
          new DragEvent("dragover", {
            bubbles: true,
            cancelable: true,
            clientX: cx,
            clientY: cy,
            dataTransfer: dt,
          }),
        );
      }
      lastPointer.x = cx;
      lastPointer.y = cy;
      await sleep(fast ? 6 : randInt(12, 24));
    }

    const endInit = {
      ...baseInit,
      clientX: ex,
      clientY: ey,
      button: 0,
      buttons: 0,
    };
    const endTarget = doc.elementFromPoint(ex, ey) || el;
    if (useHtml5 && dt) {
      endTarget.dispatchEvent(
        new DragEvent("dragover", {
          bubbles: true,
          cancelable: true,
          clientX: ex,
          clientY: ey,
          dataTransfer: dt,
        }),
      );
      endTarget.dispatchEvent(
        new DragEvent("drop", {
          bubbles: true,
          cancelable: true,
          clientX: ex,
          clientY: ey,
          dataTransfer: dt,
        }),
      );
      (dragSrc || el).dispatchEvent(
        new DragEvent("dragend", {
          bubbles: true,
          cancelable: true,
          clientX: ex,
          clientY: ey,
          dataTransfer: dt,
        }),
      );
    }
    el.dispatchEvent(new PointerEvent("pointerup", endInit));
    win.dispatchEvent(new PointerEvent("pointerup", endInit));
    endTarget.dispatchEvent(new MouseEvent("mouseup", endInit));
    win.dispatchEvent(new MouseEvent("mouseup", endInit));

    return {
      ok: true,
      data: {
        x1: Math.round(x1),
        y1: Math.round(y1),
        x2: Math.round(x2),
        y2: Math.round(y2),
        tag: el.tagName.toLowerCase(),
        label: getLabel(el),
        url: location.href,
        title: document.title || "",
      },
    };
  }

  function cmdFindElements(params = {}) {
    const selector = String(params.selector || "").trim();
    if (!selector) throw new Error("缺少 selector 参数");
    const limit = Math.max(1, Math.min(50, Number(params.limit) || 20));
    const matched = [];
    const seen = new Set();
    const visitRoot = (root, ox, oy) => {
      let list = [];
      try {
        list = Array.from(root.querySelectorAll(selector));
      } catch (err) {
        throw new Error(
          `无效 CSS 选择器「${selector}」：${err?.message || err}`,
        );
      }
      for (const el of list) {
        if (seen.has(el)) continue;
        seen.add(el);
        matched.push({ el, ox, oy });
      }
      const allNodes = root.querySelectorAll("*");
      for (const node of allNodes) {
        if (node.shadowRoot) visitRoot(node.shadowRoot, ox, oy);
        if (node.tagName === "IFRAME" || node.tagName === "FRAME") {
          try {
            const subDoc = node.contentDocument;
            if (subDoc) {
              const r = node.getBoundingClientRect();
              visitRoot(subDoc, ox + r.left, oy + r.top);
            }
          } catch {
            // 跨域 iframe 由 background.js 分发到子 frame 收集
          }
        }
      }
    };
    visitRoot(document, 0, 0);

    const items = matched.slice(0, limit).map(({ el, ox, oy }, i) => {
      const r = el.getBoundingClientRect();
      const st = getComputedStyle(el);
      const visible =
        st.display !== "none" &&
        st.visibility !== "hidden" &&
        r.width > 0 &&
        r.height > 0;
      const text = (
        el.innerText ||
        el.getAttribute("aria-label") ||
        el.getAttribute("placeholder") ||
        ""
      )
        .trim()
        .replace(/\s+/g, " ")
        .slice(0, 60);
      return {
        i,
        tag: el.tagName.toLowerCase(),
        text,
        x: Math.round(ox + r.left + r.width / 2),
        y: Math.round(oy + r.top + r.height / 2),
        w: Math.round(r.width),
        h: Math.round(r.height),
        visible,
      };
    });
    return { ok: true, data: { count: matched.length, items } };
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

    const chars = Array.from(text);
    const useHumanType =
      !fast && chars.length > 0 && chars.length <= HUMAN_TYPE_MAX_CHARS;

    if (!fast && useHumanType) {
      const rect = el.getBoundingClientRect();
      const { x, y } = pickHumanPoint(rect, false);
      const init = await movePointerHuman(el, win, x, y, false);
      el.dispatchEvent(
        new PointerEvent("pointerdown", { ...init, button: 0, buttons: 1 }),
      );
      el.dispatchEvent(
        new MouseEvent("mousedown", { ...init, button: 0, buttons: 1 }),
      );
      if (typeof el.focus === "function") el.focus();
      await sleep(randInt(35, 90));
      el.dispatchEvent(
        new PointerEvent("pointerup", { ...init, button: 0, buttons: 0 }),
      );
      el.dispatchEvent(
        new MouseEvent("mouseup", { ...init, button: 0, buttons: 0 }),
      );
      el.click();
      await sleep(randInt(40, 110));
    } else if (typeof el.focus === "function") {
      el.focus();
    }

    if (isInput) {
      if (useHumanType) {
        setNativeValue(el, "");
        let cur = "";
        for (const ch of chars) {
          const keyInit = { key: ch, bubbles: true, cancelable: true };
          el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
          cur += ch;
          setNativeValue(el, cur);
          el.dispatchEvent(
            new InputEvent("input", {
              bubbles: true,
              inputType: "insertText",
              data: ch,
            }),
          );
          el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
          const isPauseChar = ch === " " || /[.,，。!?！？\n]/.test(ch);
          const delay = isPauseChar ? randInt(55, 100) : randInt(18, 50);
          await sleep(delay);
        }
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } else {
        setNativeValue(el, text);
        el.dispatchEvent(
          new InputEvent("input", {
            bubbles: true,
            inputType: "insertReplacementText",
            data: text,
          }),
        );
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
          el.dispatchEvent(
            new InputEvent("input", {
              bubbles: true,
              inputType: "insertText",
              data: ch,
            }),
          );
          el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
          const delay = ch === " " ? randInt(55, 100) : randInt(18, 50);
          await sleep(delay);
        }
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } else {
        if (!doc.execCommand("insertText", false, text)) {
          el.innerText = text;
        }
        el.dispatchEvent(
          new InputEvent("input", {
            bubbles: true,
            inputType: "insertReplacementText",
            data: text,
          }),
        );
        el.dispatchEvent(new Event("change", { bubbles: true }));
      }
    }

    if (shouldSubmit) {
      if (!fast) await sleep(randInt(120, 260));
      const keyInit = {
        key: "Enter",
        code: "Enter",
        keyCode: 13,
        which: 13,
        bubbles: true,
        cancelable: true,
      };
      el.dispatchEvent(new KeyboardEvent("keydown", keyInit));
      el.dispatchEvent(new KeyboardEvent("keypress", keyInit));
      if (!fast) await sleep(randInt(35, 85));
      el.dispatchEvent(new KeyboardEvent("keyup", keyInit));
      if (el.form && typeof el.form.requestSubmit === "function") {
        el.form.requestSubmit();
      }
    }

    await sleep(20);
    const actual = isInput
      ? String(el.value ?? "")
      : String(el.innerText ?? "");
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
      throw new Error(
        `目标元素 <${el.tagName.toLowerCase()}> 不是 <select> 下拉框`,
      );
    }
    const want = String(params.value ?? "");
    const options = Array.from(el.options);
    const match =
      options.find((o) => o.value === want) ||
      options.find((o) => o.text.trim() === want) ||
      options.find((o) =>
        o.text.trim().toLowerCase().includes(want.toLowerCase()),
      );
    if (!match) {
      const available = options
        .slice(0, 15)
        .map((o) => `${o.value} (${o.text.trim()})`)
        .join(", ");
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
      keyCode:
        key === "Enter" ? 13 : key === "Escape" ? 27 : key === "Tab" ? 9 : 0,
      bubbles: true,
      cancelable: true,
    };
    targetEl.dispatchEvent(new KeyboardEvent("keydown", keyInit));
    targetEl.dispatchEvent(new KeyboardEvent("keypress", keyInit));
    if (!fast) await sleep(randInt(35, 90));
    targetEl.dispatchEvent(new KeyboardEvent("keyup", keyInit));

    if (
      key === "Enter" &&
      targetEl.form &&
      typeof targetEl.form.requestSubmit === "function"
    ) {
      targetEl.form.requestSubmit();
    }
    return { ok: true, data: { key } };
  }

  async function cmdScroll(params = {}) {
    const direction = String(params.direction || "down").toLowerCase();
    const fast = isFastMode(params);
    const baseAmount =
      Number(params.amount) || Math.round(window.innerHeight * 0.8);

    if (fast) {
      if (direction === "top") {
        window.scrollTo({ top: 0, behavior: "instant" });
      } else if (direction === "bottom") {
        window.scrollTo({
          top: document.documentElement.scrollHeight,
          behavior: "instant",
        });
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
        totalDelta = Math.max(
          0,
          document.documentElement.scrollHeight -
            window.innerHeight -
            window.scrollY,
        );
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
    const maxLen = Math.min(
      30000,
      Math.max(500, Number(params.maxLength) || 12000),
    );
    const parts = [];
    const state = { total: 0 };

    // 1. 优先采集可见弹窗/抽屉内容（React/Vue 弹窗 Portal 常渲染在 <main> 之外）
    const modals = getVisibleModals();
    for (const modal of modals) {
      const before = parts.length;
      collectText(modal, parts, state, maxLen);
      if (parts.length > before) {
        parts.splice(before, 0, "[弹窗内容]");
      }
    }

    // 2. 采集主内容区（跳过已采集过的弹窗节点，避免重复）
    const mainRoot =
      document.querySelector("main") ||
      document.querySelector('[role="main"]') ||
      document.body;
    collectText(mainRoot, parts, state, maxLen, modals);

    // 3. 若 <main> 文本过少，回退补扫 document.body 其余可见内容
    if (mainRoot !== document.body && state.total < 120) {
      collectText(document.body, parts, state, maxLen, [...modals, mainRoot]);
    }

    // 4. 追加同源 iframe / 开放 shadowRoot 中的文本
    for (const root of getDocRoots(document)) {
      if (root === document) continue;
      const body = root.body || root;
      collectText(body, parts, state, maxLen, modals);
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
    const maxLen = Math.min(
      500000,
      Math.max(1000, Number(params.maxLength) || 200000),
    );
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
    const timeoutMs = Math.min(
      120000,
      Math.max(500, Number(params.timeout) || 10000),
    );
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      for (const root of getDocRoots(document)) {
        const body = root.body || root;
        const txt = String(body.innerText || body.textContent || "");
        if (txt.includes(needle)) {
          return {
            ok: true,
            data: {
              text: needle,
              elapsedMs: Date.now() - start,
              url: location.href,
              title: document.title || "",
            },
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
    const wantHidden =
      String(params.state || "visible").toLowerCase() === "hidden";
    const timeoutMs = Math.min(
      120000,
      Math.max(500, Number(params.timeout) || 10000),
    );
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
    throw new Error(
      `等待选择器 "${selector}" (${wantHidden ? "隐藏" : "可见"}) 超时（${timeoutMs}ms）`,
    );
  }

  function findFileInput(target) {
    const raw = String(target || "").trim();
    if (!raw) {
      const first = queryFirstDeep('input[type="file"]');
      if (!first) throw new Error('当前页面找不到 input[type="file"]');
      return first;
    }
    const el = resolveElement(raw);
    if (
      el.tagName === "INPUT" &&
      String(el.type || "").toLowerCase() === "file"
    ) {
      return el;
    }
    if (el.tagName === "LABEL" && el.htmlFor) {
      const linked = el.ownerDocument?.getElementById(el.htmlFor);
      if (
        linked &&
        linked.tagName === "INPUT" &&
        String(linked.type || "").toLowerCase() === "file"
      ) {
        return linked;
      }
    }
    const inside = el.querySelector?.('input[type="file"]');
    if (inside) return inside;
    let cur = el.parentElement;
    for (let depth = 0; depth < 3 && cur; depth++) {
      const found = cur.querySelector?.('input[type="file"]');
      if (found) return found;
      cur = cur.parentElement;
    }
    throw new Error(
      `目标元素「${raw}」不是文件上传控件，周围也未找到 input[type="file"]`,
    );
  }

  function cmdUpload(params = {}) {
    const rawList =
      Array.isArray(params.files) && params.files.length > 0
        ? params.files
        : [
            {
              filename: params.filename,
              mimeType: params.mimeType,
              base64: params.base64,
            },
          ];
    const input = findFileInput(params.target);
    const dt = new DataTransfer();
    let totalSize = 0;
    const names = [];
    for (const item of rawList) {
      const filename = String(item?.filename || "file").trim() || "file";
      const mimeType = String(item?.mimeType || "application/octet-stream");
      const b64 = String(item?.base64 || "");
      if (!b64) throw new Error(`文件「${filename}」缺少内容`);
      const binStr = atob(b64);
      const bytes = new Uint8Array(binStr.length);
      for (let i = 0; i < binStr.length; i++) {
        bytes[i] = binStr.charCodeAt(i);
      }
      totalSize += bytes.length;
      names.push(filename);
      dt.items.add(
        new File([bytes], filename, {
          type: mimeType,
          lastModified: Date.now(),
        }),
      );
    }
    input.files = dt.files;
    input.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    input.dispatchEvent(new Event("change", { bubbles: true, composed: true }));
    return {
      ok: true,
      data: {
        target: params.target || 'input[type="file"]',
        filename: names[0] || "file",
        filenames: names,
        size: totalSize,
        filesCount: input.files?.length || 0,
      },
    };
  }

  const onDomCommand = (msg, _sender, sendResponse) => {
    if (!msg || msg.type !== "AAB_DOM_COMMAND") return false;
    (async () => {
      switch (msg.action) {
        case "snapshot":
          return cmdSnapshot(msg.params);
        case "click":
          return await cmdClick(msg.params);
        case "drag":
          return await cmdDrag(msg.params);
        case "find_elements":
          return cmdFindElements(msg.params);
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
        case "upload":
          return cmdUpload(msg.params);
        default:
          return { ok: false, error: `未知页面动作：${msg.action}` };
      }
    })()
      .then((res) => sendResponse(res))
      .catch((err) =>
        sendResponse({ ok: false, error: err?.message || String(err) }),
      );
    return true;
  };
  chrome.runtime.onMessage.addListener(onDomCommand);
  window.__AAB_CONTENT_CLEANUP__ = () => {
    chrome.runtime.onMessage.removeListener(onDomCommand);
  };
})();
