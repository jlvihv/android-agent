/**
 * Android Agent Browser — MV3 Service Worker（0 CDP）
 *
 * 直连本机 agent-core 的内置 WebSocket Bridge（默认 127.0.0.1:8787/api/browser/ws），
 * 接收 Rust 侧下发的命令并通过 Chrome Extension API 执行，与外部 ai-browser-pilot 完全隔离。
 *
 * 专属工作标签：未显式传 tabId 时，`open` / `tab_new` 会维护一只独立的后台工作标签
 * （`agentTabId`），避免覆盖用户正在浏览的页面。
 */

const EXT_VERSION = "1.1.0";
const DEFAULT_WS_URL = "ws" + "://127.0.0.1:8787/api/browser/ws";
const KEEPALIVE_ALARM = "aab_keepalive";
const MAX_LOGS = 40;

let ws = null;
let connected = false;
let wsUrl = DEFAULT_WS_URL;
let authToken = "";
let reconnectTimer = null;
let reconnectAttempt = 0;
let heartbeatTimer = null;
let agentTabId = null;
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
    agentTabId,
    logs,
  };
}

function broadcastUiState() {
  chrome.runtime.sendMessage({ type: "AAB_STATE", state: getUiState() }).catch(() => {});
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
    if (!force && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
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
    sendJson({ type: "hello", version: EXT_VERSION });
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

chrome.tabs.onRemoved.addListener((tabId) => {
  if (tabId === agentTabId) {
    agentTabId = null;
    broadcastUiState();
  }
});

async function getAgentTabIfAlive() {
  if (agentTabId === null) return null;
  try {
    return await chrome.tabs.get(agentTabId);
  } catch {
    agentTabId = null;
    return null;
  }
}

async function resolveTargetTab(tabId, { createIfMissing = false, url = "about:blank" } = {}) {
  // 1. 显式指定了 tabId
  if (tabId !== undefined && tabId !== null) {
    const id = Number(tabId);
    if (Number.isFinite(id)) {
      return await chrome.tabs.get(id);
    }
  }
  // 2. 优先复用 Agent 专属工作标签
  const existing = await getAgentTabIfAlive();
  if (existing) return existing;

  // 3. navigate 等需要新开页面的动作：后台创建专属标签，不覆盖用户正在看的网页
  if (createIfMissing) {
    const created = await chrome.tabs.create({ url, active: false });
    agentTabId = created.id;
    broadcastUiState();
    return created;
  }

  // 4. 其它读取类动作在还没有专属标签时，回退到当前活动标签
  const [active] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  if (active) return active;
  const [anyActive] = await chrome.tabs.query({ active: true });
  if (anyActive) return anyActive;
  throw new Error("当前没有可用的浏览器标签页");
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
    chrome.tabs.get(tabId).then((t) => {
      if (t && t.status === "complete") finish();
    }).catch(finish);
  });
}

async function sendToContentScript(tabId, payload) {
  try {
    return await chrome.tabs.sendMessage(tabId, payload);
  } catch {
    // 已打开的旧标签可能尚未注入 content.js，自动补注一次
    await chrome.scripting.executeScript({
      target: { tabId },
      files: ["content.js"],
    });
    return await chrome.tabs.sendMessage(tabId, payload);
  }
}

