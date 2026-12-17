# Android Agent Browser（内置 Chrome 扩展 · 0 CDP）

`android-agent` 自带的本机浏览器扩展，直连桌面端 `agent-core` 内置的 WebSocket Bridge（`/api/browser/ws`），**不需要任何外部 Node.js 进程**，也不依赖 CDP，可直接复用你本机 Chrome 的真实登录态与 Cookie，并与外部 `ai-browser-pilot` 完全隔离互不冲突。

## 安装步骤

1. 在 Chrome 地址栏打开 `chrome://extensions`
2. 打开右上角 **开发者模式**
3. 点击 **加载已解压的扩展程序**，选择本目录：`browser-extension/`
4. 启动 `agent-dev` 后，工具栏扩展图标显示 **ON** 即表示已连接

## 特性

- **专属工作标签**：未显式指定 `--tab` 时，`navigate` / `new_tab` 会自动在后台创建并复用一只 Agent 专属工作标签，不会覆盖你正在浏览的页面。
- **深度 DOM 支持**：支持穿透开放 Shadow DOM 与同源 `iframe` 扫描可交互元素（`@eN` 引用）和正文。
- **动作齐全**：导航、后退/前进/刷新、多标签管理、快照、点击、悬停、输入、下拉框选择、按键、滚动、等待文本/选择器、正文提取、截图、JS 执行。
- **极简配置**：仅在用 `AGENT_PORT` 改了端口或设置了 `AGENT_TOKEN` 时，才需要在侧边栏修改地址/Token。
