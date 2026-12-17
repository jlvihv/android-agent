const badgeEl = document.getElementById("badge");
const wsUrlEl = document.getElementById("wsUrl");
const authTokenEl = document.getElementById("authToken");
const saveBtn = document.getElementById("saveBtn");
const pauseBtn = document.getElementById("pauseBtn");
const clearBtn = document.getElementById("clearBtn");
const logListEl = document.getElementById("logList");

let inputsInitialized = false;

function render(state) {
  if (!state) return;

  if (state.paused) {
    badgeEl.textContent = "已暂停";
    badgeEl.className = "badge badge-pause";
    pauseBtn.textContent = "恢复接管";
  } else if (state.connected) {
    badgeEl.textContent = "已连接";
    badgeEl.className = "badge badge-on";
    pauseBtn.textContent = "暂停接管";
  } else {
    badgeEl.textContent = "未连接";
    badgeEl.className = "badge badge-off";
    pauseBtn.textContent = "暂停接管";
  }

  if (!inputsInitialized) {
    wsUrlEl.value = state.wsUrl || "";
    authTokenEl.value = state.authToken || "";
    inputsInitialized = true;
  }

  logListEl.innerHTML = "";
  const logs = Array.isArray(state.logs) ? state.logs : [];
  if (logs.length === 0) {
    const empty = document.createElement("li");
    empty.className = "log-item";
    empty.textContent = "暂无记录，等待 agent-core 下发浏览器动作…";
    logListEl.appendChild(empty);
    return;
  }

  for (const item of logs) {
    const li = document.createElement("li");
    li.className = `log-item log-${item.level || "info"}`;

    const meta = document.createElement("div");
    meta.className = "log-meta";
    const timeSpan = document.createElement("span");
    timeSpan.textContent = item.time || "";
    const actSpan = document.createElement("span");
    actSpan.className = "log-action";
    actSpan.textContent = item.action || "";
    meta.appendChild(timeSpan);
    meta.appendChild(actSpan);

    const detail = document.createElement("div");
    detail.textContent = item.detail || "";

    li.appendChild(meta);
    li.appendChild(detail);
    logListEl.appendChild(li);
  }
}

saveBtn.addEventListener("click", () => {
  chrome.runtime.sendMessage(
    {
      type: "AAB_SET_CONFIG",
      wsUrl: wsUrlEl.value.trim(),
      authToken: authTokenEl.value.trim(),
    },
    render
  );
});

pauseBtn.addEventListener("click", () => {
  chrome.runtime.sendMessage({ type: "AAB_TOGGLE_PAUSE" }, render);
});

clearBtn.addEventListener("click", () => {
  chrome.runtime.sendMessage({ type: "AAB_CLEAR_LOGS" }, render);
});

chrome.runtime.onMessage.addListener((msg) => {
  if (msg && msg.type === "AAB_STATE") {
    render(msg.state);
  }
});

chrome.runtime.sendMessage({ type: "AAB_GET_STATE" }, render);
