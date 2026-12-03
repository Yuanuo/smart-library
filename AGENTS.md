不要在没有证据（明确要求、真实报告、真实日志/事件，或可重现的真实故障）的情况下添加人为/推测的场景、限制、防护措施、路径、测试或标准。


## 前端弹窗与设计风格规范（Dialog & UI）
- 针对具体文档/节点的弹窗，统一使用 `.dialog.dialog-shell` 容器与 `DialogHeader` 组件（参考 `TagDialog.svelte`、`PropsDialog.svelte`）。
- 标题格式为 `<功能名>：<文档/节点名称>`（例如 `标签：${title}`、`文档快照：${title}`）。
- 标题下方通过 `DialogHeader` 的 `path` 属性展示文档全路径（优先使用 `libPanel.nodePath(...)` 获取完整树路径）。
- 弹窗主体使用 `.dialog-content`，底部按钮栏直接使用 `.actions`（遵循全局 `.dialog-shell > .actions` 样式，统一右对齐 `justify-content: flex-end`，不要自定义 `.footer-actions`）。
- 路径/文件选择类表单项（如重新定位、导入、导出路径）将输入框与「选择文件夹… / 选择文件…」按钮放在同一行（输入框 `flex: 1; min-width: 0`，按钮 `flex: none; white-space: nowrap`）。
- 保持设计风格统一与美观：复用全局 CSS 变量（`--paper`、`--bg`、`--line`、`--ink`、`--muted`、`--accent`、`--hl` 等）；同类表单项的控件高度、标签对齐和上下间距须保持一致，不要用固定 `min-height` 的空元素造成条目间距不等。
- 命名统一：标签相关面向用户的界面文案（右键菜单、弹窗标题、表单项等）统一使用 `标签`。

## 用户偏好与状态持久化规范（勿直接用 `localStorage`）
- 禁止在组件中直接使用 `localStorage` 作为用户偏好、视图模式、布局状态等数据的持久化存储（`localStorage` 与 WebView 实例强绑定，不随程序用户目录迁移或 `.smartbak` 备份）。
- 结构化用户设置纳入 `app/src/lib/settings.svelte.js`，轻量 UI 状态/视图偏好统一使用 `app/src/lib/kv.svelte.js`（底层存入 `settings.ui`，落盘至 `<config_dir>/settings.json`，支持多窗口同步与备份还原）；仅 `settings.svelte.js` 与 `kv.svelte.js` 内部可将 `localStorage` 用作零闪烁启动缓存或旧数据一次性迁移。

## 跨流程联动与发版前防雷规范
- **元数据与文件生命周期联动**：凡改动涉及文件夹库文件增删改或 `.meta.json`（标题、别名、属性、排序）的读写，必须同步核查并保持「回收站删除/恢复、重命名/移动、增量索引更新（不得把轻量元数据保存误判为外部改动而弹出打断式全量重索引提示）」三条链路一致。
- **操作反馈与状态刷新分离**：异步操作（如 Git 拉取/提交/推送、导入导出、索引）在 `catch` 捕获错误后如需刷新视图状态，**禁止**刷新函数覆盖或清空本次操作的错误提示；后台检查（如 `git fetch`）失败时不得静默吞错。
- **外部命令组合必须写多步闭环测试**：涉及 Git 等外部命令组合（`clone` / `fetch` / `pull` / `push`）或目录归属清理（解绑删除本地目录）的改动，需用真实临时目录编写跨步骤回归测试，避免单步正确而组合失败。