async function compressDataUrl(dataUrl, quality) {
  if (!quality) return { mimeType: "image/png", dataUrl };
  try {
    const resp = await fetch(dataUrl);
    const blob = await resp.blob();
    const bitmap = await createImageBitmap(blob);
    const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
    const ctx = canvas.getContext("2d");
    ctx.drawImage(bitmap, 0, 0);
    bitmap.close();
    const outBlob = await canvas.convertToBlob({
      type: "image/jpeg",
      quality: Math.max(0.1, Math.min(1, Number(quality) / 100)),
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
    };
  } catch {
    return { mimeType: "image/png", dataUrl };
  }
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
  switch (action) {
    case "tabs": {
      const [allTabs, allWins] = await Promise.all([
        chrome.tabs.query({}),
        chrome.windows.getAll({ populate: false }),
      ]);
      const focusedMap = new Map(allWins.map((w) => [w.id, Boolean(w.focused)]));
      const data = allTabs.map((t) => {
        const windowFocused = Boolean(focusedMap.get(t.windowId));
        return {
          id: t.id,
          windowId: t.windowId,
          windowFocused,
          active: Boolean(t.active),
          isAgent: t.id === agentTabId,
          isCurrent: agentTabId !== null ? t.id === agentTabId : Boolean(t.active && windowFocused),
          title: t.title || "",
          url: t.url || "",
          status: t.status || "",
        };
      });
      addLog("info", "tabs", `列出 ${data.length} 个标签页`);
      return { ok: true, data };
    }

    case "tab_new": {
      const url = params.url || "about:blank";
      const tab = await chrome.tabs.create({
        url,
        active: Boolean(params.active),
      });
      agentTabId = tab.id;
      broadcastUiState();
      if (params.wait !== false && /^https?:\/\//i.test(url)) {
        await waitForTabComplete(tab.id, params.timeout || 15000);
      }
      const finalTab = await chrome.tabs.get(tab.id);
      addLog("success", "tab_new", `[${finalTab.id}] ${finalTab.url}`);
      return { ok: true, data: { id: finalTab.id, title: finalTab.title || "", url: finalTab.url || "" } };
    }

    case "tab_switch": {
      const tabId = Number(params.tabId);
      if (!Number.isFinite(tabId)) throw new Error("缺少有效的 tabId");
      const tab = await chrome.tabs.get(tabId);
      agentTabId = tab.id;
      broadcastUiState();
      addLog("success", "tab_switch", `工作标签切到 [${tab.id}]`);
      return { ok: true, data: { id: tab.id, title: tab.title || "", url: tab.url || "" } };
    }

    case "tab_close": {
      const tab = await resolveTargetTab(params.tabId);
      await chrome.tabs.remove(tab.id);
      if (tab.id === agentTabId) {
        agentTabId = null;
        broadcastUiState();
      }
      addLog("success", "tab_close", `关闭 [${tab.id}]`);
      return { ok: true, data: { closedTabId: tab.id } };
    }

    case "open": {
      if (!params.url) throw new Error("缺少 url 参数");
      let tab;
      if (params.tabId !== undefined && params.tabId !== null) {
        tab = await resolveTargetTab(params.tabId);
        await chrome.tabs.update(tab.id, { url: params.url });
      } else {
        const existing = await getAgentTabIfAlive();
        if (existing) {
          tab = existing;
          await chrome.tabs.update(tab.id, { url: params.url });
        } else {
          // 首次 navigate：在后台新建专属工作标签，绝不覆盖用户正在看的网页
          tab = await chrome.tabs.create({ url: params.url, active: false });
          agentTabId = tab.id;
          broadcastUiState();
        }
      }
      if (params.wait !== false) {
        await waitForTabComplete(tab.id, params.timeout || 15000);
      }
      const updated = await chrome.tabs.get(tab.id);
      addLog("success", "open", `[${updated.id}] ${updated.url || params.url}`);
      return { ok: true, data: { id: updated.id, title: updated.title || "", url: updated.url || "" } };
    }

    case "back": {
      const tab = await resolveTargetTab(params.tabId);
      await chrome.tabs.goBack(tab.id);
      await waitForTabComplete(tab.id, 8000);
      const updated = await chrome.tabs.get(tab.id);
      addLog("info", "back", `标签 [${tab.id}] 后退`);
      return { ok: true, data: { id: updated.id, title: updated.title || "", url: updated.url || "" } };
    }

    case "forward": {
      const tab = await resolveTargetTab(params.tabId);
      await chrome.tabs.goForward(tab.id);
      await waitForTabComplete(tab.id, 8000);
      const updated = await chrome.tabs.get(tab.id);
      addLog("info", "forward", `标签 [${tab.id}] 前进`);
      return { ok: true, data: { id: updated.id, title: updated.title || "", url: updated.url || "" } };
    }

    case "reload": {
      const tab = await resolveTargetTab(params.tabId);
      await chrome.tabs.reload(tab.id, { bypassCache: Boolean(params.bypassCache) });
      if (params.wait !== false) {
        await waitForTabComplete(tab.id, 15000);
      }
      const updated = await chrome.tabs.get(tab.id);
      addLog("info", "reload", `标签 [${tab.id}] 已刷新`);
      return { ok: true, data: { id: updated.id, title: updated.title || "", url: updated.url || "" } };
    }

    case "screenshot": {
      const tab = await resolveTargetTab(params.tabId);
      if (!tab.active) {
        await chrome.tabs.update(tab.id, { active: true });
      }
      const rawUrl = await chrome.tabs.captureVisibleTab(tab.windowId, { format: "png" });
      const processed = await compressDataUrl(rawUrl, params.quality);
      addLog("success", "screenshot", `截取标签 [${tab.id}]`);
      return {
        ok: true,
        data: {
          tabId: tab.id,
          title: tab.title || "",
          url: tab.url || "",
          mimeType: processed.mimeType,
          dataUrl: processed.dataUrl,
        },
      };
    }

    case "eval": {
      if (!params.code) throw new Error("缺少 code 参数");
      const tab = await resolveTargetTab(params.tabId);
      if (!tab.url || !/^(https?|file):\/\//i.test(tab.url)) {
        throw new Error("当前页面不支持执行脚本（可能是 chrome:// 或空白页）");
      }
      const world = String(params.world || "main").toLowerCase() === "isolated" ? "ISOLATED" : "MAIN";
      const results = await chrome.scripting.executeScript({
        target: { tabId: tab.id },
        world,
        func: async (codeStr) => {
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
            const value = await fn();
            return {
              ok: true,
              isUndefined: value === undefined,
              value: value === undefined ? null : value,
            };
          } catch (err) {
            return { ok: false, error: err?.message || String(err) };
          }
        },
        args: [params.code],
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
          hint: isTT ? "该站点启用了 Trusted Types，请改用 snapshot / get_text / click / type 等内置 DOM 动作" : "",
        };
      }
      addLog("info", "eval", String(params.code).slice(0, 60));
      return {
        ok: true,
        data: {
          result: evalOut.value,
          undefined: Boolean(evalOut.isUndefined),
          world: world.toLowerCase(),
        },
      };
    }

    default: {
      // 其余 DOM 级动作统一转发给目标标签的 content.js
      const tab = await resolveTargetTab(params.tabId);
      if (!tab.url || !/^(https?|file):\/\//i.test(tab.url)) {
        throw new Error(`当前页面（${tab.url || "空白页"}）不支持 DOM 操作`);
      }
      const res = await sendToContentScript(tab.id, {
        type: "AAB_DOM_COMMAND",
        action,
        params,
      });
      if (res?.ok) {
        addLog("info", action, `[${tab.id}] OK`);
      }
      return res || { ok: false, error: `页面未响应动作：${action}` };
    }
  }
}

// ---------------------------------------------------------------------------
// 扩展生命周期与侧边栏通信
// ---------------------------------------------------------------------------

chrome.sidePanel?.setPanelBehavior?.({ openPanelOnActionClick: true }).catch(() => {});

chrome.alarms.create(KEEPALIVE_ALARM, { periodInMinutes: 0.4 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === KEEPALIVE_ALARM && !connected) {
    connectWs();
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (!msg || typeof msg !== "object") return false;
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
      await chrome.storage.local.set({ aab_ws_url: wsUrl, aab_token: authToken });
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
