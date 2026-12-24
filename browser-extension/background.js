/**
 * Android Agent Browser — MV3 Service Worker（0 CDP）
 *
 * 直连本机 agent-core 的内置 WebSocket Bridge（默认 127.0.0.1:8787/api/browser/ws），
 * 接收 Rust 侧下发的命令并通过 Chrome Extension API 执行，与外部 ai-browser-pilot 完全隔离。
 *
 * 专属工作标签（支持多 Agent session 隔离）：未显式传 tabId 时，每个 `session`
 * （默认 `"default"`）各自维护一只独立的后台工作标签，既不覆盖用户正在浏览的页面，
 * 也避免多个外部 Agent 并发操作时互相抢标签。
 */

const EXT_VERSION = chrome.runtime.getManifest?.()?.version || "1.10.0";
const BAKED_BUILD_HASH = "__AAB_BUILD_HASH__";
const DEFAULT_WS_URL = "ws" + "://127.0.0.1:8787/api/browser/ws";
const DEFAULT_SESSION = "default";
const KEEPALIVE_ALARM = "aab_keepalive";
const MAX_LOGS = 40;
const INTERACTIVE_ACTIONS = new Set([
  "click",
  "hover",
  "fill",
  "select",
  "press",
  "scroll",
  "back",
  "forward",
]);

let ws = null;
let connected = false;
let wsUrl = DEFAULT_WS_URL;
let authToken = "";
let buildHash = "";
let reconnectTimer = null;
let reconnectAttempt = 0;
let heartbeatTimer = null;
const MAX_TABS_PER_SESSION = 8;
const IDLE_TAB_TTL_MS = 30 * 60 * 1000;
const CLEANUP_ALARM = "aab_tab_cleanup";
// Map<string, number>: sessionId -> 当前工作 Chrome tabId
const sessionTabs = new Map();
// Map<number, { session: string, lastUsedAt: number }>: 归属 Agent 的全部标签页（绝不碰用户手开标签）
const ownedTabs = new Map();
// Map<number, { loadedAt: number, lastActionAt: number }>: 按标签页节流，避免机械连发
const tabPacing = new Map();
let logs = [];

// ---------------------------------------------------------------------------
// 配置与日志
// ---------------------------------------------------------------------------

async function loadConfig() {
  const saved = await chrome.storage.local.get(["aab_ws_url", "aab_token"]);
  if (typeof saved.aab_ws_url === "string" && saved.aab_ws_url.trim()) {
    wsUrl = saved.aab_ws_url.trim();
  }
  if (typeof saved.aab_token === "string") {
    authToken = saved.aab_token.trim();
  }
  if (BAKED_BUILD_HASH && !BAKED_BUILD_HASH.startsWith("__AAB_")) {
    buildHash = BAKED_BUILD_HASH;
  } else {
    try {
      const resp = await fetch(chrome.runtime.getURL("build_info.json"));
      if (resp.ok) {
        const info = await resp.json();
        if (typeof info?.hash === "string") {
          buildHash = info.hash.trim();
        }
      }
    } catch {
      // 直接加载源码目录时可能没有 build_info.json，忽略即可
    }
  }
  await restoreTabRegistry();
}

async function handleAutoReload(expectedHash) {
  const targetHash =
    typeof expectedHash === "string" ? expectedHash.trim() : "";
  try {
    const saved = await chrome.storage.local.get([
      "aab_last_reload_at",
      "aab_last_reload_hash",
    ]);
    const lastAt = Number(saved.aab_last_reload_at || 0);
    const lastHash = String(saved.aab_last_reload_hash || "");
    if (lastHash === targetHash && Date.now() - lastAt < 30000) {
      addLog("info", "update", "刚刚已重载过，跳过重复重载");
      return;
    }
    await chrome.storage.local.set({
      aab_last_reload_at: Date.now(),
      aab_last_reload_hash: targetHash,
    });
  } catch {}
  addLog("info", "update", "检测到新版本扩展，自动重载中…");
  try {
    if (ws) {
      ws.onclose = null;
      ws.onerror = null;
      ws.close();
      ws = null;
    }
  } catch {}
  chrome.runtime.reload();
}

function addLog(level, action, detail) {
  const entry = {
    time: new Date().toLocaleTimeString("zh-CN", { hour12: false }),
    level,
    action,
    detail: String(detail || "").slice(0, 160),
  };
  logs.unshift(entry);
  if (logs.length > MAX_LOGS) logs.length = MAX_LOGS;
  broadcastUiState();
}

function updateBadge() {
  if (connected) {
    chrome.action.setBadgeText({ text: "ON" }).catch(() => {});
    chrome.action.setBadgeBackgroundColor({ color: "#16a34a" }).catch(() => {});
  } else {
    chrome.action.setBadgeText({ text: "OFF" }).catch(() => {});
    chrome.action.setBadgeBackgroundColor({ color: "#6b7280" }).catch(() => {});
  }
}

function getUiState() {
  return {
    connected,
    wsUrl,
    authToken,
    version: EXT_VERSION,
    sessions: Object.fromEntries(sessionTabs),
    logs,
  };
}

function broadcastUiState() {
  chrome.runtime
    .sendMessage({ type: "AAB_STATE", state: getUiState() })
    .catch(() => {});
}

// ---------------------------------------------------------------------------
// WebSocket 连接与保活
// ---------------------------------------------------------------------------

function buildConnectUrl() {
  if (!authToken) return wsUrl;
  const sep = wsUrl.includes("?") ? "&" : "?";
  return `${wsUrl}${sep}token=${encodeURIComponent(authToken)}`;
}

function sendJson(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(obj));
  }
}

function startHeartbeat() {
  stopHeartbeat();
  heartbeatTimer = setInterval(() => {
    if (ws && ws.readyState === WebSocket.OPEN) {
      sendJson({ type: "ping" });
    }
  }, 20000);
}

function stopHeartbeat() {
  if (heartbeatTimer) {
    clearInterval(heartbeatTimer);
    heartbeatTimer = null;
  }
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  const delay = Math.min(15000, 1000 * Math.pow(1.6, reconnectAttempt));
  reconnectAttempt = Math.min(reconnectAttempt + 1, 8);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectWs();
  }, delay);
}

function connectWs(force = false) {
  if (ws) {
    if (
      !force &&
      (ws.readyState === WebSocket.OPEN ||
        ws.readyState === WebSocket.CONNECTING)
    ) {
      return;
    }
    try {
      ws.onclose = null;
      ws.onerror = null;
      ws.close();
    } catch {}
    ws = null;
  }

  let target;
  try {
    target = buildConnectUrl();
  } catch (e) {
    addLog("error", "connect", `地址无效：${e.message}`);
    return;
  }

  try {
    ws = new WebSocket(target);
  } catch (e) {
    addLog("error", "connect", `建立连接失败：${e.message}`);
    scheduleReconnect();
    return;
  }

  ws.onopen = () => {
    connected = true;
    reconnectAttempt = 0;
    updateBadge();
    startHeartbeat();
    sendJson({ type: "hello", version: EXT_VERSION, hash: buildHash });
    addLog("success", "connect", `已连上 ${wsUrl}`);
  };

  ws.onmessage = async (event) => {
    let msg;
    try {
      msg = JSON.parse(String(event.data || ""));
    } catch {
      return;
    }
    if (msg.type === "pong" || msg.type === "hello_ack") return;
    if (msg.type === "reload") {
      await handleAutoReload(msg.hash);
      return;
    }
    if (msg.type === "command" && msg.id && msg.action) {
      await handleBridgeCommand(msg.id, msg.action, msg.params || {});
    }
  };

  ws.onerror = () => {
    // onclose 会紧接着触发重连
  };

  ws.onclose = () => {
    const wasConnected = connected;
    connected = false;
    ws = null;
    stopHeartbeat();
    updateBadge();
    if (wasConnected) {
      addLog("warn", "disconnect", "与 agent-core 断开，等待重连…");
    } else {
      broadcastUiState();
    }
    scheduleReconnect();
  };
}

