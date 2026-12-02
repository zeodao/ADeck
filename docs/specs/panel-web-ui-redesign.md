# `panel-web` 控制台美化、双语与交互升级实施 Spec（UI Redesign Wave）

> **模块定位**：将 `packages/panel-web`（Decision Web Console）从生产加固阶段（`#29`/`#30`）的"基础可用样式"全面升级为产品级 **Precision Mission Control（精密指挥台）**——具备深浅双主题（Dark-first + Light 切换）、中英文双语（`en` / `zh-CN`）、移动端单手审批适配、现代化拓扑与核查可视化、以及 Phase 2 极速键盘流与可缩放 DAG 画布。  
> **前置基线**：本波次（工票 `#33`–`#38`）严格承接生产加固波次 `#29`（`FIX-T9`）与 `#30`（`FIX-T10`），不与加固波次产生任何文件或契约冲突。  
> **前端施工标准**：本仓库已安装 [modern-web-guidance](file:///home/zd/panel/.agents/skills/modern-web-guidance/SKILL.md) 技能。所有实施 `#33`–`#38` 的 Agent 在编写 HTML/CSS/DOM 交互前**必须**优先检索并遵循该技能的 **Baseline 2024** 现代 Web 平台最佳实践。  
> **关联文档**：[GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [m5-panel-web.md](file:///home/zd/panel/docs/specs/m5-panel-web.md) · [production-hardening-and-fixes.md](file:///home/zd/panel/docs/specs/production-hardening-and-fixes.md) · [architecture.md](file:///home/zd/panel/docs/architecture.md) · `docs/adr/0001`–`0013`

---

## 1. Problem Statement & Goals

在完成 `#29`/`#30` 后，`panel-web` 已具备完整四阶段闭环与基础可读样式，但在长时间、多项目并行的真实 Commander 工作流中仍有五大体验瓶颈：

1. **视觉层次扁平、信噪比不足**：壳层单列平铺导航、项目/需求选择器与业务视图，缺少清晰的空间层级、未决数量角标、SSE 实时脉动反馈与优先级视觉梯度，难以在 3 秒内扫出“最值得拍板的卡点”。
2. **高密度决策页阅读负荷重**：
   - `SpecStudio` Stage 1 的基线模块树、技术栈与 Brief 表单竖向长排；Stage 2 的 Reality Check 计数、结论正文、`Adopted`/`Rejected` 证据、开放问题与 `TicketDAGDraft` 编辑器缺少视觉锚点与固定决策操作栏，用户需要反复上下滚动确认是否可冻结。
   - `PipelineDagBoard` 仅以普通纵向列表呈现拓扑层级，缺少直观的依赖连线、上下游阻塞链路高亮、持锁（`IntegrationMergeLock`）动态提示，以及 Stage 4 `AcceptanceBundle` 的可视化 Diff stat 条与契约签名对比。
3. **缺少深浅双主题与双语支持**：开发者在暗色 IDE/终端旁值守需要护眼深色主题，白天长文审阅 Stage 2 `ComparisonReport` 又需要高可读浅色主题；同时中文母语开发者在保持 [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) 规范术语的前提下需要无障碍的中英文双语切换。
4. **移动端快速拍板体验薄弱**：离开工位时用手机打开 `AttentionInbox` 处理 `Tier 1` / `Tier 2` 卡点，缺乏响应式底栏导航与单手友好的触控目标。
5. **高频操作缺少键盘流与大型 DAG 导航能力（Phase 2）**：重度用户需要 `Cmd+K` 全局命令面板、`j`/`k` + 数字键极速审批、以及面向多票据复杂图的缩放/平移 DAG 画布。

### 明确的设计演进声明（对 `D-H5` 零依赖样式的显式升级）

* `docs/specs/production-hardening-and-fixes.md` §D-H5 在 `#29` 中要求零依赖的基础 `src/styles.css` 以最快解除 P0-11 阻塞；
* 本美化波次（`#33` 起）**显式升级**样式与前端能力栈：引入成熟社区库（Tailwind CSS v4、`lucide-react`、`i18next`/`react-i18next`，以及 Phase 2 的 `cmdk`、`@xyflow/react`、`@dagrejs/dagre`），并结合 `modern-web-guidance` 原生 Web 平台原语（`<dialog>`、`popover`、`light-dark()`、Container Queries、`<details>`）。
* **离线与自包含保证依然维持**：不依赖任何外链 CDN 字体或图标（全部打包进 `packages/panel-web/dist`），`panel-hub` 静态托管（`PANEL_HUB_WEB_DIST`）在完全离线/内网环境中 100% 正常工作。
* **零源码红线依然维持**：任何视图（含 Stage 2 `rejected_from_mcp` 与 Stage 4 `AcceptanceBundle`）均严禁展示业务实现源码，仅渲染 `<REPO_ROOT>` 脱敏路径、行号、Diff 统计与公开契约签名。

---

## 2. Visual Design System（Precision Mission Control）

### 2.1 美学定位与主题机制
* **风格基调**：Precision Mission Control（精密指挥台），参照 Linear / Raycast / Vercel Dashboard 的低噪点、克制高对比、1px 精细边界与数据等宽对齐质感。
* **双主题架构（遵循 `modern-web-guidance` `dark-mode` & `dark-mode-toggle` 指南）**：
  * `packages/panel-web/index.html` 的 `<head>` 声明 `<meta name="color-scheme" content="light dark">` 并紧跟极简同步防 FOUC 内联脚本（包在 `try/catch` 中），读取 `localStorage.getItem("panel-color-scheme")`：
    * 未设置时，为体现 **Dark-first** 指挥台定位，首屏解析为 `dark`（同时支持用户显式切换 `dark` / `light` / `system` 三态或两态回退系统）。
  * CSS `:root` 保持基础 `color-scheme: light dark;`，并通过 `:root:has(> head > meta[name="color-scheme"][content="dark"])` 与 `[content="light"]` 反射覆写（详见 `dark-mode-toggle` 指南），并监听 `window` 的 `storage` 事件实现多标签页同步。
  * 所有颜色语义 Token 均采用 CSS `light-dark(var(--raw-light), var(--raw-dark))`（定义在 `src/styles/tokens.css` 并桥接到 Tailwind v4 `@theme`），确保原生控件、滚动条（`scrollbar-color` — **严禁对其加 `transition`**，规避 WebKit 闪烁缺陷）和所有组件一步切换。

### 2.2 语义色板 Token（Dark / Light）

| Token | 语义用途 | Dark 基准值 | Light 基准值 |
| :--- | :--- | :--- | :--- |
| `--surface-canvas` | 应用主背景画布 | `#0B0D12` | `#F7F8FA` |
| `--surface-panel` | 侧边栏 / 顶栏 / 主卡片底面 | `#12151E` | `#FFFFFF` |
| `--surface-elevated` | 悬浮卡片 / 弹出层 / 表头 | `#191D28` | `#F1F3F7` |
| `--surface-subtle` | 浅层嵌套区 / 代码块底色 | `#141824` | `#EBEEF5` |
| `--border-subtle` | 默认 1px 分隔线 | `#232838` | `#E2E6EF` |
| `--border-strong` | 聚焦/悬停/强分隔边界 | `#343C52` | `#C7CEDA` |
| `--text-primary` | 标题、正文、核心结论 | `#F1F5F9` | `#0F172A` |
| `--text-secondary` | 辅助描述、表格次要列 | `#94A3B8` | `#475569` |
| `--text-muted` | 元数据、时间戳、占位符 | `#64748B` | `#64748B` |
| `--accent-primary` | 主交互按钮、选中导航、推荐项强调 | `#38BDF8`（Sky/Cyan） | `#0284C7` |
| `--accent-primary-fg` | 主按钮前景色（确保 WCAG AA >= 4.5:1） | `#082F49` | `#FFFFFF` |
| `--status-success` | `Succeeded` / `Verified` / `live` / `+additions` | `#34D399` | `#059669` |
| `--status-warning` | `Tier 2` / `Blocked` / `reconnecting` / WSL 告警 | `#FBBF24` | `#D97706` |
| `--status-danger` | `Failed` / `Conflict` / `Infeasible` / `-deletions` / 吊销 | `#F87171` | `#DC2626` |
| `--status-info` | `Running` / `VerifyingTicket (Phase A)` | `#60A5FA` | `#2563EB` |
| `--status-merge` | `MergingIntegration (Phase B)` / `IntegrationMergeLock` | `#A78BFA` | `#7C3AED` |

### 2.3 排版与数据密度规范
* **无衬线字体栈**：`ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", sans-serif`（零外链，中英混排对齐自然）。
* **等宽字体栈**：`ui-monospace, "JetBrains Mono", "Fira Code", SFMono-Regular, Menlo, Consolas, monospace`，配合 `font-variant-numeric: tabular-nums`，强制应用于：`priority_score`、`retry_count`、耗时、退出码、`head_commit_sha`、`<REPO_ROOT>/path:line`、`PANEL_SESSION_ID`、`Node Token`、命令文本。
* **圆角与层次**：大容器 `12px`、卡片 `10px`、按钮与输入框 `8px`、徽章 Pill `9999px`；Dark 模式依赖 1px 边框 + 表面亮度阶梯而非重阴影，Light 模式辅以极轻 `0 1px 2px rgb(15 23 42 / 0.05)`。

---

## 3. Modern Web Platform 约束（`modern-web-guidance` Baseline 2024）

* **目标基线**：**Baseline 2024**（现代桌面/移动 Chromium、Firefox、Safari；允许采用已进入 Baseline 的现代原生平台能力，对有限支持属性按指南做好渐进增强与优雅降级）。
* **必遵规则（施工 Agent 编码前需检索 `.agents/skills/modern-web-guidance` 对应指南）**：
  1. **原生叠加层分工明确（`dialog.md`）**：
     - 阻塞式确认（吊销 Worker Token 二次确认、中止托管会话确认、Phase 2 `Cmd+K` 模态命令面板、Tier 2 键盘快捷二次确认）：使用原生 `<dialog>` + `.showModal()`。**严禁**手写 `role="dialog"`、`aria-modal`、手写焦点陷阱或 `body { overflow: hidden }`；必须通过 `dialog:modal { overscroll-behavior: contain; }` + `dialog::backdrop { overflow: hidden; overscroll-behavior: contain; }` 阻止背景滚动穿透；`display` 样式必须限定在 `dialog[open]` 上；关闭时重置 `dialog.returnValue = ""`。
     - 轻量非阻塞提示（快捷键速查表、上下文帮助提示）：使用语义元素 + `popover` 属性（顶层渲染，零 `z-index` 冲突），**严禁**在同一元素上混用 `popover` 与 `.showModal()`。
  2. **原生折叠展开**：`VerifyReport` 的 `log_tail` 与 `SpecStudio` 的 `Raw Proposals` 均优先使用原生语义元素（`<details>` / `aria-expanded` 区域），结合现代 CSS 平滑呈现并尊重 `@media (prefers-reduced-motion: reduce)`。
  3. **容器查询（Container Queries）**：卡片组件（`AttentionCard`、`TicketNode`、`ProposalView`）优先使用 `@container` 响应父容器宽度（而非仅依赖视口媒体查询），确保侧边栏展开/折叠与移动端切换时排版自洽。
  4. **无障碍与表单语义**：保持 100% 原生 `<button>`、`<a>`、`<label htmlFor>`、`<fieldset><legend>`、`role="alert"`、`role="status"`、`aria-live="polite"`，焦点环（`:focus-visible`）在深浅双主题下均有 `>= 3:1` 对比度。
  5. **现代扫描体检**：Agent 可在联网环境下可选运行 `npx -y modern-web-guidance@latest search "<query>"` 检索指南（离线 `verify_cmds` 不强依赖联网命令）。

---

## 4. Technology Stack & Dependencies

### Phase 1（`#33` 引入）
* `tailwindcss`（v4） + `@tailwindcss/vite`：在 `vite.config.ts` 注册插件，配合 `src/styles/tokens.css` 的 `@theme` 与语义变量实现原子类与自定义组件层协作。
* `lucide-react`：统一线宽（`strokeWidth={1.75}`）的清晰图标体系（导航、状态、杠杆、锁、主题、语言、复制、展开等）。
* `i18next` + `react-i18next`：双语管理与插值/复数支持，通过 `src/i18n/types.ts` 声明 `CustomTypeOptions` 实现编译期翻译 key 强类型检查。

### Phase 2（`#37`、`#38` 按需引入）
* `#37`：`cmdk`（包裹在原生 `<dialog>` 模态容器中，提供模糊过滤、键盘上下导航与分组命令）。
* `#38`：`@xyflow/react` + `@dagrejs/dagre`（工业级可缩放/平移/小地图 DAG 拓扑画布与自动层级排布）。

---

## 5. 双语（i18n）与领域术语纪律

1. **语言探测与持久化**：
   * 首次加载按以下优先级解析初始语言：`localStorage.getItem("panel-locale")` → `navigator.language`（以 `zh` 开头解析为 `"zh-CN"`，其余回退 `"en"`）。
   * 该策略保证中文浏览器开箱即用中文，同时 Vitest（jsdom）与 Playwright 默认 `en-US` 自动运行在英文下，**既有英文单测与 E2E 零破坏**。
   * 侧边栏/顶栏提供一键 `EN / 中文` 切换器，切换后实时刷新 `<html lang="...">` 并持久化到 `localStorage`。
2. **术语保留规范（严格遵循 `GLOSSARY.md`）**：
   * 以下规范协议/架构符号在中文界面中**保持英文原名**（可辅以中文说明）：`Fast-Track`、`Quick Batch`、`IntegrationMergeLock`、`Phase A` / `Phase B`、`Tier 1` / `Tier 2`、`PANEL_SESSION_ID`、`Node Token`、`Stage 1`–`Stage 4`、`WorkerProposal`、`McpProposal`、`AcceptanceBundle`、`ContractDiffSummary`。
   * 导航名称、动作按钮、状态标签、空态提示、表单标签、错误提示、帮助文本均提供自然流畅的中英双语词典（`src/i18n/locales/en.ts` 与 `src/i18n/locales/zh-CN.ts`）。
   * 既有测试兼容护栏：英文词典的按钮名、标题名、空态句式与标签文案**严格对齐**现有 Vitest / Playwright 断言（如 `"Administrator login"`, `"Attention Inbox"`, `"Spec Studio"`, `"Pipeline DAG"`, `"Fleet Monitor"`, `"Worker Tokens"`, `"Approve & Freeze Spec"`, `"Sign-off & Merge"`, `"Unlocks N downstream tickets"` 等）。

---

## 6. Shell & 5 Core Views Redesign Blueprint

### 6.1 工作台壳层（`App.tsx` & `components/layout/`）
* **桌面端（`>= 768px`）**：
  * **左侧可折叠侧边栏**（展开 `228px` / 折叠 `64px` 图标栏，状态持久化 `localStorage`）：
    * 顶部：Panel 品牌标识 + 折叠按钮；
    * 主导航（5 视图，保留 `nav[aria-label="Views"]` 与 `aria-pressed`）：
      * `Attention Inbox`（右侧高亮未决 `Open` 卡片计数角标，有 `Tier 2` 卡片时附加琥珀色呼吸点）
      * `Spec Studio`
      * `Pipeline DAG`
      * `Fleet Monitor`（右侧显示当前活跃 Agent 会话数角标）
      * `Worker Tokens`
    * 底部：主题切换器（Dark / Light / System）、语言切换器（`EN` / `中文`）、当前登录用户名（`Signed in as <strong>{username}</strong>` 仅此一处）与登出按钮。
  * **顶部紧凑上下文栏（Topbar，`56px` 高）**：
    * 左侧：`RequirementPicker`（`Project` 选择器 + `Requirement` 选择器 + `+ New Brief` 快捷按钮，保留 `data-testid="requirement-picker"` 与既有 `<label>`/`id`）；
    * 右侧：Phase 2 `Cmd+K` 搜索触发芯片（Phase 1 预留槽位）、SSE 连接状态胶囊（`live` 翠绿呼吸点 / `reconnecting` 琥珀脉冲 / `offline` 绯红，保留 `data-testid="connection"`）。
* **移动端（`< 768px`）**：
  * 左侧边栏收敛为**底部固定 5-Tab 导航栏**（带未决角标，触控高度 `>= 48px`，适配 `env(safe-area-inset-bottom)`）；
  * 顶栏单行精简展示品牌/上下文切换、连接指示点与主题/语言快捷图标，确保 390px 视口零横向溢出。
* **启动加载与故障态**：精致的居中 Skeleton / 故障卡片（保留 `data-testid="bootstrap-error"`、`role="alert"` 与 `Try again` 按钮）。

### 6.2 `AttentionInbox.tsx`（默认首屏 · ROI 优先级决策流）
* **顶部聚合 Quick Batch 条**：使用强调边框 + 浅电青底面置顶聚合，清晰展示同构 `Tier 1` 卡片数、可选审批选项、勾选剔除列表（每条展示标题与问题摘要）与醒目 `Approve Batch (N)` 主按钮。
* **优先级视觉梯度卡片（`ol.inbox-cards`）**：
  * 左侧 3px 状态色条按风险/紧迫度分层（`Tier 2` 琥珀、`Stage 4` 紫、`Stage 2` 电青、`Stage 3` 蓝、`Degraded` 红）；
  * 卡片头部：`card.title` + 醒目数值徽章 `Unlocks N downstream tickets`（`N > 0` 时高对比高亮）+ 优先级分值 Pill + 阶段标签 + `Tier 1/2` 标签 + 动态刷新等待时长；
  * 卡片中段：清晰可读的问题正文（支持行内 `` `code` `` 片段高亮）+ 跳转审查按钮（`Inspect` 直达对应 `SpecStudio` / `PipelineDagBoard`）；
  * 卡片底部操作区：推荐选项（`data-recommended="true"`）以高对比主按钮样式 + `Recommended` 徽标置首突出，其余选项为清晰次级按钮，悬停/聚焦显示选项说明；移动端选项自动纵向全宽排布方便拇指点击。
* **空态**：极简指挥台 "All clear" 视觉插画图标 + 保留英文空态句式。

### 6.3 `SpecStudio.tsx`（Stage 1 基线定界 + Stage 2 结论优先审阅）
* **Stage 1（桌面双栏 `grid-cols-1 lg:grid-cols-12`）**：
  * 左栏（5 列）：`RepoBaselineFacts` 信息卡——可交互勾选的 `module_topology` 卡片列表（带依赖标签 Chip）、`tech_stack` 徽章组、`build_and_test_cmds` 等宽命令列表；
  * 右栏（7 列）：`RequirementBrief` 表单卡（Title、Goal、Constraints 多行输入、`Fast-Track` 卡片式开关 + 清晰无内部文档泄露的说明文案、主按钮 `Freeze brief & start Stage 2`）。
* **Stage 2 顶部状态条**：醒目的 `Round N · <substate>` 进度胶囊（运行态带柔和脉动图标）+ `FailedDegraded` / Worker 会话失败时的高危恢复横幅（`Retry MCP` / `Degrade to Single Proposal` / `Retry Stage 2 Session`）。
* **Stage 2 结论优先主阅读区（`wait_decision`）**：
  1. **Reality Check KPI 仪表条**：横向等宽指标卡（`Verified` 翠绿、`Conflict` 绯红、`Infeasible` 绯红、`Missing dep` 琥珀、`Adopted from MCP` 电青、`Open questions` 靛蓝），数字采用大号 `tabular-nums`。
  2. **Synthesized Proposal 主卡片**：清晰分区排版（Understanding、Interface & Data Flow、UX / Interaction Design、Architecture Changes 列表、Assumptions 带 provenance 徽章、Risks & Mitigations 对照列表、Estimated Scope 摘要条）。
  3. **Adopted vs Rejected 双栏证据对比**：左栏翠绿边 `Adopted from MCP` 卡片，右栏绯红边 `Rejected from MCP` 卡片，每条拒绝项均以醒目等宽徽标高亮 `<REPO_ROOT>/path:line` 源码证据引用。
  4. **Open Questions 决策卡**：每题独立卡片，必填项带 `required` 警示徽章，单选选项做成大面积可点击卡片组，回答完成后实时变绿打勾。
  5. **结构化 `TicketDAGDraft` 编辑器**：将每张草稿工票呈现为结构化卡片（ID、Title、`depends_on` 依赖芯片、等宽多行 `owned_paths` 与 `verify_cmds` 编辑区），实时内联展示客户端校验错误（如空 `verify_cmds` 或循环依赖）。
  6. **页内展开双栏 Raw Proposals**：点击 `Show raw proposals` / `Hide raw proposals` 在 `#raw-proposals` 内以双栏并排（`WorkerProposal` | `McpProposal`）+ `mcp_steelman_strengths` 卡片展开。
  7. **底部吸顶决策栏（Sticky Decision Bar）**：固定在阅读区底部，实时显示阻断原因（`data-testid="approve-gate"`）或“已就绪可冻结”绿灯、主按钮 `Approve & Freeze Spec`，以及可折叠/展开的打回反馈区（`Feedback for the next round` + `Reject & Re-Explore (Round + 1)` + `Refine MCP Solution (Round + 1)`）。

### 6.4 `PipelineDagBoard.tsx`（Stage 3 拓扑泳道 + Stage 4 验收台）
* **顶部总览头**：项目名 + 阶段徽章 + 当前 Brief 标题 + 工票完成进度条（如 `4 / 6 Succeeded`）+ 醒目 `IntegrationMergeLock` 状态胶囊（持锁时紫色脉动高亮 `held by T2`）。
* **Phase 1 拓扑泳道 + 轻量 SVG 依赖连线（`src/components/dag/DagSwimlanes.tsx`）**：
  * 横向多列泳道（`Layer 0` → `Layer k`，保留 `data-testid="dag-layer-0"` 等与 `data-testid="ticket-node-<id>"`），桌面横向平铺可滚动、移动端自动纵向堆叠；
  * 底层叠加自适应 SVG 贝塞尔连线层（通过 `ResizeObserver` 计算节点锚点，渲染 `depends_on` 有向连线与箭头）；
  * **交互高亮**：Hover 或聚焦任意工票节点时，高亮其全部上游前置与下游被阻塞节点及对应连线，适度淡化无关节点；
  * 每张工票卡片清晰呈现：`ticket_id` 等宽徽章、Title、带图标的状态胶囊（8 种 `TicketStatus` 专属色）、`retry N / M` 进度标签（`retry_count > 0` 琥珀提示）、持锁时顶部紫色脉冲边 + `IntegrationMergeLock` 徽章、`after ...` 依赖标签。
* **Stage 4 Acceptance 验收区（`data-testid="stage4"`）**：
  * 分支与提交信息条（`integration_branch` @ `head_commit_sha`）；
  * **Files changed 表**：每行附带可视化红绿比例条（`+additions` 翠绿 / `-deletions` 绯红，等宽对齐）；
  * **Public contract changes 表**：按变更类型（added / modified / removed）着色，`before_signature → after_signature` 使用等宽代码块清晰对比；
  * **Verification 报告组**：按工票与 Global 分组卡片，每条命令带通过/失败状态图标、退出码胶囊、耗时，以及原生 `<details>` 美化折叠的等宽 `log_tail` 终端风格面板；
  * **底部签收操作区**：可编辑 `target_branch` 输入框 + `Sign-off & Merge` 主按钮 + `Accept & Tag` 次级按钮。

### 6.5 `FleetMonitor.tsx` & `AuthAndTokens.tsx`
* **`FleetMonitor`**：
  * 顶部醒目 **WSL `/mnt/*` 9P 性能告警横幅**（琥珀/红高对比警告图标 + 路径与修复指引）；
  * **Managed Sessions** 与 **Unmanaged Terminal Sessions** 分区卡片/高可读数据表，使用视觉强区隔徽标（托管：电青/靛蓝盾牌图标；非托管：中性灰终端图标），状态列带实时呼吸灯（`running` 绿、`awaiting_human` 琥珀脉冲、`idle` 灰）；
  * 托管行内置平滑展开的 `Inject Feedback` 输入区与基于原生 `<dialog>` 确认的 `Abort Session` 按钮。
* **`AuthAndTokens`**：
  * **Login 屏**：全屏居中精密登录卡片（品牌标识、柔和径向环境光晕背景、清晰输入框焦点态、无障碍错误横幅）；
  * **Worker Tokens 控制台**：顶部“签发新 Node Token”卡片；签发后弹出高辨识度“仅展示一次”安全提示卡（等宽 Token 展示框 + 一键 `Copy` 动态反馈 + `Stored it` 确认按钮）；底部 Worker 列表与基于原生 `<dialog>` 或清晰行内二次确认的 `Revoke` 流程 + 项目注册/重绑 Worker 区块。

---

## 7. Phase 2 极速交互增强（`#37`、`#38`）

### `#37` 全局 `Cmd+K` 命令面板 & `AttentionInbox` 键盘流审批
* **`Cmd+K` / `Ctrl+K` 命令面板**：基于 `cmdk` + 原生 `<dialog>.showModal()` 渲染；支持模糊搜索并执行：切换 5 个视图、切换任意 Project / Brief、触发 `+ New Brief`、切换深浅主题、切换中英文、展开/折叠侧边栏。
* **`AttentionInbox` 键盘流**（输入框聚焦时自动静默，不劫持正常打字）：
  * `j` / `k`（或 `↓` / `↑`）：在卡片间移动当前选中焦点环并平滑滚动到可视区；
  * `1`–`9`：触发当前焦点卡片的第 N 个选项——对 `Tier 1` 直接提交，对 **`Tier 2` 高危卡片强制弹出原生 `<dialog>` 二次确认框**（默认聚焦安全取消按钮，防误触）；
  * `Enter`：触发当前卡片的 `Inspect` 跳转；
  * `?`：通过原生 `popover` 浮层展示中英文双语快捷键速查表。

### `#38` `PipelineDagBoard` 交互式缩放/平移 DAG 画布
* 在 `PipelineDagBoard` 提供 **Swimlanes（泳道） / Canvas（交互画布）** 视图模式切换（默认或记忆用户选择，保留全部 `data-testid` 兼容性）；
* Canvas 模式基于 `@xyflow/react` + `@dagrejs/dagre` 自动计算无交叉分层布局，复用与泳道一致的工票状态节点卡片，支持滚轮缩放、鼠标拖拽平移、`Fit to View`、缩放比例控制、小地图（MiniMap）与实时 SSE 状态更新。

---

## 8. Testing & Visual Regression Strategy

### 8.1 自动化测试护栏（零回归）
* **Vitest 单元测试（`pnpm --filter panel-web test:unit`）**：所有既有视图/壳层/Store 测试 100% 通过；新增 i18n 探测与切换测试、主题切换与 `storage` 同步测试、SVG 依赖边与 Hover 链路测试、键盘流与 `Cmd+K` 测试、DAG 画布交互测试。
* **Playwright E2E（`pnpm --filter panel-web test:e2e`）**：
  * 全部既有 4 个 E2E 套件零回归；
  * 新增行为与布局约束断言：Dark ↔ Light 主题切换及刷新持久化、`en` ↔ `zh-CN` 语言切换、桌面 `1440×900` 与移动 `390×844` 零横向溢出（`document.documentElement.scrollWidth <= window.innerWidth`）、侧边栏折叠、原生 `<dialog>` Esc 关闭与焦点返回。

### 8.2 Playwright 视觉回归快照矩阵（`toHaveScreenshot()`）
* **环境与稳定性配置**（`playwright.config.ts`）：
  * 固定 Linux Chromium 渲染，冻结固定时间戳（`MockHub` 注入确定性 `now`），禁用动画（`animations: "disabled"`），容差 `maxDiffPixelRatio: 0.015`；
  * 在 `packages/panel-web/package.json` 增加 `"test:e2e:update-snapshots": "playwright test --update-snapshots"`；
  * 单元测试 `test:unit` 与 E2E / 快照 `test:e2e` 职责清晰分离。
* **14 张精简高信号基线快照矩阵**：
  1. `login-dark-desktop.png`（Login 居中卡片，1440×900 Dark）
  2. `inbox-dark-desktop.png`（AttentionInbox 含 Quick Batch + Tier 1/2 卡片，Dark）
  3. `inbox-light-desktop.png`（AttentionInbox，Light）
  4. `inbox-zh-desktop.png`（AttentionInbox，中文 `zh-CN` Dark）
  5. `inbox-dark-mobile.png`（AttentionInbox，390×844 移动端含底部导航栏）
  6. `spec-stage1-dark-desktop.png`（SpecStudio Stage 1 左右双栏，Dark）
  7. `spec-stage2-dark-desktop.png`（SpecStudio Stage 2 结论优先 + Sticky Bar，Dark）
  8. `spec-stage2-light-desktop.png`（SpecStudio Stage 2，Light）
  9. `dag-stage3-stage4-dark-desktop.png`（PipelineDagBoard 泳道 + SVG 连线 + 持锁 + Stage 4 Bundle，Dark）
  10. `fleet-wsl-warning-dark-desktop.png`（FleetMonitor 托管/非托管 + WSL 告警横幅，Dark）
  11. `tokens-issued-dark-desktop.png`（AuthAndTokens 签发一次性 Token 卡片 + Worker 列表，Dark）
  12. `command-palette-dark-desktop.png`（Phase 2 `#37`：`Cmd+K` 模态命令面板，Dark）
  13. `inbox-shortcuts-popover-dark.png`（Phase 2 `#37`：快捷键速查 Popover，Dark）
  14. `dag-canvas-dark-desktop.png`（Phase 2 `#38`：`@xyflow/react` 交互式 DAG 画布 + 小地图，Dark）

---

## 9. Out of Scope

* 后端 `panel-hub` / `panel-worker` / `panel-protocol` 协议或接口变更（所有数据完全复用 `#21`–`#30` 既定 REST & SSE 契约）。
* 浏览器内嵌代码编辑器 / 私有源码内容展示（严格遵守零源码展示红线）。
* 外链 Google Fonts / 外部 CDN 资源（保持 100% 离线自包含静态构建）。
* 多租户权限系统或用户自定义色板编辑器。

---

## 10. Ticket Breakdown & Wave Dependency Graph（`#33`–`#38`）

```mermaid
flowchart LR
    T29["#29 FIX-T9"] --> T30["#30 FIX-T10"]
    T30 --> T33["#33 UI-T1: Design System, Tailwind v4, i18n & Visual Harness"]
    T33 --> T34["#34 UI-T2: Shell Workbench & AuthAndTokens"]
    T33 --> T35["#35 UI-T3: AttentionInbox & SpecStudio"]
    T33 --> T36["#36 UI-T4: PipelineDagBoard (Swimlanes+SVG) & FleetMonitor"]
    T34 --> T37["#37 UI-T5 (Phase 2): Cmd+K Palette & Inbox Keyboard Flow"]
    T35 --> T37
    T36 --> T38["#38 UI-T6 (Phase 2): Interactive Zoom/Pan DAG Canvas"]
    T37 --> T38
```

### 并发互斥矩阵（Wave Ownership Disjointness）

| 波次 | 编号 | 代号 | 依赖 | 独占 `owned_paths` 边界（同波次 100% 互斥） |
| :-: | :-: | :--- | :--- | :--- |
| **Phase 1 · W1** | **33** | `UI-T1` | `29, 30` | `packages/panel-web/package.json`, `pnpm-lock.yaml`, `packages/panel-web/vite.config.ts`, `packages/panel-web/index.html`, `packages/panel-web/playwright.config.ts`, `packages/panel-web/src/styles.css`, `packages/panel-web/src/styles/**`, `packages/panel-web/src/i18n/**`, `packages/panel-web/src/components/ui/**`, `packages/panel-web/src/lib/theme.ts`, `packages/panel-web/src/index.tsx`, `packages/panel-web/test/i18n.test.ts`, `packages/panel-web/test/theme.test.ts` |
| **Phase 1 · W2** | **34** | `UI-T2` | `33` | `packages/panel-web/src/App.tsx`, `packages/panel-web/src/components/layout/**`, `packages/panel-web/src/views/AuthAndTokens.tsx`, `packages/panel-web/test/App.test.tsx`, `packages/panel-web/test/AppNavigation.test.tsx`, `packages/panel-web/test/AuthAndTokens.test.tsx`, `packages/panel-web/e2e/auth-and-navigation.spec.ts`, `packages/panel-web/e2e/auth-and-navigation.spec.ts-snapshots/**` |
| **Phase 1 · W2** | **35** | `UI-T3` | `33` | `packages/panel-web/src/views/AttentionInbox.tsx`, `packages/panel-web/src/views/SpecStudio.tsx`, `packages/panel-web/src/components/spec/**`, `packages/panel-web/test/AttentionInbox.test.tsx`, `packages/panel-web/test/SpecStudio.test.tsx`, `packages/panel-web/e2e/attention-inbox.spec.ts`, `packages/panel-web/e2e/attention-inbox.spec.ts-snapshots/**`, `packages/panel-web/e2e/spec-studio.spec.ts`, `packages/panel-web/e2e/spec-studio.spec.ts-snapshots/**` |
| **Phase 1 · W2** | **36** | `UI-T4` | `33` | `packages/panel-web/src/views/PipelineDagBoard.tsx`, `packages/panel-web/src/views/FleetMonitor.tsx`, `packages/panel-web/src/components/dag/**`, `packages/panel-web/test/PipelineDagBoard.test.tsx`, `packages/panel-web/test/FleetMonitor.test.tsx`, `packages/panel-web/e2e/pipeline-dag-and-fleet.spec.ts`, `packages/panel-web/e2e/pipeline-dag-and-fleet.spec.ts-snapshots/**` |
| **Phase 2 · W3** | **37** | `UI-T5` | `34, 35` | `packages/panel-web/package.json`, `pnpm-lock.yaml`, `packages/panel-web/src/components/command/**`, `packages/panel-web/src/lib/keyboard.ts`, `packages/panel-web/src/App.tsx`, `packages/panel-web/src/views/AttentionInbox.tsx`, `packages/panel-web/src/i18n/**`, `packages/panel-web/test/CommandPalette.test.tsx`, `packages/panel-web/test/AttentionInbox.test.tsx`, `packages/panel-web/e2e/keyboard-and-command.spec.ts`, `packages/panel-web/e2e/keyboard-and-command.spec.ts-snapshots/**` |
| **Phase 2 · W4** | **38** | `UI-T6` | `36, 37` | `packages/panel-web/package.json`, `pnpm-lock.yaml`, `packages/panel-web/src/components/dag/DagCanvas.tsx`, `packages/panel-web/src/components/dag/dag_layout.ts`, `packages/panel-web/src/views/PipelineDagBoard.tsx`, `packages/panel-web/src/i18n/**`, `packages/panel-web/test/DagCanvas.test.tsx`, `packages/panel-web/e2e/dag-canvas.spec.ts`, `packages/panel-web/e2e/dag-canvas.spec.ts-snapshots/**` |

> **关键设计**：在 **Phase 1 · W2** 中，`#34`、`#35`、`#36` 的 `owned_paths` 100% 严格互斥，可 3 路并行施工；`#33` 一次性提供 `ThemeProvider`、`i18n` 实例、所有 Phase 1 中英文完整词典（供 `#34`/`#35`/`#36` 直接消费，无需回改 `src/i18n/**`）与共享 UI 原语，彻底杜绝 W2 并行冲突。Phase 2 的 `#37` 与 `#38` 串行执行，避免 `package.json`、`pnpm-lock.yaml` 与 `src/i18n/**` 产生锁文件冲突。
