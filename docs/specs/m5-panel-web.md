# M5 `panel-web` 模块实施 Spec、工票拆解与验收标准

> **模块定位**：面向人类的 TypeScript B/S 统一决策面板与全局态势感知台（`packages/panel-web`），严格围绕“低认知负荷、结论优先、按 ROI 决策（Human-on-the-Loop）”设计。  
> **依赖边界**：直接引用 `panel-protocol`（M1）自动导出的 TypeScript 类型（`.d.ts`）；通过 REST API + SSE 与 `panel-hub`（M2）交互；**不直接连接 `panel-worker` 或 `solution-mcp`**。  
> **关联文档**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [m2-panel-hub.md](file:///home/zd/panel/docs/specs/m2-panel-hub.md) · [ADR-0020](file:///home/zd/panel/docs/adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md) · [ADR-0023](file:///home/zd/panel/docs/adr/0023-acceptance-guide-projection-and-ledger-unseal.md) · [ADR-0024](file:///home/zd/panel/docs/adr/0024-archive-driven-worktree-reclamation-and-subagent-convergence.md) · [ADR-0025](file:///home/zd/panel/docs/adr/0025-action-deck-taxonomy-gesture-invariants-and-custom-decision-directives.md)
>
> > **ADR-0020 状态说明**：`GrillReviewPanel` 已升级为多轮自然语言对话工作台（取代 `OpenQuestionPicker`），`SpecSnapshotGatePanel` 提供只读 `spec.md` / 工票 / `domain_doc_diff` 审阅冻结与退回修改，且 `AttentionInbox` 对 `stage2_grill` / `stage2_spec_gate` 实施防盲点保护；旧版 `ReportPanel` 仅在查看无 `spec_snapshot` 的历史轮次时回退保留。

> > **ADR-0023 状态说明（`AcceptanceGuideCard` 与双端展示）**：新增统一组件 `AcceptanceGuideCard`（`DisclosureCard` + `ExpandableMarkdown`，`maxCollapsedHeightPx = 320`，无嵌套 `overflow-y-auto` 滚动容器），将 `ImplementFlowLedgerSnapshot.acceptance_guide_excerpt` 中的 GFM 任务列表项（`- [ ]` / `- [x]`）渲染为纯客户端可交互复选框，勾选进度按 `panel-acceptance-guide:<brief_id>:<head_key>` 存入 `localStorage`（`head_key` 取 `AcceptanceBundle.head_commit_sha` 或 `ledger.integration_branch`，存储不可用时降级为内存态），`meta` 区显示 `已验 k/N`（`N = 0` 时隐藏）；卡片内通过局部 CSS `.panel-acceptance-guide` 将 `h1`/`h2` 视觉字号降一级。
> > - `ImplementFlowLedgerPanel`：非空时在 `notes_excerpt` 下方、工票表上方渲染；**仅当** `brief.stage === "implement"` 且 `ledger.state === "complete"` 时默认展开（通过 `key` 保证封账瞬间展开一次而不覆盖后续手动折叠）；进入 `accept` 后默认折叠并提供“去验收页”跳转链接；空或空白时静默隐藏。`PipelineDagBoard` 传给该面板的 `stage` 修正为 `brief?.stage`。
> > - `Stage4Review`：由 `BriefWorkspace`（Accept 标签）与 `PipelineDagBoard` 传入可选 `ledger`。非空时默认展开渲染；**缺失弱提示**（`AlertBanner tone="info"`, `data-testid="stage4-acceptance-guide-empty"`）仅在同时满足 ① `ledger` 存在、② `ledger.state === "complete"`、③ `acceptance_guide_excerpt` 为空/空白、④ 签收卡未只读（`!readOnly`）时渲染，且不阻碍 `Accept & Merge` / `Accept & Tag` / `Reject & Rework`。
> > - **已知行为**：`MarkdownContent` 允许 `http://127.0.0.1:<port>` 渲染为新标签页链接；当 Commander 在非工作站设备（如手机）访问公网 Hub 时，该链接指向访问设备本机，本期不做拦截。

> > **ADR-0024 状态说明（统一归档交互、`WorktreeCleanupFailed` 卡片与 `WorktreeHygiene` 健康检查）**：
> > - 归档确认文案明确声明将同步终止活跃会话/子代理、删除本地 worktrees 并标记 `spec.md` 为 `Closed (Archived)`（不再描述为“仅隐藏列表不触碰本地文件”）；`Brief` 归档与 `Stage 4` 自动归档通过 `BriefArchived` SSE 同步刷新侧栏。
> > - `AttentionInbox` 渲染归档豁免的 `worktree_cleanup_failed` 告警卡片（`notice` 牌堆，不可被一键清空），提供 `Retry Cleanup`（`retry_worktree_cleanup`）与 `Dismiss`（`dismiss_worktree_cleanup`）动作。
>
> > **ADR-0025 状态说明（四卡台重划、统一手势、自由回答与精准确认）**：
> > - `AttentionInbox` 四卡台重划为 `spec`（定界与规格）/ `reply`（提问与回复）/ `accept`（审阅与合入）/ `notice`（通知与告警），完全不再读取 `card.tier` 分流或弹无差别确认框。
> > - 所有四叠顶牌 100% 支持整卡左右滑动（非交互控件区域）：左滑 ≡ `E` 键 ≡ `压入叠底`（零网络请求、零弹窗）；右滑 ≡ 卡面主按钮 ≡ `Enter` 键（拖拽印章显示具体动作动词），多选项/审阅卡统一打开 `DeckContextDrawer`，绝不在卡面暴露或盲拍 `options[0]`；`pi` 回复卡正面补齐一键 `已读` 按钮。
> > - `DeckContextDrawer` 对 `stage3_blocked_question` 与 `unmanaged_human_question` 提供互斥的 `custom_decision` 自由回答输入框（支持 `Ctrl/Cmd+Enter`）；`notice` 列头「一键清空通知」调用 `POST /api/v1/attention-inbox/dismiss-notices`，仅清空纯通知而保留全部运维告警。
> > - 原生 `<dialog>` 二次确认仅在不可逆操作（`accept_and_merge`、`accept_and_tag`、`cancel_brief`、删除卡片）时触发，彻底移除 `0.6s` 长按充能条。
> > - 项目健康检查面板（`ProjectHealthInspection`）展示 `WorktreeHygiene` 告警与脱敏残留路径/分支明细。

---

## Problem Statement

当开发者同时推进多个项目与多个后台 AI 编码 Agent 时，如果管理界面只是把传统的“终端日志流”和“聊天框”搬到网页上，不仅无法减轻负担，反而会加剧注意力碎片化：
1. **首屏缺乏跨项目决策优先级**：用户打开面板时，最需要知道的是“现在哪一件事卡住了最多的下游工票、最值得我花 30 秒拍板”，而不是在十几个项目 Tab 和满屏滚动日志里自己找卡点。
2. **Stage 2 双方案对比阅读负担过重**：如果把 `WorkerProposal` 和 `McpProposal` 两份长篇技术方案直接左右并排平铺在第一屏，人类需要通读数千字自己做 Diff，很快就会产生审美疲劳并退化为“随便盲点批准”。
3. **打回重跑或状态演进时的旧卡片残留**：当 Stage 2 触发 `round + 1` 重跑，或后台工票在 Phase A / Phase B 自动完成自修时，如果前端状态不能通过 SSE 实时增量同步并移除 `Superseded` 旧卡片，用户极易对已经过期的卡片做出错误操作。
4. **Stage 3 并发合流与 Stage 4 验收缺乏结构化态势感知**：在不能泄露私有源码的前提下，用户需要清晰看到 Stage 3 各工票在 DAG 中的依赖解锁进度、哪张工票正在持锁合入集成分支（Phase B），以及 Stage 4 的变更文件统计、公共接口契约签名变更（`ContractDiffSummary`）与全套验证命令证据链（`AcceptanceBundle`）。

---

## Solution

构建强类型、SSE 驱动的 TypeScript 前端控制台 `panel-web`，采用以 **`RequirementBrief`** 为中心的工作台架构与可深链的 hash 路由（`#/inbox`、`#/inbox?brief={brief_id}`、`#/fleet`、`#/tokens`、`#/p/{project_id}/new`、`#/p/{project_id}/b/{brief_id}/{discuss|specify|implement|accept}`、`…/specify?round={n}`）：
1. **强类型 API & SSE 增量状态层（`api/client.ts` & `api/sse_store.ts`）**：100% 绑定 M1 `panel-protocol` 导出的 `.d.ts` 契约，封装带 CSRF 自动注入的 REST 客户端与自动断线重连的 SSE 状态 Store，支持只读 `GET /api/v1/briefs/{brief_id}/rounds` 与 `GET /api/v1/briefs/{brief_id}/rounds/{round}` 历史轮次查询。
2. **导航树与 Attention Inbox 默认首屏（`components/layout/Sidebar.tsx` & `views/AttentionInbox.tsx`）**：
   * 侧栏上区为全局入口（Inbox、Fleet、Tokens），下区为 Project → Brief 两层导航树（展示 `WorkflowStage` 徽章含终态 `cancelled` 与待决卡片数；移动端收起为底部 4-tab + `<dialog>` 抽屉）；
   * 严格按 `priority_score` 降序渲染 `Open` 状态卡片，每张卡片附带可点击的 `project / brief` chip（点击过滤至 `#/inbox?brief={brief_id}`，并在 `QuickBatch` 提交时将隐藏卡片显式加入 `exclude_card_ids`）；
   * 直观展示**解锁杠杆徽章**（如 `解锁下游 6 张工票`）、阶段标签、等待时长与推荐选项高亮，卡片正文与选项描述通过 `<ExpandableMarkdown />` 渐隐折叠渲染；对含 `Q1..Qn` 结构化问题的 `stage2_grill` 卡片智能分流引导至 `Specify` 逐题作答；
   * 收到 `Superseded` 或 `Resolved` SSE 事件时，卡片毫秒级平滑移除。
3. **Brief Workspace 四阶段工作台（`views/BriefWorkspace.tsx`）**：
   * 公共头部统一承载活跃 brief 的「取消需求」动作（`cancelled` 或已完成签收的 `Accept` 时隐藏），顶部四阶段 tab（`Discuss` / `Specify` / `Implement` / `Accept`）支持已完成阶段只读回看与 `cancelled` 终态原地停留；
   * **Discuss（`Stage1Form` / `DiscussReadOnlyView`）**：新建 brief 时加载 `RepoBaselineFacts` 并提供刷新基线按钮，已有 brief 只读展示 `RequirementBrief`；
   * **Specify（`SpecifyTab`、`Stage2Stepper`、`RoundTimeline`、`ReportPanel`、`GrillReviewPanel`、`SpecSnapshotGatePanel`）**：
     1. 顶部 `Stage2Stepper` 实时展示子状态进度与 `SpecQueryDrawer`（答案接入 `<MarkdownContent />`）入口，下方 `RoundTimeline` 支持只读回看任意历史轮次（`?round=N`），并附带可折叠「原始需求 Brief 速览」`DisclosureCard`；
     2. `GrillReviewPanel` 全量接入 `<MarkdownContent />`、历史回合自动折叠与分题就地回复 + 底部居中悬浮汇总坞（含全答强门禁、`localStorage` 草稿持久化与 `ConfirmDialog` 收尾确认）；`SpecSnapshotGatePanel` 提供粘性分区跳转导航、`<UnifiedDiffView />` 彩色领域文档 Diff 与可最小化底部悬浮审批坞；
     3. `ReportPanel` 按结论优先顺序排列：待答问题（`Q1…Qn` 编号与进度）→ `RealityCheckBar` → 综合方案摘要 → 默认折叠的 `TicketDagEditor`（有校验错误时自动展开）→ `DomainDocDraftPanel` → 按 `grill_round` 分组的 `GrillLedgerPanel` → MCP 采纳/拒绝证据 → 原始提案 `DisclosureCard` → Sticky 决策栏。
4. **Implement & Accept（`views/PipelineDagBoard.tsx` & `components/dag/Stage4Review.tsx`）**：
   * `Implement` tab 通过 `ImplementFlowLedgerPanel` 与 Swimlanes/Canvas DAG 渲染 Stage 3 工票执行、崩溃恢复卡与 `IntegrationMergeLock`；
   * `Accept` tab 通过 `Stage4Review` 展示脱敏 `AcceptanceBundle`（`git diff --stat`、`ContractDiffSummary`、`VerifyReport`）、可复制的本地 `git log` / `git diff` 核验命令，以及 **`Sign-off & Merge`** / **`Accept & Tag`** / **`Reject & Rework`**（已签收或已取消时进入只读模式，无产物时展示 `EmptyState`）。
5. **Agent Fleet Monitor & Auth/Token Console（`views/FleetMonitor.tsx` & `views/AuthAndTokens.tsx`）**：
   * 实时区分展示工作电脑上的**托管会话**（带 `PANEL_SESSION_ID`、绑定工票或 Stage 2 轮次）与**非托管终端会话**（`pi` / `OpenCode` / `Antigravity`，展示运行时徽章、`session_label`、脱敏 `<cwd>`、`Idle` 状态与 `>= 1h` 工具耗时告警徽章），支持对托管会话发送实时干预反馈或一键 `AbortSession`（非托管行保持只读禁用）；
   * `AttentionInbox` 支持可空 `brief_id` 非托管卡片、分类筛选 chip（`All` / `Blocking Decisions` / `Alerts & Notices`，并与 `QuickBatch` `exclude_card_ids` 联动）、溯源徽章与 `#/fleet?session={session_id}` 跳转；`Sidebar` 仅在存在活体会话或待决卡片时于底部展示 `Anonymous Project` 并禁止创建 `RequirementBrief`。
   * 提供管理员登录、Worker `Node Token` 签发/一键吊销与 WSL `/mnt/*` 挂载性能告警横幅。**勘误（已核对实现）**：`worker_warning` 没有对应的 `HubEvent` 变体，因此告警横幅当前**不渲染**——`FleetMonitor` 以 `WslMountWarning` 的字段形状接收 `EnvWarning[]`，外壳传入空数组，绝不伪造一条告警。补齐它需要协议帧、`worktree_mgr` 上报、Hub 转发与前端解析四处同时落地，见 `docs/adr/0008-the-console-reads-persisted-stage-3-4-facts.md` §3；M5-T4 的 AC3 据此如实记为"未达成"，不要再按本行原文去实现该横幅。

---

## User Stories

1. As a **Commander**, I want `panel-web` to land directly on the **Attention Inbox** sorted strictly descending by `priority_score`, so that the single decision blocking the most downstream work is always at the top of my screen.
2. As a **Commander**, I want every `AttentionCard` in the inbox to display an explicit unlock-leverage badge (e.g., `Unlocks 5 downstream tickets`), stage badge, waiting age, and highlighted recommended option, so that I can assess impact at a glance.
3. As a **Commander**, I want homogeneous `Tier 1` confirmation cards sharing a `batch_group_id` to appear in a **Quick Batch** bar where I can uncheck any exception and approve the rest in one click, so that routine low-risk confirmations take seconds rather than repetitive clicking.
4. As a **Commander**, I want the Attention Inbox to subscribe to `panel-hub`'s SSE stream (`/api/v1/events/stream`) and immediately remove or replace any card whose status changes to `Superseded` (on `round + 1`) or `Resolved`, so that I never make decisions on stale state.
5. As a **Commander**, I want Stage 1 in `SpecStudio` to render the project's pre-synced `RepoBaselineFacts` (interactive `<REPO_ROOT>` module tree, detected tech stack, and standard build/test commands) and a `Fast-Track` toggle while I draft a `RequirementBrief`, so that I can scope requirements accurately without switching back to a terminal.
6. As a **Commander**, I want Stage 2 in `SpecStudio` to follow a **conclusion-first layout**: showing the reality-check summary bar (`Verified` / `Conflict` / `Infeasible` counts), `synthesized_proposal`, `adopted_from_mcp`, `rejected_from_mcp` (with `<REPO_ROOT>/path:line` evidence badges), `open_questions`, and the interactive `TicketDAGDraft` on the primary screen while keeping raw `WorkerProposal` and `McpProposal` inside a collapsible side-by-side drawer.
7. As a **Commander**, I want `SpecStudio` to disable the `Approve & Freeze Spec` button with an inline indicator until I have selected an option for every item in `ComparisonReport.open_questions`, so that I cannot accidentally freeze a spec with unresolved architectural forks.
8. As a **Commander**, I want to inspect and edit any ticket's `verify_cmds` or `owned_paths` inside `SpecStudio`'s `TicketDAGDraft` preview before clicking `Approve & Freeze Spec`, and have the client validate and submit the modified `TicketDAGDraft` in the approval payload.
9. As a **Commander**, I want to click `Reject & Re-Explore (Round + 1)` or `Refine MCP Solution (Round + 1)` with structured feedback text when I am unsatisfied with the Stage 2 proposal, and immediately see the UI transition to the new round's `WorkerExploring` or `McpSolving` progress state.
10. As a **Commander**, I want `SpecStudio` to display a clear recovery banner when Stage 2 enters `FailedDegraded` (e.g., external `solution-mcp` timeout), giving me one-click buttons to either `Retry External MCP` or `Degrade to Local Worker Proposal & Decompose Tickets`.
11. As a **Commander**, I want `PipelineDagBoard` to render the Stage 3 ticket dependency graph with live status badges (`Pending`, `Ready`, `Running`, `VerifyingTicket (Phase A)`, `MergingIntegration (Phase B)`, `Succeeded`, `Blocked`, `Failed`), auto-repair retry counters (`retry_count / 3`), and an active lock indicator on whichever ticket currently holds `IntegrationMergeLock`.
12. As a **Commander**, I want `PipelineDagBoard` in Stage 4 (`Accept`) to render the sanitized `AcceptanceBundle`—showing per-file `git diff --stat` additions/deletions, `ContractDiffSummary` public trait/interface signature changes, and expandable `VerifyReport` command outputs—with a one-click `Sign-off & Finalize Merge` button. **勘误（已核对实现）**：`VerifyReport` 的 `log_tail` 目前只是命令行里的一个 `<td>`，**不可展开**——`docs/adr/0008-…` §6 把它记为明确的延后项：可用性缺口而非正确性缺口（每条命令、退出码、耗时、`owned_paths`、`ContractDiffSummary` 与文件统计都已渲染），补齐点就在 M5-T4 自己的 `owned_paths`（`packages/panel-web/src/views/PipelineDagBoard.tsx` 用 `<details>` 包住 tail）。不要按本行原文以为"可展开"已经实现。
13. As a **Commander**, I want `FleetMonitor` to display all active agents on my workstation, clearly distinguishing **Managed Sessions** (bound to a Stage 2 round or Stage 3 worktree ticket, with `Abort Session` and `Inject Feedback` controls) from **Unmanaged Terminal Sessions** (manual `pi` runs reported via L1 heartbeats), and alerting me if a repository is mounted on a slow WSL `/mnt/*` path.
14. As a **Commander**, I want `AuthAndTokens` to handle password login (with CSRF protection and session expiry handling) and allow me to generate new Worker `Node Token` strings (copied once on creation) and revoke existing Worker tokens with a single click.
15. As a **Frontend Engineer**, I want `packages/panel-web` to import all wire and domain types directly from `panel-protocol`'s generated TypeScript definitions (`schemas/`), so that any contract mismatch between Rust and TypeScript fails `pnpm --filter panel-web typecheck` at compile time.

---

## Implementation Decisions

### 1. Architecture & State Management
* **Zero Duplicate Type Definitions**: `packages/panel-web/src/api/client.ts` re-exports and consumes the TypeScript interfaces generated by `M1-T3` (`export_schemas`). Hand-writing duplicate interfaces for `ComparisonReport`, `TicketDAGDraft`, `AttentionCard`, or `AcceptanceBundle` is prohibited.
* **Centralized SSE Store (`api/sse_store.ts`)**:
  * Maintains normalized state maps: `attentionCardsById`, `projectsById`, `briefsById`, `ticketsByBriefId`, `implementFlowLedgersByBriefId`, `specQueriesByBriefId`, and `agentFleetById`.
  * Handles the SSE event types `panel-hub` publishes (`crates/panel-hub/src/web_api.rs::HubEvent`), including `attention_card_created`, `attention_card_superseded`, `attention_card_resolved`, `stage2_substate_changed`, `ticket_status_changed`, `project_stage_changed`, `agent_telemetry`, `session_ended`, `spec_query_answered`, `implement_flow_ledger_updated`, and `implement_flow_completed`.
  * **勘误（已核对实现）**：早期草稿列出的 `attention_card_upserted`、`stage2_state_changed`、`ticket_state_changed`、`agent_telemetry_updated` 是同一批帧的旧名（`api/events.ts::EVENT_ALIASES` 仍接受它们）；`acceptance_bundle_ready` 与 `worker_warning` **没有任何 `HubEvent` 变体**——`AcceptanceBundle` 改由 `GET /api/v1/briefs/{brief_id}/acceptance-bundle` 读取，WSL `/mnt/*` 告警目前只有 Worker 本地结构体与日志行，尚未上线。缺口的准确描述与补齐路径见 `docs/adr/0008-the-console-reads-persisted-stage-3-4-facts.md`；不要再按本行原文去实现这两个帧。
  * Automatically reconnects with exponential backoff and fetches a full state snapshot upon reconnection to heal any missed events. **勘误（已核对实现）**：快照重读覆盖卡片、项目、需求、轮次与工票；`agentFleetById` 不在其中——Hub 既不持久化会话列表也没有对应的读路由，离线期间错过的 `session_ended` 会让一条幽灵会话留到页面刷新（`docs/adr/0008-…` §4）。
* **CSRF & Credentials**: All `fetch` calls include `credentials: "same-origin"` and attach the session's `X-CSRF-Token` header on `POST` / `PUT` / `DELETE` requests.

### 2. View Component Contracts
* **`AttentionInbox.tsx`**:
  * Selector derives `openCards` filtered by `status === "open"` and sorted by `(b.priority_score - a.priority_score)`.
  * Groups cards where `card.tier === "tier_1" && card.batch_group_id != null` into `QuickBatchGroup` panels supporting individual checkbox deselection and batch resolution (`POST /api/v1/attention-inbox/batch-resolve`). **勘误（已核对实现）**：`AttentionTier` 在线上是 snake_case 的 `tier_1` / `tier_2`（`panel-protocol::domain::AttentionTier`，`AttentionInbox.tsx` 也按 `tier_1` 比较）；早期草稿写作 `tier1`，照它实现会永远分不出一个 Quick Batch。
* **`SpecStudio.tsx`**:
  * Enforces mandatory `open_questions` resolution (supporting `recommended` highlight and `allow_custom_answer` free-text input): `const canApprove = report.open_questions.every(q => selectedAnswers[q.id] != null) && localDagValidationResult.valid`.
  * Renders `DomainDocDraftPanel` (`GLOSSARY.md` & `docs/adr/` drafts), `TicketDagEditor` (full CRUD on `title`, `objective`, `acceptance_criteria`, `depends_on`, `owned_paths`, `verify_cmds`, add/delete ticket), and `SpecQueryDrawer` (`POST /api/v1/briefs/{brief_id}/spec-query` -> `spec_query_answered`).
* **`PipelineDagBoard.tsx`, `ImplementFlowLedgerPanel.tsx`, `Stage4Review.tsx` & `FleetMonitor.tsx`**:
  * `ImplementFlowLedgerPanel` renders the read-only `ImplementFlowLedgerSnapshot` projected from `.pi/matt-implement/<brief_id>/` alongside live managed session controls (`ADR-0014`).
  * `Stage4Review` displays copyable local `git log` / `git diff` commands and supports both `Sign-off & Merge` and `Reject & Rework` (`CARD_OPTION_STAGE4_REJECT_AND_REWORK` -> `ReworkStage4`).
  * Displays managed session tag (`Managed · Worktree <ticket_id>`) vs unmanaged session tag (`Unmanaged · Terminal <cwd>`) based on `session.managed: boolean`.
  * **勘误（已核对实现）**：`AgentHeartbeatEvent` 只携带 `session_id` / `managed` / `state` / `active_tool` / `reported_at_ms`，没有 `cwd` 字段，因此手动终端会话的标签当前渲染为 `Unmanaged · Terminal`。补齐 `cwd` 与补齐 `worker_warning` 帧属于同一个协议缺口（`docs/adr/0008-…` §5，即 `0008` 决策 5）。

---

## Testing Decisions

### 1. Highest-Level Testing Seam
* **Primary Seam**: **Full View Integration Seam** (rendering `AttentionInbox`, `SpecStudio`, `PipelineDagBoard`, `FleetMonitor`, and `AuthAndTokens` connected to the real `sse_store` and `client.ts` backed by a deterministic Mock REST + SSE transport harness).
* Tests drive views through user interactions (clicking buttons, editing `verify_cmds`, selecting `open_questions`, receiving live SSE events) and assert DOM state and outbound HTTP request payloads against M1's generated schemas.

### 2. What Makes a Good Test
* **Test real decision workflows, SSE state convergence, and form guards**:
  * **Good test (Inbox & Superseding)**: Push three `AttentionCard` items with priority scores `45`, `92`, `60` into `sse_store`; verify `AttentionInbox` renders them in order `92 → 60 → 45`; emit an SSE event marking card `92` (`round = 1`) as `Superseded` and inserting a new `round = 2` card with score `95`; verify card `92` disappears immediately and card `95` renders at the top.
  * **Good test (Quick Batch)**: Render three `Tier 1` cards sharing `batch_group_id = "bg-1"`; uncheck the second card and click `Approve Batch (2)`; assert `POST /api/v1/attention-inbox/batch-resolve` is called with only the 2 checked card IDs.
  * **Good test (SpecStudio Open Questions & DAG Micro-Edit)**: Render a `ComparisonReport` with 2 `open_questions`; verify `Approve & Freeze Spec` is disabled until both questions are answered; edit ticket `T1`'s `verify_cmds` to add `"cargo test --all-targets"`, click `Approve & Freeze Spec`, and assert the outbound POST body includes both the selected answers and the updated `TicketDAGDraft`.
  * **Good test (Stage 3/4 & Fleet Live Telemetry)**: Stream SSE transitions `Ready → Running → VerifyingTicket → MergingIntegration → Succeeded`; verify `PipelineDagBoard` updates Phase A/B badges, and verify `FleetMonitor` distinguishes managed worktree sessions from unmanaged terminal sessions. **勘误（已核对实现）**：原稿此处还要求流式断言 `AcceptanceBundleReady`，但该帧没有任何 `HubEvent` 变体（`docs/adr/0008-…` §1）——`AcceptanceBundle` 是 `GET /api/v1/briefs/{brief_id}/acceptance-bundle` 的一次 REST 读取，`Sign-off & Merge` 的解锁由"存在 `Open` 的 `stage4_sign_off` 卡片 + 该读取返回非空包"驱动。`Ready → Running` 同样不在 Hub 侧产生：它由 Worker 在工票 worktree 的会话起来时上报（`panel-worker::verify_loop::run_ticket`）；Hub 自己只写 `Pending → Ready`（派工）、`Blocked → Running`（回答一次升级，并在同一步重派一张携带该答复的 `DispatchTicket`，重派出的新会话凭此答复开场、不再重复提问，见 `docs/adr/0006-…`）与终态收敛。

### 3. Modules to Be Tested
* `api/client.ts` & `api/sse_store.ts`: Type safety with M1 `.d.ts`, CSRF header injection, SSE incremental reducers, and reconnect snapshot sync.
* `views/AuthAndTokens.tsx`: Login flow, error handling, Worker `Node Token` creation (one-time copy display) and revocation.
* `views/AttentionInbox.tsx`: Priority ordering, unlock-leverage badges, Quick Batch partial/full approval, and SSE `Superseded`/`Resolved` removal.
* `views/SpecStudio.tsx`: Stage 1 `RepoBaselineFacts` module picker + `Fast-Track` toggle; Stage 2 conclusion-first layout, raw proposals drawer, `open_questions` gate, `TicketDAGDraft` inline editor, and approve/re-explore/refine/degraded actions.
* `views/PipelineDagBoard.tsx` & `views/FleetMonitor.tsx`: Topological DAG visualization, Phase A/B & `IntegrationMergeLock` indicators, Stage 4 `AcceptanceBundle` review & sign-off, and managed vs unmanaged agent fleet table.

---

## Out of Scope

* Embedded web code editor / WebIDE for editing private source files directly in the browser (by design, the public Hub and Web console never store or display raw business implementation source code).

---

## Further Notes

* **Zero Source Code Guarantee in UI**: Even in Stage 2 (`rejected_from_mcp` / `public_contracts`) and Stage 4 (`AcceptanceBundle`), `panel-web` only renders `<REPO_ROOT>`-normalized file paths, line ranges, diff statistics, and public trait/interface signature summaries.

---

## Tracer-Bullet Tickets (`/to-tickets`)

### Ticket `M5-T1` (Global `#16`): Strongly-Typed REST/SSE State Layer, Login Authentication & Token Management View

**What to build:**  
Deliver the `packages/panel-web` project foundation importing M1's generated TypeScript types, the CSRF-aware REST client (`api/client.ts`), the real-time incremental SSE state store (`api/sse_store.ts`), and the `AuthAndTokens` view supporting Web login/logout and Worker `Node Token` issuance and instant revocation.

**Blocked by:** `M1-T3`, `M2-T1`  
**Blocks:** `M5-T2`, `M5-T3`, `M5-T4`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["packages/panel-web/package.json", "packages/panel-web/tsconfig.json", "packages/panel-web/src/index.tsx", "packages/panel-web/src/App.tsx", "packages/panel-web/src/api/**", "packages/panel-web/src/views/AuthAndTokens.tsx"]`
* `verify_cmds`:
  * `pnpm --filter panel-web typecheck`
  * `pnpm --filter panel-web test AuthAndTokens`

**Acceptance Criteria (验收标准):**
- [ ] `packages/panel-web/src/api/client.ts` imports all domain and wire types directly from M1's generated TypeScript declarations without redefining duplicate interfaces, and `pnpm --filter panel-web typecheck` passes with zero errors.
- [ ] Mutating requests (`POST`, `PUT`, `DELETE`) automatically include session credentials and the `X-CSRF-Token` header; `401 Unauthorized` responses redirect cleanly to the login screen.
- [ ] `sse_store.ts` subscribes to `/api/v1/events/stream`, applies incremental updates for cards, briefs, tickets, and fleet sessions, and re-fetches state on reconnect.
- [ ] `AuthAndTokens.tsx` supports administrator login, displays newly issued Worker `Node Token` plaintext once with a copy action, lists active Workers with `last_seen_at_ms` status, and revokes a Worker token upon confirmation.

---

> **ADR-0025 更新说明**：`AttentionInbox` 已按 `spec` / `reply` / `accept` / `notice` 四卡台重划，完全剥离 `card.tier` 分流与无差别弹窗；`QuickBatch` 仅作用于纯知晓通知，`notice` 列头提供「一键清空通知」调用 `POST /api/v1/attention-inbox/dismiss-notices` 并严格保留全部运维告警。

### Ticket `M5-T2` (Global `#17`): Attention Inbox Landing View & Quick Batch Resolution Flow

**What to build:**  
Deliver the default landing screen `AttentionInbox.tsx`, rendering open `AttentionCard` items strictly ordered by `priority_score`, displaying unlock-leverage badges ($N_{\text{downstream}}$ blocked tickets), grouping homogeneous `Tier 1` items into a Quick Batch approval bar with per-item exclusion toggles, and reacting instantaneously to SSE `Superseded` and `Resolved` events.

**Blocked by:** `M5-T1`, `M2-T4`  
**Blocks:** `INT-T1`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["packages/panel-web/src/views/AttentionInbox.tsx"]`
* `verify_cmds`:
  * `pnpm --filter panel-web test AttentionInbox`
  * `pnpm --filter panel-web typecheck`

**Acceptance Criteria (验收标准):**
- [ ] `AttentionInbox` renders `Open` cards sorted strictly by descending `priority_score` and displays each card's unlock-leverage badge (`Unlocks N downstream tickets`), stage tag, wait duration, and highlighted recommended option.
- [ ] Homogeneous `Tier 1` cards sharing a `batch_group_id` are surfaced in a Quick Batch banner; deselecting one card in the batch and clicking batch approve submits only the remaining selected card IDs to `POST /api/v1/attention-inbox/batch-resolve`.
- [ ] When an SSE event marks a card as `Superseded` (e.g., when a Stage 2 brief enters `round + 1`) or `Resolved`, the card is immediately removed from the active inbox DOM without page reload.

---

> **ADR-0014 / ADR-0015 更新说明**：`SpecStudio` 已扩展 `DomainDocDraftPanel`、`/grill-with-docs`（`OpenQuestion.recommended`、`allow_custom_answer`）、全字段 CRUD `TicketDagEditor` 与 `SpecQueryDrawer`（`POST /api/v1/briefs/{brief_id}/spec-query`）；`PipelineDagBoard` 已新增 `ImplementFlowLedgerPanel`（投影 `ImplementFlowLedgerSnapshot`）与 `Stage4Review`（本地 `git log`/`git diff` 命令与 `CARD_OPTION_STAGE4_REJECT_AND_REWORK`），详见 `docs/adr/0014-stage3-delegates-to-implement-flow-session.md` 与 `docs/adr/0015-stage2-domain-docs-land-locally-before-worktree-branch.md`。

### Ticket `M5-T3` (Global `#18`): Discuss & Spec Studio (Stage 1 Baseline Picker + Stage 2 Dual-Proposal Synthesis & Ticket DAG Editor)

**What to build:**  
Deliver `SpecStudio.tsx` covering Stage 1 (`RepoBaselineFacts`-assisted `RequirementBrief` authoring with `Fast-Track` toggle) and Stage 2 (conclusion-first `ComparisonReport` review: reality-check stats bar, synthesized proposal, adopted vs `<REPO_ROOT>/...` evidence-backed rejected items, collapsible raw proposals drawer, mandatory `open_questions` decision selectors, inline `TicketDAGDraft` editor, and Approve / Re-Explore / Refine MCP / Degraded Recovery actions).

**Blocked by:** `M5-T1`, `M2-T3`  
**Blocks:** `INT-T1`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["packages/panel-web/src/views/SpecStudio.tsx"]`
* `verify_cmds`:
  * `pnpm --filter panel-web test SpecStudio`
  * `pnpm --filter panel-web typecheck`

**Acceptance Criteria (验收标准):**
- [ ] Stage 1 view loads and displays the project's `RepoBaselineFacts` (`module_topology`, `tech_stack`, `build_and_test_cmds`), allows selecting target modules and toggling `fast_track`, and submits `RequirementBrief` to start Stage 2.
- [ ] Stage 2 primary screen displays the reality-check summary bar (`Verified` / `Conflict` / `Infeasible` counts), `synthesized_proposal`, `adopted_from_mcp`, `rejected_from_mcp` (with `<REPO_ROOT>/...` code references), `open_questions`, and `execution_plan: TicketDAGDraft`, while keeping raw `WorkerProposal` and `McpProposal` inside an on-demand collapsible drawer.
- [ ] When `ComparisonReport.open_questions` is non-empty, the `Approve & Freeze Spec` button remains disabled until the user selects an option for every question.
- [ ] Editing a ticket's `verify_cmds` or `owned_paths` in the `TicketDAGDraft` preview and clicking `Approve & Freeze Spec` sends the modified `TicketDAGDraft` and selected `open_questions` answers in the resolution request payload.
- [ ] Clicking `Reject & Re-Explore (Round + 1)` or `Refine MCP Solution (Round + 1)` with feedback text calls the corresponding endpoint and transitions the view to the `round + 1` in-progress state; when in `FailedDegraded` state, the view exposes both `Retry MCP` and `Degrade to Single Proposal` recovery actions.

---

### Ticket `M5-T4` (Global `#19`): Stage 3 Ticket DAG Board, Stage 4 Acceptance Sign-Off Console & Agent Fleet Monitor

**What to build:**  
Deliver `PipelineDagBoard.tsx` (visualizing the Stage 3 Ticket DAG dependency topology, live Phase A / Phase B verification states, auto-repair retry counts, `IntegrationMergeLock` holder indicator, and the Stage 4 sanitized `AcceptanceBundle` sign-off view) and `FleetMonitor.tsx` (displaying managed worktree agents alongside unmanaged manual terminal `pi` sessions, WSL `/mnt/*` warnings, and session feedback/abort controls).

**Blocked by:** `M5-T1`, `M2-T4`  
**Blocks:** `INT-T1`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["packages/panel-web/src/views/PipelineDagBoard.tsx", "packages/panel-web/src/views/FleetMonitor.tsx"]`
* `verify_cmds`:
  * `pnpm --filter panel-web test PipelineDagBoard FleetMonitor`
  * `pnpm --filter panel-web typecheck`

**Acceptance Criteria (验收标准):**
- [ ] `PipelineDagBoard` renders tickets arranged by topological dependency layers and updates node states in real time across `Pending → Ready → Running → VerifyingTicket (Phase A) → MergingIntegration (Phase B) → Succeeded` (plus `Blocked` / `Failed`), highlighting the current `IntegrationMergeLock` holder and `retry_count`.
- [ ] In Stage 4 (`Accept`), `PipelineDagBoard` renders `AcceptanceBundle` (`git diff --stat` file table, `ContractDiffSummary` public signature diffs, and all ticket + global `VerifyReport` command exit codes) and triggers `FinalizeAcceptance` upon clicking `Sign-off & Merge`.
- [ ] `FleetMonitor` renders both Managed sessions (with `PANEL_SESSION_ID`, bound ticket/round ID, and `Inject Feedback` / `Abort Session` actions) and Unmanaged terminal sessions (reported via L1 `/ipc/v1/unmanaged/heartbeat`), and displays a prominent warning banner if the Worker reports a WSL `/mnt/*` mount path. **勘误（已核对实现）**：两个会话操作在托管会话行上渲染为**禁用**并附屏幕原因——Hub 的 Web 岛没有任何会话路由（`HubCommand::AbortSession` 只从 reconcile 发出），该路由属于 M2（`docs/adr/0008-…` §4）；WSL `/mnt/*` 告警横幅当前**不渲染**（协议帧、Worker 上报、Hub 转发、前端解析四处必须同时落地，`docs/adr/0008-…` §3）。据此 M5-T4 的 AC3 如实记为"部分达成"，不要再按本行原文去实现这两个操作或那条横幅。