// ---------------------------------------------------------------------------
// 专属工作标签与内容脚本辅助
// ---------------------------------------------------------------------------

function normalizeSession(session) {
  if (typeof session !== "string") return DEFAULT_SESSION;
  const trimmed = session.trim();
  return trimmed || DEFAULT_SESSION;
}

function sessionTag(session) {
  return session === DEFAULT_SESSION ? "" : `[s:${session}] `;
}

const TAB_REGISTRY_KEY = "aab_tab_registry";
const windowCaptureLocks = new Map();

function tabStorageArea() {
  return chrome.storage?.session || chrome.storage?.local;
}

function persistTabRegistry() {
  const area = tabStorageArea();
  if (!area) return;
  const payload = {
    sessionTabs: Object.fromEntries(sessionTabs),
    ownedTabs: Object.fromEntries(ownedTabs),
  };
  area.set({ [TAB_REGISTRY_KEY]: payload }).catch(() => {});
}

async function restoreTabRegistry() {
  const area = tabStorageArea();
  if (!area) return;
  try {
    const saved = await area.get([TAB_REGISTRY_KEY]);
    const reg = saved?.[TAB_REGISTRY_KEY];
    if (!reg || typeof reg !== "object") return;
    const allTabs = await chrome.tabs.query({});
    const alive = new Set(allTabs.map((t) => t.id));
    if (reg.ownedTabs && typeof reg.ownedTabs === "object") {
      for (const [rawId, rec] of Object.entries(reg.ownedTabs)) {
        const tid = Number(rawId);
        if (
          Number.isFinite(tid) &&
          alive.has(tid) &&
          rec &&
          typeof rec.session === "string"
        ) {
          ownedTabs.set(tid, {
            session: normalizeSession(rec.session),
            lastUsedAt: Number(rec.lastUsedAt) || Date.now(),
          });
        }
      }
    }
    if (reg.sessionTabs && typeof reg.sessionTabs === "object") {
      for (const [sid, rawId] of Object.entries(reg.sessionTabs)) {
        const tid = Number(rawId);
        const normSid = normalizeSession(sid);
        if (
          Number.isFinite(tid) &&
          alive.has(tid) &&
          ownedTabs.get(tid)?.session === normSid
        ) {
          sessionTabs.set(normSid, tid);
        }
      }
    }
    persistTabRegistry();
  } catch {
    // ignore restore errors
  }
}

async function withWindowCaptureLock(windowId, fn) {
  const key = Number.isFinite(windowId) ? windowId : -1;
  const prev = windowCaptureLocks.get(key) || Promise.resolve();
  let release;
  const next = new Promise((r) => {
    release = r;
  });
  const chained = prev.then(() => next);
  windowCaptureLocks.set(key, chained);
  await prev;
  try {
    return await fn();
  } finally {
    release();
    if (windowCaptureLocks.get(key) === chained) {
      windowCaptureLocks.delete(key);
    }
  }
}

function forgetTab(tabId) {
  const hadOwned = ownedTabs.delete(tabId);
  let changed = hadOwned;
  for (const [sid, tid] of sessionTabs.entries()) {
    if (tid === tabId) {
      sessionTabs.delete(sid);
      changed = true;
    }
  }
  if (changed) persistTabRegistry();
  return changed;
}

function touchOwnedTab(tabId) {
  const rec = ownedTabs.get(tabId);
  if (rec) rec.lastUsedAt = Date.now();
}

function assertTabOwnedBySession(tabId, session) {
  const rec = ownedTabs.get(tabId);
  if (!rec) {
    throw new Error(
      `标签 [${tabId}] 不属于当前会话（不可操作用户或其他未登记的标签页，请先用 navigate 或 new_tab 打开自己的标签）`,
    );
  }
  if (rec.session !== session) {
    throw new Error(
      `标签 [${tabId}] 属于其他会话，当前会话无权操作（请用 list_tabs 查看本会话自己的标签页）`,
    );
  }
}

async function promoteNextSessionTab(session) {
  const candidates = [];
  for (const [tid, rec] of ownedTabs.entries()) {
    if (rec.session === session) {
      candidates.push({ tid, lastUsedAt: rec.lastUsedAt });
    }
  }
  candidates.sort((a, b) => b.lastUsedAt - a.lastUsedAt);
  for (const item of candidates) {
    try {
      const tab = await chrome.tabs.get(item.tid);
      if (tab) {
        sessionTabs.set(session, tab.id);
        persistTabRegistry();
        return tab;
      }
    } catch {
      forgetTab(item.tid);
    }
  }
  return null;
}

async function enforceSessionTabLimit(session, keepTabId) {
  const list = [];
  for (const [tid, rec] of ownedTabs.entries()) {
    if (rec.session === session) {
      list.push({ tid, lastUsedAt: rec.lastUsedAt });
    }
  }
  if (list.length <= MAX_TABS_PER_SESSION) return;
  list.sort((a, b) => a.lastUsedAt - b.lastUsedAt);
  let excess = list.length - MAX_TABS_PER_SESSION;
  for (const item of list) {
    if (excess <= 0) break;
    if (item.tid === keepTabId) continue;
    ownedTabs.delete(item.tid);
    tabPacing.delete(item.tid);
    forgetTab(item.tid);
    await chrome.tabs.remove(item.tid).catch(() => {});
    addLog(
      "info",
      "tab_gc",
      `${sessionTag(session)}超出单会话上限(${MAX_TABS_PER_SESSION})，自动关闭最旧标签 [${item.tid}]`,
    );
    excess--;
  }
  persistTabRegistry();
  broadcastUiState();
}

async function claimTab(tabId, session) {
  ownedTabs.set(tabId, { session, lastUsedAt: Date.now() });
  persistTabRegistry();
  await enforceSessionTabLimit(session, tabId);
}

async function reapIdleTabs() {
  const now = Date.now();
  const stale = [];
  for (const [tid, rec] of ownedTabs.entries()) {
    if (now - rec.lastUsedAt > IDLE_TAB_TTL_MS) {
      stale.push({ tid, session: rec.session });
    }
  }
  for (const item of stale) {
    ownedTabs.delete(item.tid);
    tabPacing.delete(item.tid);
    forgetTab(item.tid);
    await chrome.tabs.remove(item.tid).catch(() => {});
    addLog(
      "info",
      "tab_gc",
      `${sessionTag(item.session)}空闲超 30 分钟，自动关闭标签 [${item.tid}]`,
    );
  }
  if (stale.length > 0) {
    persistTabRegistry();
    broadcastUiState();
  }
}

chrome.tabs.onCreated.addListener((tab) => {
  if (!tab?.id || !tab.openerTabId) return;
  const parent = ownedTabs.get(tab.openerTabId);
  if (parent) {
    // target="_blank" 等由 Agent 标签弹出的新页，自动归入同 session 管理并受上限约束
    void claimTab(tab.id, parent.session);
  }
});

chrome.tabs.onRemoved.addListener((tabId) => {
  tabPacing.delete(tabId);
  if (forgetTab(tabId)) {
    broadcastUiState();
  }
});

function isLocalUrl(url) {
  if (!url) return false;
  try {
    const u = new URL(url);
    if (u.protocol === "file:") return true;
    const h = u.hostname || "";
    return (
      h === "localhost" ||
      h === "127.0.0.1" ||
      h === "::1" ||
      h === "[::1]" ||
      h.endsWith(".localhost")
    );
  } catch {
    return false;
  }
}

function markTabLoaded(tabId) {
  const rec = tabPacing.get(tabId) || { loadedAt: 0, lastActionAt: 0 };
  rec.loadedAt = Date.now();
  tabPacing.set(tabId, rec);
}

