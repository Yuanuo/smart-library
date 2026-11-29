不要在没有证据（明确要求、真实报告、真实日志/事件，或可重现的真实故障）的情况下添加人为/推测的场景、限制、防护措施、路径、测试或标准。


## 前端弹窗与设计风格规范（Dialog & UI）
- 针对具体文档/节点的弹窗，统一使用 `.dialog.dialog-shell` 容器与 `DialogHeader` 组件（参考 `TagDialog.svelte`、`PropsDialog.svelte`）。
- 标题格式为 `<功能名>：<文档/节点名称>`（例如 `Tags：${title}`、`文档快照：${title}`）。
- 标题下方通过 `DialogHeader` 的 `path` 属性展示文档全路径（优先使用 `libPanel.nodePath(...)` 获取完整树路径）。
- 弹窗主体使用 `.dialog-content`，底部按钮栏直接使用 `.actions`（遵循全局 `.dialog-shell > .actions` 样式，不要自定义 `.footer-actions`）。
- 保持设计风格统一与美观：复用全局 CSS 变量（`--paper`、`--bg`、`--line`、`--ink`、`--muted`、`--accent`、`--hl` 等）；同类表单项的控件高度、标签对齐和上下间距须保持一致，不要用固定 `min-height` 的空元素造成条目间距不等。
- 命名统一：标签相关面向用户的界面文案（右键菜单、弹窗标题、表单项等）统一使用 `Tags`。

## 用户偏好与状态持久化规范（勿直接用 `localStorage`）
- 禁止在组件中直接使用 `localStorage` 作为用户偏好、视图模式、布局状态等数据的持久化存储（`localStorage` 与 WebView 实例强绑定，不随程序用户目录迁移或 `.smartbak` 备份）。
- 结构化用户设置纳入 `app/src/lib/settings.svelte.js`，轻量 UI 状态/视图偏好统一使用 `app/src/lib/kv.svelte.js`（底层存入 `settings.ui`，落盘至 `<config_dir>/settings.json`，支持多窗口同步与备份还原）；仅 `settings.svelte.js` 与 `kv.svelte.js` 内部可将 `localStorage` 用作零闪烁启动缓存或旧数据一次性迁移。
