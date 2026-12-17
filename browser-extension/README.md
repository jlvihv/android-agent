# Android Agent Browser（内置 Chrome 扩展 · 0 CDP）

`android-agent` 自带的本机浏览器扩展，直连桌面端 `agent-core` 内置的 WebSocket Bridge（`/api/browser/ws`），**不需要任何外部 Node.js 进程**，也不依赖 CDP，可直接复用你本机 Chrome 的真实登录态与 Cookie，并与外部 `ai-browser-pilot` 完全隔离互不冲突。

## 安装步骤

1. 在 Chrome 地址栏打开 `chrome://extensions`
2. 打开右上角 **开发者模式**
3. 点击 **加载已解压的扩展程序**，选择本目录：`browser-extension/`
4. 启动 `agent-dev` 后，点击工具栏扩展图标打开侧边栏，确认状态显示 **已连接**

## 配置说明

- **WebSocket 地址**：默认连接本机 `127.0.0.1:8787` 的 `/api/browser/ws`（如果你用 `AGENT_PORT` 改了端口，在侧边栏同步修改后点「保存并重连」即可）。
- **Token**：仅在启动 `agent-dev` 时设置了 `AGENT_TOKEN` 才需要填写；默认本机 loopback 免鉴权。
- **暂停接管**：需要临时阻止 Agent 操作浏览器时，点侧边栏「暂停接管」即可立即拦截后续命令。