async function applyHumanPacing(tab, action, params) {
  if (!INTERACTIVE_ACTIONS.has(action)) return;
  if (params && params.fast === true) return;
  if (isLocalUrl(tab?.url)) return;
  const now = Date.now();
  const rec = tabPacing.get(tab.id) || { loadedAt: 0, lastActionAt: 0 };
  let waitMs = 0;
  if (rec.loadedAt > 0) {
    const minAfterLoad = 350 + Math.floor(Math.random() * 450);
    waitMs = Math.max(waitMs, minAfterLoad - (now - rec.loadedAt));
  }
  if (rec.lastActionAt > 0) {
    const minBetween = 200 + Math.floor(Math.random() * 350);
    waitMs = Math.max(waitMs, minBetween - (now - rec.lastActionAt));
  }
  if (waitMs > 0) {
    await new Promise((r) => setTimeout(r, waitMs));
  }
  rec.lastActionAt = Date.now();
  tabPacing.set(tab.id, rec);
}

async function getSessionTabIfAlive(session) {
  const tid = sessionTabs.get(session);
  if (tid === undefined) return null;
  if (ownedTabs.get(tid)?.session !== session) {
    sessionTabs.delete(session);
    persistTabRegistry();
    return null;
  }
  try {
    return await chrome.tabs.get(tid);
  } catch {
    forgetTab(tid);
    return null;
  }
}

async function resolveTargetTab(
  tabId,
  session,
  { createIfMissing = false, url = "about:blank" } = {},
) {
  // 1. 显式指定了 tabId：严格校验归属当前 session，禁止跨会话或碰用户标签
  if (tabId !== undefined && tabId !== null) {
    const id = Number(tabId);
    if (!Number.isFinite(id)) throw new Error("无效的 tabId");
    assertTabOwnedBySession(id, session);
    try {
      return await chrome.tabs.get(id);
    } catch {
      forgetTab(id);
      throw new Error(`标签 [${id}] 已关闭`);
    }
  }
  // 2. 优先复用该 session 当前工作标签，若已关闭则自动切到该 session 的下一个存活标签
  const existing =
    (await getSessionTabIfAlive(session)) ||
    (await promoteNextSessionTab(session));
  if (existing) return existing;

  // 3. navigate 等需要新开页面的动作：后台创建该 session 专属标签，不覆盖用户正在看的网页
  if (createIfMissing) {
    const created = await chrome.tabs.create({ url, active: false });
    sessionTabs.set(session, created.id);
    await claimTab(created.id, session);
    broadcastUiState();
    return created;
  }

  // 4. 严格隔离：本会话还没有专属标签时，绝不回退到用户或其他 Agent 的活动标签
  throw new Error(
    "当前会话还没有打开任何标签页，请先用 navigate <url> 或 new_tab 打开页面",
  );
}

function waitForTabComplete(tabId, timeoutMs = 15000) {
  return new Promise((resolve) => {
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      chrome.tabs.onUpdated.removeListener(onUpdated);
      resolve();
    };
    const onUpdated = (id, info) => {
      if (id === tabId && info.status === "complete") {
        finish();
      }
    };
    chrome.tabs.onUpdated.addListener(onUpdated);
    const timer = setTimeout(finish, timeoutMs);
    chrome.tabs
      .get(tabId)
      .then((t) => {
        if (t && t.status === "complete") finish();
      })
      .catch(finish);
  });
}

function parseFrameTarget(target) {
  if (typeof target === "string") {
    const m = /^@?f(\d+)e(\d+)$/i.exec(target.trim());
    if (m) {
      return { frameId: Number(m[1]), innerTarget: `@e${m[2]}` };
    }
  }
  return { frameId: 0, innerTarget: target };
}

async function sendToContentScript(tabId, payload, frameId = 0) {
  try {
    return await chrome.tabs.sendMessage(tabId, payload, { frameId });
  } catch {
    // 已打开的旧标签或跨域 iframe 可能尚未注入 content.js，自动补注一次
    await chrome.scripting.executeScript({
      target: { tabId, frameIds: [frameId] },
      files: ["content.js"],
    });
    return await chrome.tabs.sendMessage(tabId, payload, { frameId });
  }
}

async function listChildFrames(tabId) {
  try {
    const res = await chrome.scripting.executeScript({
      target: { tabId, allFrames: true },
      func: () => location.href,
    });
    return (res || [])
      .filter(
        (r) =>
          r &&
          r.frameId &&
          r.frameId !== 0 &&
          typeof r.result === "string" &&
          /^https?:\/\//i.test(r.result),
      )
      .slice(0, 12)
      .map((r) => ({ frameId: r.frameId, url: r.result }));
  } catch {
    return [];
  }
}

function normUrlNoHash(u) {
  try {
    const p = new URL(u);
    p.hash = "";
    return p.toString().replace(/\/+$/, "");
  } catch {
    return String(u || "")
      .replace(/#.*$/, "")
      .replace(/\/+$/, "");
  }
}

function urlOrigin(u) {
  try {
    return new URL(u).origin;
  } catch {
    return "";
  }
}

async function matchChildFrame(tabId, src, excludeFrameId = -1) {
  const children = (await listChildFrames(tabId)).filter(
    (f) => f.frameId !== excludeFrameId,
  );
  if (children.length === 0) return null;
  if (src) {
    const exact = children.find((f) => f.url === src);
    if (exact) return exact;
    const norm = normUrlNoHash(src);
    const byNorm = children.find((f) => normUrlNoHash(f.url) === norm);
    if (byNorm) return byNorm;
    const orig = urlOrigin(src);
    if (orig) {
      const byOrig = children.find((f) => urlOrigin(f.url) === orig);
      if (byOrig) return byOrig;
    }
  }
  return children.length === 1 ? children[0] : null;
}

async function listTopIframeOffsets(tabId) {
  try {
    const res = await chrome.scripting.executeScript({
      target: { tabId, frameIds: [0] },
      func: () =>
        Array.from(document.querySelectorAll("iframe, frame")).map((el) => {
          const r = el.getBoundingClientRect();
          return {
            src: el.src || el.getAttribute("src") || "",
            left: r.left,
            top: r.top,
          };
        }),
    });
    return Array.isArray(res?.[0]?.result) ? res[0].result : [];
  } catch {
    return [];
  }
}

function httpBaseFromWsUrl(u) {
  return String(u || "ws://127.0.0.1:8787/api/browser/ws")
    .replace(/^wss:/i, "https:")
    .replace(/^ws:/i, "http:")
    .replace(/\/api\/browser\/ws.*$/i, "");
}

function bytesToBase64(bytes) {
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

async function compressDataUrl(dataUrl, quality, targetW = 0, targetH = 0) {
  if (!quality && !(targetW > 0 && targetH > 0)) {
    return {
      mimeType: "image/png",
      dataUrl,
      width: 0,
      height: 0,
      scaled: false,
    };
  }
  try {
    const resp = await fetch(dataUrl);
    const blob = await resp.blob();
    const bitmap = await createImageBitmap(blob);
    const shouldScale =
      targetW > 0 &&
      targetH > 0 &&
      (Math.abs(bitmap.width - targetW) > 2 ||
        Math.abs(bitmap.height - targetH) > 2);
    const outW = shouldScale ? Math.round(targetW) : bitmap.width;
    const outH = shouldScale ? Math.round(targetH) : bitmap.height;
    const canvas = new OffscreenCanvas(outW, outH);
    const ctx = canvas.getContext("2d");
    ctx.drawImage(bitmap, 0, 0, outW, outH);
    bitmap.close();
    const outBlob = await canvas.convertToBlob({
      type: "image/jpeg",
      quality: Math.max(0.1, Math.min(1, Number(quality || 85) / 100)),
    });
    const buf = await outBlob.arrayBuffer();
    const bytes = new Uint8Array(buf);
    let binary = "";
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
    }
    return {
      mimeType: "image/jpeg",
      dataUrl: `data:image/jpeg;base64,${btoa(binary)}`,
      width: outW,
      height: outH,
      scaled: shouldScale,
    };
  } catch {
    return {
      mimeType: "image/png",
      dataUrl,
      width: 0,
      height: 0,
      scaled: false,
    };
  }
}

const recentPopupOpens = new Map();

async function openBlockedPopupTab(sourceTabId, rawUrl) {
  const url = typeof rawUrl === "string" ? rawUrl.trim() : "";
  if (!/^https?:\/\//i.test(url)) return null;
  const owner = ownedTabs.get(sourceTabId);
  if (!owner) return null;
  const now = Date.now();
  for (const [k, rec] of recentPopupOpens.entries()) {
    if (now - rec.at > 4000) recentPopupOpens.delete(k);
  }
  const dedupKey = `${sourceTabId}:${url}`;
  const existing = recentPopupOpens.get(dedupKey);
  if (existing) return existing.tab;
  // 占位防并发重复创建（polling 与 postMessage 可能几乎同时触发）
  const pending = { id: 0, url, via: "window.open" };
  recentPopupOpens.set(dedupKey, { at: now, tab: pending });
  try {
    const created = await chrome.tabs.create({
      url,
      active: false,
      openerTabId: sourceTabId,
    });
    await claimTab(created.id, owner.session);
    broadcastUiState();
    const opened = { id: created.id, url, via: "window.open" };
    recentPopupOpens.set(dedupKey, { at: Date.now(), tab: opened });
    addLog(
      "info",
      "popup",
      `${sessionTag(owner.session)}接管被拦 window.open → 新标签 [${created.id}] ${url}`,
    );
    return opened;
  } catch {
    recentPopupOpens.delete(dedupKey);
    return null;
  }
}

async function armMainWorldWindowOpenHook(tabId, frameId = 0) {
  try {
    await chrome.scripting.executeScript({
      target: { tabId, frameIds: [frameId] },
      world: "MAIN",
      func: () => {
        window.__AAB_CLICK_AT__ = Date.now();
        window.__AAB_BLOCKED_OPENS__ = [];
        if (window.__AAB_WIN_OPEN_HOOKED__ === 2) return;
        window.__AAB_WIN_OPEN_HOOKED__ = 2;
        const origOpen = window.__AAB_ORIG_OPEN__ || window.open;
        window.__AAB_ORIG_OPEN__ = origOpen;
        window.open = function (...args) {
          const ret = origOpen.apply(this, args);
          if (!ret && Date.now() - (window.__AAB_CLICK_AT__ || 0) < 10000) {
            const raw =
              args[0] !== undefined && args[0] !== null
                ? String(args[0]).trim()
                : "";
            if (raw && raw !== "about:blank") {
              let resolved = raw;
              try {
                resolved = new URL(raw, location.href).href;
              } catch {}
              const item = {
                url: resolved,
                target: String(args[1] || ""),
                at: Date.now(),
              };
              window.__AAB_BLOCKED_OPENS__ = window.__AAB_BLOCKED_OPENS__ || [];
              window.__AAB_BLOCKED_OPENS__.push(item);
              try {
                window.postMessage(
                  {
                    __aabBlockedOpen: true,
                    url: resolved,
                    target: item.target,
                  },
                  "*",
                );
              } catch {}
            }
          }
          return ret;
        };
      },
    });
  } catch {
    // ignore restricted pages
  }
}

async function drainMainWorldBlockedOpens(tabId, frameId = 0) {
  try {
    const res = await chrome.scripting.executeScript({
      target: { tabId, frameIds: [frameId] },
      world: "MAIN",
      func: () => {
        const list = Array.isArray(window.__AAB_BLOCKED_OPENS__)
          ? window.__AAB_BLOCKED_OPENS__.slice()
          : [];
        window.__AAB_BLOCKED_OPENS__ = [];
        return list;
      },
    });
    return Array.isArray(res?.[0]?.result) ? res[0].result : [];
  } catch {
    return [];
  }
}

async function execMainWorldDrag(tabId, frameId, params) {
  const res = await chrome.scripting.executeScript({
    target: { tabId, frameIds: [frameId] },
    world: "MAIN",
    func: async (p) => {
      // 后台标签页里 Chrome 会把 setTimeout 限流到 >=1000ms，改用 MessageChannel 派发无节流宏任务
      const yieldTick = (ms) => {
        if (!document.hidden && ms > 0)
          return new Promise((r) => setTimeout(r, ms));
        return new Promise((r) => {
          const ch = new MessageChannel();
          ch.port1.onmessage = () => r();
          ch.port2.postMessage(0);
        });
      };
      const deepElementFromPoint = (rootDoc, x, y) => {
        let doc = rootDoc;
        let cx = x;
        let cy = y;
        let el = doc.elementFromPoint(cx, cy);
        for (
          let d = 0;
          d < 3 && el && (el.tagName === "IFRAME" || el.tagName === "FRAME");
          d++
        ) {
          try {
            const innerDoc = el.contentDocument;
            if (!innerDoc) break;
            const r = el.getBoundingClientRect();
            cx -= r.left;
            cy -= r.top;
            const inner = innerDoc.elementFromPoint(cx, cy);
            if (!inner) break;
            doc = innerDoc;
            el = inner;
          } catch {
            break;
          }
        }
        return { el, doc, win: doc.defaultView || window, x: cx, y: cy };
      };

      const x1 = Number(p.x1);
      const y1 = Number(p.y1);
      const x2 = Number(p.x2);
      const y2 = Number(p.y2);
      if (![x1, y1, x2, y2].every(Number.isFinite)) {
        return { ok: false, error: "drag 需要有效坐标 x1, y1, x2, y2" };
      }
      const startHit = deepElementFromPoint(document, x1, y1);
      const el = startHit.el;
      if (!el)
        return { ok: false, error: `起点坐标 (${x1}, ${y1}) 处没有元素` };
      if (el.tagName === "IFRAME" || el.tagName === "FRAME") {
        const rect = el.getBoundingClientRect();
        return {
          ok: false,
          crossOriginIframe: {
            src: el.src || el.getAttribute("src") || "",
            innerX1: startHit.x - rect.left,
            innerY1: startHit.y - rect.top,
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

      const sx = startHit.x;
      const sy = startHit.y;
      const startWin = startHit.win;
      const mkMouse = (win, type, x, y, btn, btns) =>
        new MouseEvent(type, {
          bubbles: true,
          cancelable: true,
          composed: true,
          view: win,
          clientX: x,
          clientY: y,
          screenX: x,
          screenY: y,
          button: btn,
          buttons: btns,
        });
      const mkPtr = (win, type, x, y, btn, btns) =>
        new PointerEvent(type, {
          bubbles: true,
          cancelable: true,
          composed: true,
          view: win,
          pointerType: "mouse",
          isPrimary: true,
          clientX: x,
          clientY: y,
          screenX: x,
          screenY: y,
          button: btn,
          buttons: btns,
        });
      const mkDrag = (win, type, x, y, dt) =>
        new DragEvent(type, {
          bubbles: true,
          cancelable: true,
          composed: true,
          view: win,
          clientX: x,
          clientY: y,
          screenX: x,
          screenY: y,
          dataTransfer: dt,
        });

      const dragSrc =
        el.closest?.(
          '[draggable="true"], [data-rbd-draggable-id], [data-draggable]',
        ) || (el.draggable ? el : null);
      const isHtml5 = Boolean(dragSrc && typeof DataTransfer === "function");

      el.dispatchEvent(mkPtr(startWin, "pointerover", sx, sy, 0, 0));
      el.dispatchEvent(mkMouse(startWin, "mouseover", sx, sy, 0, 0));
      el.dispatchEvent(mkPtr(startWin, "pointerdown", sx, sy, 0, 1));
      el.dispatchEvent(mkMouse(startWin, "mousedown", sx, sy, 0, 1));
      await yieldTick(20);

      const steps = Math.max(6, Math.min(40, Number(p.steps) || 12));
      let endHit = startHit;

      if (isHtml5) {
        const dt = new DataTransfer();
        try {
          dt.effectAllowed = "all";
        } catch {}
        dragSrc.dispatchEvent(mkDrag(startWin, "dragstart", sx, sy, dt));
        await yieldTick(25);

        let lastOver = null;
        for (let i = 1; i <= steps; i++) {
          const t = i / steps;
          const ease = 1 - Math.pow(1 - t, 2.2);
          const gx = x1 + (x2 - x1) * ease;
          const gy = y1 + (y2 - y1) * ease;
          const hit = deepElementFromPoint(document, gx, gy);
          const over = hit.el || el;
          dragSrc.dispatchEvent(mkDrag(startWin, "drag", hit.x, hit.y, dt));
          if (over !== lastOver) {
            if (lastOver)
              lastOver.dispatchEvent(
                mkDrag(hit.win, "dragleave", hit.x, hit.y, dt),
              );
            over.dispatchEvent(mkDrag(hit.win, "dragenter", hit.x, hit.y, dt));
            lastOver = over;
          }
          over.dispatchEvent(mkDrag(hit.win, "dragover", hit.x, hit.y, dt));
          await yieldTick(14);
        }

        endHit = deepElementFromPoint(document, x2, y2);
        const endTarget = endHit.el || el;
        if (endTarget !== lastOver) {
          if (lastOver)
            lastOver.dispatchEvent(
              mkDrag(endHit.win, "dragleave", endHit.x, endHit.y, dt),
            );
          endTarget.dispatchEvent(
            mkDrag(endHit.win, "dragenter", endHit.x, endHit.y, dt),
          );
        }
        endTarget.dispatchEvent(
          mkDrag(endHit.win, "dragover", endHit.x, endHit.y, dt),
        );
        endTarget.dispatchEvent(
          mkDrag(endHit.win, "drop", endHit.x, endHit.y, dt),
        );
        dragSrc.dispatchEvent(
          mkDrag(startWin, "dragend", endHit.x, endHit.y, dt),
        );
      } else {
        for (let i = 1; i <= steps; i++) {
          const t = i / steps;
          const ease = 1 - Math.pow(1 - t, 2.2);
          const gx = x1 + (x2 - x1) * ease;
          const gy = y1 + (y2 - y1) * ease;
          const hit = deepElementFromPoint(document, gx, gy);
          const over = hit.el || el;
          el.dispatchEvent(mkPtr(startWin, "pointermove", hit.x, hit.y, 0, 1));
          startWin.dispatchEvent(
            mkPtr(startWin, "pointermove", hit.x, hit.y, 0, 1),
          );
          over.dispatchEvent(mkMouse(hit.win, "mousemove", hit.x, hit.y, 0, 1));
          hit.win.dispatchEvent(
            mkMouse(hit.win, "mousemove", hit.x, hit.y, 0, 1),
          );
          await yieldTick(14);
        }
        endHit = deepElementFromPoint(document, x2, y2);
        const endTarget = endHit.el || el;
        el.dispatchEvent(
          mkPtr(startWin, "pointerup", endHit.x, endHit.y, 0, 0),
        );
        startWin.dispatchEvent(
          mkPtr(startWin, "pointerup", endHit.x, endHit.y, 0, 0),
        );
        endTarget.dispatchEvent(
          mkMouse(endHit.win, "mouseup", endHit.x, endHit.y, 0, 0),
        );
        endHit.win.dispatchEvent(
          mkMouse(endHit.win, "mouseup", endHit.x, endHit.y, 0, 0),
        );
      }

      const srcNode = dragSrc || el;
      const dropNode = endHit.el || el;
      const label = (
        srcNode.innerText ||
        srcNode.getAttribute?.("aria-label") ||
        srcNode.getAttribute?.("title") ||
        ""
      )
        .replace(/\s+/g, " ")
        .trim()
        .slice(0, 60);
      const dropLabel = (
        dropNode.innerText ||
        dropNode.getAttribute?.("aria-label") ||
        dropNode.getAttribute?.("title") ||
        dropNode.className ||
        ""
      )
        .toString()
        .replace(/\s+/g, " ")
        .trim()
        .slice(0, 40);
      return {
        ok: true,
        data: {
          x1: Math.round(x1),
          y1: Math.round(y1),
          x2: Math.round(x2),
          y2: Math.round(y2),
          tag: srcNode.tagName.toLowerCase(),
          label,
          dropTag: dropNode.tagName.toLowerCase(),
          dropLabel,
          url: location.href,
          title: document.title || "",
        },
      };
    },
    args: [params],
  });
  return res?.[0]?.result || null;
}

// ---------------------------------------------------------------------------
// 命令分发
// ---------------------------------------------------------------------------

async function handleBridgeCommand(id, action, params) {
  try {
    const res = await dispatchAction(action, params);
    sendJson({ type: "result", id, ...res });
  } catch (err) {
    const msg = err?.message || String(err);
    addLog("error", action, msg);
    sendJson({ type: "result", id, ok: false, error: msg });
  }
}

async function dispatchAction(action, params) {
  const session = normalizeSession(params.session);
  const stag = sessionTag(session);

  switch (action) {
    case "tabs": {
      const [allTabs, allWins] = await Promise.all([
        chrome.tabs.query({}),
        chrome.windows.getAll({ populate: false }),
      ]);
      const focusedMap = new Map(
        allWins.map((w) => [w.id, Boolean(w.focused)]),
      );
      const myTab =
        (await getSessionTabIfAlive(session)) ||
        (await promoteNextSessionTab(session));
      const myTabId = myTab ? myTab.id : null;
      const includeAll = params.all === true;
      const visibleTabs = includeAll
        ? allTabs
        : allTabs.filter((t) => ownedTabs.get(t.id)?.session === session);
      const tabSessions = new Map();
      for (const [sid, tid] of sessionTabs.entries()) {
        const list = tabSessions.get(tid) || [];
        list.push(sid);
        tabSessions.set(tid, list);
      }
      const data = visibleTabs.map((t) => {
        const windowFocused = Boolean(focusedMap.get(t.windowId));
        const owner = ownedTabs.get(t.id);
        const sessions =
          tabSessions.get(t.id) || (owner ? [owner.session] : []);
        return {
          id: t.id,
          windowId: t.windowId,
          windowFocused,
          active: Boolean(t.active),
          isAgent: Boolean(owner) || sessions.length > 0,
          sessions,
          isCurrent: myTabId !== null && t.id === myTabId,
          title: t.title || "",
          url: t.url || "",
          status: t.status || "",
        };
      });
      addLog(
        "info",
        "tabs",
        `${stag}列出 ${data.length} 个${includeAll ? "全部" : "本会话"}标签页`,
      );
      return { ok: true, data };
    }

    case "session_cleanup": {
      const toClose = new Set();
      for (const [tid, rec] of ownedTabs.entries()) {
        if (rec.session === session) toClose.add(tid);
      }
      const cur = sessionTabs.get(session);
      if (cur !== undefined && ownedTabs.get(cur)?.session === session)
        toClose.add(cur);
      let closed = 0;
      for (const tid of toClose) {
        ownedTabs.delete(tid);
        tabPacing.delete(tid);
        forgetTab(tid);
        await chrome.tabs.remove(tid).catch(() => {});
        closed++;
      }
      if (sessionTabs.delete(session) || closed > 0) {
        persistTabRegistry();
        broadcastUiState();
      }
      if (closed > 0) {
        addLog("info", "session_cleanup", `${stag}清理 ${closed} 个标签页`);
      }
      return { ok: true, data: { closed, session } };
    }

    case "tab_new": {
      const url = params.url || "about:blank";
      const tab = await chrome.tabs.create({
        url,
        active: Boolean(params.active),
      });
      sessionTabs.set(session, tab.id);
      await claimTab(tab.id, session);
      broadcastUiState();
      if (params.wait !== false && /^https?:\/\//i.test(url)) {
        await waitForTabComplete(tab.id, params.timeout || 15000);
      }
      markTabLoaded(tab.id);
      const finalTab = await chrome.tabs.get(tab.id);
      addLog("success", "tab_new", `${stag}[${finalTab.id}] ${finalTab.url}`);
      return {
        ok: true,
        data: {
          id: finalTab.id,
          title: finalTab.title || "",
          url: finalTab.url || "",
          session,
        },
      };
    }

    case "tab_switch": {
      const tabId = Number(params.tabId);
      if (!Number.isFinite(tabId)) throw new Error("缺少有效的 tabId");
      assertTabOwnedBySession(tabId, session);
      const tab = await chrome.tabs.get(tabId);
      sessionTabs.set(session, tab.id);
      touchOwnedTab(tab.id);
      persistTabRegistry();
      broadcastUiState();
      addLog("success", "tab_switch", `${stag}工作标签切到 [${tab.id}]`);
      return {
        ok: true,
        data: {
          id: tab.id,
          title: tab.title || "",
          url: tab.url || "",
          session,
        },
      };
    }

    case "tab_close": {
      const tab = await resolveTargetTab(params.tabId, session);
      await chrome.tabs.remove(tab.id);
      tabPacing.delete(tab.id);
      forgetTab(tab.id);
      await promoteNextSessionTab(session);
      broadcastUiState();
      addLog("success", "tab_close", `${stag}关闭 [${tab.id}]`);
      return { ok: true, data: { closedTabId: tab.id, session } };
    }

    case "open": {
      if (!params.url) throw new Error("缺少 url 参数");
      let tab;
      if (params.tabId !== undefined && params.tabId !== null) {
        tab = await resolveTargetTab(params.tabId, session);
        await chrome.tabs.update(tab.id, { url: params.url });
        touchOwnedTab(tab.id);
      } else {
        const existing =
          (await getSessionTabIfAlive(session)) ||
          (await promoteNextSessionTab(session));
        if (existing) {
          tab = existing;
          await chrome.tabs.update(tab.id, { url: params.url });
          touchOwnedTab(tab.id);
        } else {
          // 首次 navigate：在后台新建该 session 的专属工作标签，绝不覆盖用户正在看的网页
          tab = await chrome.tabs.create({ url: params.url, active: false });
          sessionTabs.set(session, tab.id);
          await claimTab(tab.id, session);
          broadcastUiState();
        }
      }
      if (params.wait !== false) {
        await waitForTabComplete(tab.id, params.timeout || 15000);
      }
      markTabLoaded(tab.id);
      const updated = await chrome.tabs.get(tab.id);
      addLog(
        "success",
        "open",
        `${stag}[${updated.id}] ${updated.url || params.url}`,
      );
      return {
        ok: true,
        data: {
          id: updated.id,
          title: updated.title || "",
          url: updated.url || "",
          session,
        },
      };
    }

    case "back": {
      const tab = await resolveTargetTab(params.tabId, session);
      await applyHumanPacing(tab, "back", params);
      await chrome.tabs.goBack(tab.id);
      await waitForTabComplete(tab.id, 8000);
      markTabLoaded(tab.id);
      const updated = await chrome.tabs.get(tab.id);
      addLog("info", "back", `${stag}标签 [${tab.id}] 后退`);
      return {
        ok: true,
        data: {
          id: updated.id,
          title: updated.title || "",
          url: updated.url || "",
        },
      };
    }

    case "forward": {
      const tab = await resolveTargetTab(params.tabId, session);
      await applyHumanPacing(tab, "forward", params);
      await chrome.tabs.goForward(tab.id);
      await waitForTabComplete(tab.id, 8000);
      markTabLoaded(tab.id);
      const updated = await chrome.tabs.get(tab.id);
      addLog("info", "forward", `${stag}标签 [${tab.id}] 前进`);
      return {
        ok: true,
        data: {
          id: updated.id,
          title: updated.title || "",
          url: updated.url || "",
        },
      };
    }

    case "reload": {
      const tab = await resolveTargetTab(params.tabId, session);
      await chrome.tabs.reload(tab.id, {
        bypassCache: Boolean(params.bypassCache),
      });
      if (params.wait !== false) {
        await waitForTabComplete(tab.id, 15000);
      }
      markTabLoaded(tab.id);
      const updated = await chrome.tabs.get(tab.id);
      addLog("info", "reload", `${stag}标签 [${tab.id}] 已刷新`);
      return {
        ok: true,
        data: {
          id: updated.id,
          title: updated.title || "",
          url: updated.url || "",
        },
      };
    }

    case "screenshot": {
      const tab = await resolveTargetTab(params.tabId, session);
      try {
        const win = await chrome.windows.get(tab.windowId);
        if (win && win.state === "minimized") {
          throw new Error(
            "目标 Chrome 窗口已最小化，无法截图（请还原窗口后再试）",
          );
        }
      } catch (e) {
        if (String(e?.message || "").includes("最小化")) throw e;
      }

      const rawUrl = await withWindowCaptureLock(tab.windowId, async () => {
        const freshTab = await chrome.tabs.get(tab.id).catch(() => tab);
        let prevActiveId = null;
        if (!freshTab.active) {
          try {
            const [cur] = await chrome.tabs.query({
              windowId: freshTab.windowId,
              active: true,
            });
            if (cur && cur.id && cur.id !== freshTab.id) prevActiveId = cur.id;
          } catch {
            // ignore
          }
          await chrome.tabs.update(freshTab.id, { active: true });
          // 等 GPU 合成器完成后台标签的首帧绘制，避免立刻 readback 失败
          await new Promise((r) => setTimeout(r, 250));
        }

        const retryDelays = [250, 500];
        try {
          for (let attempt = 0; ; attempt++) {
            try {
              return await chrome.tabs.captureVisibleTab(freshTab.windowId, {
                format: "png",
              });
            } catch (err) {
              const msg = err?.message || String(err);
              const transient =
                /image readback failed|MAX_CAPTURE_VISIBLE_TAB_CALLS_PER_SECOND|cannot be edited right now/i.test(
                  msg,
                );
              if (!transient || attempt >= retryDelays.length) {
                throw err;
              }
              await new Promise((r) => setTimeout(r, retryDelays[attempt]));
            }
          }
        } finally {
          if (prevActiveId !== null) {
            await chrome.tabs
              .update(prevActiveId, { active: true })
              .catch(() => {});
          }
        }
      });

      let vp = { width: 0, height: 0, dpr: 1 };
      try {
        const vpRes = await chrome.scripting.executeScript({
          target: { tabId: tab.id, frameIds: [0] },
          func: () => ({
            width: window.innerWidth,
            height: window.innerHeight,
            dpr: window.devicePixelRatio || 1,
          }),
        });
        if (vpRes?.[0]?.result) vp = vpRes[0].result;
      } catch {
        // ignore
      }

      const processed = await compressDataUrl(
        rawUrl,
        params.quality,
        vp.width,
        vp.height,
      );
      addLog("success", "screenshot", `${stag}截取标签 [${tab.id}]`);
      return {
        ok: true,
        data: {
          tabId: tab.id,
          title: tab.title || "",
          url: tab.url || "",
          viewportWidth: vp.width || processed.width || 0,
          viewportHeight: vp.height || processed.height || 0,
          imageWidth: processed.width || 0,
          imageHeight: processed.height || 0,
          dpr: vp.dpr || 1,
          scaledToViewport: Boolean(
            processed.scaled ||
            (vp.width > 0 &&
              Math.abs((processed.width || vp.width) - vp.width) <= 2),
          ),
          mimeType: processed.mimeType,
          dataUrl: processed.dataUrl,
        },
      };
    }

    case "eval": {
      if (!params.code) throw new Error("缺少 code 参数");
      const tab = await resolveTargetTab(params.tabId, session);
      if (!tab.url || !/^(https?|file):\/\//i.test(tab.url)) {
        throw new Error("当前页面不支持执行脚本（可能是 chrome:// 或空白页）");
      }
      const world =
        String(params.world || "main").toLowerCase() === "isolated"
          ? "ISOLATED"
          : "MAIN";
      const innerTimeoutMs = Math.max(
        1000,
        Math.min(60000, Number(params.timeoutMs) || 25000),
      );
      const results = await chrome.scripting.executeScript({
        target: { tabId: tab.id },
        world,
        func: async (codeStr, limitMs) => {
          try {
            let fn;
            try {
              fn = new Function(`return (async () => (\n${codeStr}\n))();`);
            } catch (syntaxErr) {
              if (syntaxErr instanceof SyntaxError) {
                fn = new Function(`return (async () => {\n${codeStr}\n})();`);
              } else {
                throw syntaxErr;
              }
            }
            const value = await Promise.race([
              fn(),
              new Promise((_, reject) =>
                setTimeout(
                  () =>
                    reject(
                      new Error(
                        `脚本执行超过 ${Math.round(limitMs / 1000)} 秒未返回`,
                      ),
                    ),
                  limitMs,
                ),
              ),
            ]);
            return {
              ok: true,
              isUndefined: value === undefined,
              value: value === undefined ? null : value,
            };
          } catch (err) {
            return { ok: false, error: err?.message || String(err) };
          }
        },
        args: [params.code, innerTimeoutMs],
      });
      const evalOut = results?.[0]?.result;
      if (!evalOut) {
        return { ok: false, error: "页面脚本执行未返回结果" };
      }
      if (!evalOut.ok) {
        const isTT = /Trusted Type|TrustedScript/i.test(evalOut.error || "");
        return {
          ok: false,
          error: `页面脚本执行报错：${evalOut.error}`,
          hint: isTT
            ? "该站点启用了 Trusted Types，请改用 snapshot / get_text / click / type 等内置 DOM 动作"
            : "",
        };
      }
      addLog("info", "eval", `${stag}${String(params.code).slice(0, 60)}`);
      return {
        ok: true,
        data: {
          result: evalOut.value,
          undefined: Boolean(evalOut.isUndefined),
          world: world.toLowerCase(),
        },
      };
    }

    case "upload": {
      const tab = await resolveTargetTab(params.tabId, session);
      if (!tab.url || !/^(https?|file):\/\//i.test(tab.url)) {
        throw new Error(`当前页面（${tab.url || "空白页"}）不支持文件上传`);
      }
      touchOwnedTab(tab.id);
      const rawSpecs =
        Array.isArray(params.files) && params.files.length > 0
          ? params.files
          : [
              {
                stageId: params.stageId,
                filename: params.filename,
                mimeType: params.mimeType,
              },
            ];
      const headers = authToken ? { Authorization: `Bearer ${authToken}` } : {};
      const fetched = [];
      let totalBytes = 0;
      for (const spec of rawSpecs) {
        const stageId = String(spec?.stageId || "").trim();
        if (!stageId) throw new Error("缺少 stageId");
        const fileUrl = `${httpBaseFromWsUrl(wsUrl)}/api/browser/upload-file/${encodeURIComponent(stageId)}`;
        const resp = await fetch(fileUrl, { headers });
        if (!resp.ok) {
          throw new Error(`读取待上传文件失败（HTTP ${resp.status}）`);
        }
        const bytes = new Uint8Array(await resp.arrayBuffer());
        totalBytes += bytes.length;
        fetched.push({
          filename: spec?.filename || "file",
          mimeType: spec?.mimeType || "application/octet-stream",
          base64: bytesToBase64(bytes),
        });
      }
      const { frameId, innerTarget } = parseFrameTarget(params.target);
      const payload = {
        type: "AAB_DOM_COMMAND",
        action: "upload",
        params: {
          target: innerTarget || "",
          files: fetched,
        },
      };
      let res = await sendToContentScript(tab.id, payload, frameId);
      // 若未指定 iframe 引用且主 frame 没找到文件输入框，自动尝试跨域子 iframe
      if (!res?.ok && frameId === 0) {
        const children = await listChildFrames(tab.id);
        for (const f of children) {
          const childRes = await sendToContentScript(
            tab.id,
            payload,
            f.frameId,
          ).catch(() => null);
          if (childRes?.ok) {
            res = childRes;
            break;
          }
        }
      }
      if (res?.ok) {
        addLog(
          "success",
          "upload",
          `${stag}[${tab.id}] ${fetched.length}个文件 (${totalBytes}B)`,
        );
      }
      return res || { ok: false, error: "文件上传失败" };
    }

    default: {
      // 其余 DOM 级动作统一转发给目标标签的 content.js（支持 @f<frameId>e<N> 穿透跨域 iframe）
      const tab = await resolveTargetTab(params.tabId, session);
      if (!tab.url || !/^(https?|file):\/\//i.test(tab.url)) {
        throw new Error(`当前页面（${tab.url || "空白页"}）不支持 DOM 操作`);
      }
      touchOwnedTab(tab.id);
      await applyHumanPacing(tab, action, params);

      if (action === "snapshot") {
        const res = await sendToContentScript(
          tab.id,
          { type: "AAB_DOM_COMMAND", action, params },
          0,
        );
        if (res?.ok && res.data) {
          const children = await listChildFrames(tab.id);
          for (const f of children) {
            const sub = await sendToContentScript(
              tab.id,
              { type: "AAB_DOM_COMMAND", action, params },
              f.frameId,
            ).catch(() => null);
            const rawFmt =
              sub?.ok && typeof sub.data?.formatted === "string"
                ? sub.data.formatted.trim()
                : "";
            const subCount = Number(sub?.data?.count) || 0;
            if (sub?.ok && (subCount > 0 || rawFmt.includes("@e"))) {
              const prefix = `@f${f.frameId}`;
              res.data.count = (Number(res.data.count) || 0) + subCount;
              if (rawFmt) {
                const subFmt = rawFmt.replace(/@e(\d+)/gi, `${prefix}e$1`);
                res.data.formatted = `${res.data.formatted || ""}\n\n[iframe #${f.frameId} ${f.url}]\n${subFmt}`;
              }
            }
          }
        }
        if (res?.ok) addLog("info", action, `${stag}[${tab.id}] OK`);
        return res || { ok: false, error: `页面未响应动作：${action}` };
      }

      if (action === "find_elements") {
        const res = await sendToContentScript(
          tab.id,
          { type: "AAB_DOM_COMMAND", action, params },
          0,
        );
        if (res?.ok && res.data) {
          const limit = Math.max(1, Math.min(50, Number(params.limit) || 20));
          const items = Array.isArray(res.data.items)
            ? [...res.data.items]
            : [];
          let total = Number(res.data.count) || items.length;
          const children = await listChildFrames(tab.id);
          const offsets =
            children.length > 0 ? await listTopIframeOffsets(tab.id) : [];
          for (const f of children) {
            const sub = await sendToContentScript(
              tab.id,
              { type: "AAB_DOM_COMMAND", action, params },
              f.frameId,
            ).catch(() => null);
            if (
              sub?.ok &&
              sub.data &&
              Array.isArray(sub.data.items) &&
              sub.data.items.length > 0
            ) {
              total += Number(sub.data.count) || sub.data.items.length;
              const off = offsets.find(
                (o) =>
                  o.src === f.url ||
                  (o.src && normUrlNoHash(o.src) === normUrlNoHash(f.url)),
              ) || { left: 0, top: 0 };
              for (const it of sub.data.items) {
                if (items.length >= limit) break;
                items.push({
                  ...it,
                  i: items.length,
                  x: Math.round((Number(it.x) || 0) + (Number(off.left) || 0)),
                  y: Math.round((Number(it.y) || 0) + (Number(off.top) || 0)),
                  frameId: f.frameId,
                });
              }
            }
          }
          res.data.count = total;
          res.data.items = items;
        }
        if (res?.ok) addLog("info", action, `${stag}[${tab.id}] OK`);
        return res || { ok: false, error: `页面未响应动作：${action}` };
      }

      if (action === "text") {
        const res = await sendToContentScript(
          tab.id,
          { type: "AAB_DOM_COMMAND", action, params },
          0,
        );
        if (res?.ok && res.data) {
          const children = await listChildFrames(tab.id);
          for (const f of children) {
            const sub = await sendToContentScript(
              tab.id,
              { type: "AAB_DOM_COMMAND", action, params },
              f.frameId,
            ).catch(() => null);
            const subTxt =
              sub?.ok && typeof sub.data?.text === "string"
                ? sub.data.text.trim()
                : "";
            if (subTxt) {
              res.data.text = `${res.data.text || ""}\n\n[iframe #${f.frameId}]\n${subTxt}`;
            }
          }
        }
        if (res?.ok) addLog("info", action, `${stag}[${tab.id}] OK`);
        return res || { ok: false, error: `页面未响应动作：${action}` };
      }

      // 坐标 click / drag 命中跨域 iframe 时，沿嵌套层级逐层转发到对应子 frame（最多 3 层）
      if (action === "click" || action === "drag") {
        let openedTab = null;
        const onCreated = (t) => {
          if (t && t.id !== tab.id && t.openerTabId === tab.id) {
            openedTab = { id: t.id, url: t.pendingUrl || t.url || "" };
          }
        };
        if (action === "click") chrome.tabs.onCreated.addListener(onCreated);
        try {
          const { frameId: initialFrame, innerTarget } = parseFrameTarget(
            params.target,
          );
          let curFrame = initialFrame;
          let curParams =
            initialFrame !== 0
              ? { ...params, target: innerTarget }
              : { ...params };
          let res = null;
          for (let depth = 0; depth < 3; depth++) {
            if (action === "click") {
              await armMainWorldWindowOpenHook(tab.id, curFrame);
              res = await sendToContentScript(
                tab.id,
                {
                  type: "AAB_DOM_COMMAND",
                  action,
                  params: curParams,
                },
                curFrame,
              );
            } else {
              // drag 优先走 MAIN world 原生函数注入（0 CDP / 免 eval），确保 React/Vue 等 HTML5 DnD 能读到真实 DataTransfer
              res = await execMainWorldDrag(tab.id, curFrame, curParams).catch(
                () => null,
              );
              if (!res) {
                res = await sendToContentScript(
                  tab.id,
                  {
                    type: "AAB_DOM_COMMAND",
                    action,
                    params: curParams,
                  },
                  curFrame,
                );
              }
            }
            if (!res?.crossOriginIframe) break;
            const info = res.crossOriginIframe;
            const child = await matchChildFrame(tab.id, info.src, curFrame);
            if (!child) {
              return {
                ok: false,
                error: `坐标命中跨域 iframe（${info.src || "未知地址"}），未能匹配到对应子页面`,
              };
            }
            curFrame = child.frameId;
            if (action === "click") {
              curParams = {
                ...curParams,
                target: undefined,
                x: info.innerX,
                y: info.innerY,
              };
            } else {
              curParams = {
                ...curParams,
                x1: info.innerX1,
                y1: info.innerY1,
                x2: info.innerX2,
                y2: info.innerY2,
              };
            }
          }
          if (action === "click" && res?.ok && res.data) {
            // 轮询等待异步 Promise（如先查权限接口再 window.open）触发的新标签或被拦弹窗，最多 800ms
            for (let attempt = 0; !openedTab && attempt < 8; attempt++) {
              await new Promise((r) => setTimeout(r, 100));
              if (openedTab) break;
              const blocked = await drainMainWorldBlockedOpens(
                tab.id,
                curFrame,
              );
              const httpPopup = blocked.find((b) =>
                /^https?:\/\//i.test(String(b?.url || "")),
              );
              if (httpPopup) {
                const opened = await openBlockedPopupTab(tab.id, httpPopup.url);
                if (opened && opened.id) {
                  openedTab = opened;
                } else {
                  res.data.blockedPopupUrl = httpPopup.url;
                }
                break;
              }
            }
            if (openedTab) {
              const latest = await chrome.tabs
                .get(openedTab.id)
                .catch(() => null);
              res.data.openedTab = {
                id: openedTab.id,
                url: latest?.url || latest?.pendingUrl || openedTab.url || "",
                ...(openedTab.via ? { via: openedTab.via } : {}),
              };
            }
          }
          if (res?.ok) addLog("info", action, `${stag}[${tab.id}] OK`);
          return res || { ok: false, error: `页面未响应动作：${action}` };
        } finally {
          if (action === "click")
            chrome.tabs.onCreated.removeListener(onCreated);
        }
      }

      const { frameId, innerTarget } = parseFrameTarget(params.target);
      const fwdParams =
        frameId !== 0 ? { ...params, target: innerTarget } : params;
      const res = await sendToContentScript(
        tab.id,
        {
          type: "AAB_DOM_COMMAND",
          action,
          params: fwdParams,
        },
        frameId,
      );
      if (res?.ok) {
        addLog("info", action, `${stag}[${tab.id}] OK`);
      }
      return res || { ok: false, error: `页面未响应动作：${action}` };
    }
  }
}

// ---------------------------------------------------------------------------
// 扩展生命周期与侧边栏通信
// ---------------------------------------------------------------------------

chrome.sidePanel
  ?.setPanelBehavior?.({ openPanelOnActionClick: true })
  .catch(() => {});

chrome.alarms.create(KEEPALIVE_ALARM, { periodInMinutes: 0.4 });
chrome.alarms.create(CLEANUP_ALARM, { periodInMinutes: 5 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === KEEPALIVE_ALARM && !connected) {
    connectWs();
  } else if (alarm.name === CLEANUP_ALARM) {
    void reapIdleTabs();
  }
});

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg !== "object") return false;
  if (msg.type === "AAB_BLOCKED_OPEN") {
    const srcTabId = sender?.tab?.id;
    if (typeof srcTabId === "number" && typeof msg.url === "string") {
      void openBlockedPopupTab(srcTabId, msg.url);
    }
    return false;
  }
  if (msg.type === "AAB_GET_STATE") {
    sendResponse(getUiState());
    return false;
  }
  if (msg.type === "AAB_SET_CONFIG") {
    (async () => {
      if (typeof msg.wsUrl === "string" && msg.wsUrl.trim()) {
        wsUrl = msg.wsUrl.trim();
      }
      if (typeof msg.authToken === "string") {
        authToken = msg.authToken.trim();
      }
      await chrome.storage.local.set({
        aab_ws_url: wsUrl,
        aab_token: authToken,
      });
      reconnectAttempt = 0;
      connectWs(true);
      sendResponse(getUiState());
    })();
    return true;
  }
  if (msg.type === "AAB_CLEAR_LOGS") {
    logs = [];
    broadcastUiState();
    sendResponse(getUiState());
    return false;
  }
  return false;
});

loadConfig().then(() => {
  updateBadge();
  connectWs();
});
