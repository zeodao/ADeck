# `panel-web` Grill 阅读体验升级、分题就地回复与底部悬浮汇总坞规范 (`grill-reading-and-floating-composer`)

> **状态：** Implemented & Verified (`/grill-with-docs` Rounds 1–3 已落地)
> **基线分支：** `develop`
> **关联 ADR：** [ADR-0020](../adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md)
> **领域词汇与工票规范：** [GLOSSARY.md](../../GLOSSARY.md) · [docs/agents/issue-tracker.md](../agents/issue-tracker.md)

---

## 1. 问题背景与现状根因

在 `ADR-0020` 将 Stage 2（`WorkflowStage::Specify`）收敛为持久单会话 `/grill-with-docs`（`Stage2GrillSession`）后，真实复杂需求的多轮澄清与 `Stage2SpecSnapshot` 审阅暴露出两大前端交互瓶颈：

1. **阅读属性严重不足**：
   - **零 Markdown 解析**：`GrillReviewPanel`、`SpecSnapshotGatePanel`、`SpecQueryDrawer`、`AttentionInbox` 与 `ImplementFlowLedgerPanel` 均使用 `whitespace-pre-wrap` 直接裸排原始字符串；智能体返回的标题、列表、GFM 表格、引用块、代码块、`❓ Q1` 与 `➡️ 推荐` 全部挤成无视觉层级的纯文本。
   - **版心过宽与多轮信息过载**：外层 `max-w-[1360px]` 下消息卡片铺满整行；多轮历史对话全部展开堆叠，未渲染 `turn.created_at_ms` 时间戳；且在 `Specify` 页无法就地查看 Stage 1 冻结的 `RequirementBrief` 目标与约束。
   - **`WaitDecision` 长文定位困难**：收尾后的 `Stage2SpecSnapshot`（`spec.md` + 多张工票 + 领域文档 Git Diff + 对话历史）纵向极长，缺乏分区快速跳转与彩色行级 Diff 高亮。
2. **输出与多题作答摩擦大**：
   - **上下折返跑**：`grill-composer` 静态固定在文档最底部且仅 `rows={3}`，阅读页面中段多道问题时必须反复滚到底部输入、再滚回上文核对题号。
   - **缺少分题就地回复与汇总机制**：无法在每道问题下方直接作答或一键填入智能体的 `➡️` 推荐方案并补充说明，也缺乏「所有识别出的问题必须全部给出明确答复（含需重新讨论）」的前端防漏答门禁。
   - **草稿易丢失且运行期不可预写**：`worker_exploring` / `wrapping_up` 运行期间输入框直接卸载消失，无法边等边记；刷新页面或切换路由后草稿全部丢失。

---

## 2. 核心设计决策

### D-GR1. 纯前端改造边界与零协议侵入
- **仅修改 `packages/panel-web`（及对应 `pnpm-lock.yaml` 与 `docs/specs/` 同步）**：不改动 `panel-protocol` Wire Schema，不新增 `GLOSSARY.md` 术语或 ADR，也不修改 `crates/panel-worker/src/stage2_grill_runner.rs` 系统提示词。

### D-GR2. 全站统一智能体 GFM Markdown 渲染体系 (`<MarkdownContent />`)
- **技术选型**：引入 `react-markdown` + `remark-gfm`，**严禁启用 `rehype-raw`**（默认转义原始 HTML，天然防御 XSS），并对链接 `href` 做安全协议白名单校验（仅放行 `http:`、`https:`、`mailto:` 与页内 `#` 锚点）。
- **阅读版式与组件映射**：
  - 基于 `tokens.css` 语义变量定制排版：正文段落采用舒适阅读版心（`max-w-[78ch]`、`leading-relaxed`），标题（`h1–h4`）、有序/无序嵌套列表、分割线与引用块（`blockquote`）具备清晰间距与色阶层次；
  - 围栏代码块（`<pre><code>`）渲染顶部语言标识栏与一键复制按钮（带无障碍 `aria-label` 与复制成功状态反馈），代码块与 GFM 表格均包裹独立横向滚动容器（`overflow-x-auto`），确保 `390×844` 窄屏零横向撑破；
  - **`<ExpandableMarkdown />`**：使用 `ResizeObserver`（带 jsdom 行数/长度启发式兜底）检测溢出，折叠态采用固定最大高度（默认 `192px`）+ 底部表面色渐隐遮罩 +「展开全文 / 收起」按钮；
  - **`<UnifiedDiffView />`**：将 unified Git diff 按行解析渲染为带行属性色标的等宽视图（`+` 新增行绿色语义底色、`-` 删除行红色语义底色、`@@` hunk 头蓝色语义底色、`diff --git` 文件头加粗高亮）。
- **全站智能体文本覆盖清单**：
  1. `GrillReviewPanel`（多轮对话内容与拆分后的问题卡片正文/推荐块）；
  2. `SpecSnapshotGatePanel`（`spec_markdown`、`tickets[].markdown`、折叠历史对话 `chatTurns[].content`，以及 `domain_doc_diff` 接入 `<UnifiedDiffView />`）；
  3. `SpecQueryDrawer`（`SpecQueryResult.answer`）；
  4. `AttentionInbox`（卡片 `card.question` 与 `option.description` 接入 `<ExpandableMarkdown />`）；
  5. `ImplementFlowLedgerPanel`（Stage 3 `active_summary` 与 `notes_excerpt`）；
  6. 历史双方案兼容面板（`DomainDocDraftPanel`、`ProposalComparison`）。

### D-GR3. Grill 阅读流增强（Brief 速览、历史自动折叠、新回复视口保护）
- **页内可折叠「原始需求 Brief 速览条」**：在 `SpecifyTab` 顶部渲染默认收起的 `DisclosureCard`（`specify-brief-peek`），展开即可对照 Stage 1 冻结的 `goal`（`<MarkdownContent />`）、`target_modules` 与 `constraints`。
  - **2026-12 演进（`grill-argument-round-compaction`）**：在常规单 `Proposal Round` 对话式流程（`activeRound <= 1 && !isHistorical && report === null`）下隐藏冗余的 `RoundTimeline` 横条（避免恒显示 `0 次问答`），外层间距收紧为 `space-y-3`，并在 `Stage2Stepper` 中展示当前 **`Argument Round`（「第 K 轮对齐」/ `Argument Round #K`）** 实时徽标。
- **三段式 `O(1)` 纵向历史架构（`grill-argument-round-compaction`）**：
  - 将线性 `Stage2ChatTurn[]` 通过 `groupTurnsIntoArgumentRounds` / `partitionArgumentRounds` 确定性聚合为 1-based `ArgumentRound` 并划分为三段：
    1. **Tier 1 历史总折叠桶（`grill-history-bucket`）**：第 `1 .. K-2` 轮默认合并为单行折叠条（无论累积多少轮均占 `O(1)` 高度）；点击后原地展开（无 `max-h` 内部嵌套滚动条），顶/底部均提供一键收起。
    2. **Tier 2 上一轮对齐摘要卡（`grill-previous-round`）**：第 `K-1` 轮默认展示 `pairArgumentRoundQa` 提取的按题单行配对摘要（`Q1 <标题> ➔ <回答摘要>`，无结构化题目时回退一问一答单行摘要）；点击展开完整配对问答。发送回复进入 `worker_exploring` / `wrapping_up` 运行期时，刚提交的一轮立即收束进 Tier 2，主区渲染紧凑的生成态卡片。
    3. **Tier 3 当前对齐轮次（`grill-active-round`）**：`Q1` 之前的超长 `introMarkdown` 自动通过 `<ExpandableMarkdown maxCollapsedHeightPx={160} />` 折叠；每道问题卡支持独立收起/展开（`grill-question-collapse-${q.id}`），导航栏右侧提供「收起已答 / 展开全部题目」（`grill-collapse-answered-btn`），点击题号胶囊自动展开对应卡片并聚焦输入框。
- **新回复到达视口保护**：
  - 监听 `turns.length` 增长：若用户处于底部附近，平滑定位到最新活跃轮卡片顶部；若在上方翻阅历史，则在悬浮坞上方浮现「收到智能体新回复 ↓」提示胶囊。

### D-GR4. 无侵入分题就地回复 + 全答强门禁 + 底部居中悬浮汇总坞
- **前端显式题目解析 (`parseGrillAssistantMarkdown`)**：
  - 保护围栏代码块，不把普通有序列表 `1. 2. 3.` 误判为独立问题；匹配 `❓ **Q1**`、`### Q1`、`**Q1.**`、`❓ **问题 1**` 等显式问题标记并提取 `➡️` 推荐内容；
  - 仅在当前待回复 Assistant 消息渲染分题回复输入框与快捷操作（「采纳推荐」、「需重新讨论」）；无显式编号问题时自动退化为通用 `<MarkdownContent />` + 底部悬浮主输入框。
- **结构化分槽同步模型与全答强门禁**：
  - 当 `questions.length > 0` 时，必须所有 `N` 道题的回复均非空，才解锁「发送回复」、「确认收尾」与「转为自由全文编辑」，并提供「未填项一键按推荐补齐」与实时拼装预览；
  - **悬浮坞瘦身（`grill-argument-round-compaction`）**：分题待答态下，当 `draft.globalNote` 为空且未主动展开时默认隐藏 `grill-reply-input` 补充说明多行框，改为在操作栏提供 `+ 补充说明` 切换按钮（`grill-toggle-global-note-btn`），并动态收敛根容器底部留白（紧凑态 `pb-40 md:pb-32`）；无分题回合、自由全文态、非空草稿及运行预写态下保持文本框默认展开可见。
  - 底部居中悬浮坞支持手动最小化、移动端 `390×844` 避让底部 4-Tab 导航栏与聚焦分题输入框时自动紧凑化、`worker_exploring` / `wrapping_up` 运行期预写、`localStorage`（`panel:grill-draft:${briefId}:r${proposalRound}`）草稿持久化，以及点击「确认收尾」时 `<ConfirmDialog>` 二次确认。

### D-GR5. `SpecSnapshotGatePanel` 跳转导航与 `AttentionInbox` 多题智能分流
- **`SpecSnapshotGatePanel`**：顶部粘性分区快速跳转栏（`Spec 全文` | `拆解工票` | `领域文档 Diff` | `完整对话记录`）、工票一键全部展开/收起、`<UnifiedDiffView />` 与底部居中悬浮审批坞。
- **`AttentionInbox`**：对 `card.kind === "stage2_grill"` 调用 `countGrillQuestions(card.question)`，当 `count > 0` 时隐藏单框快捷回复并主按钮引导前往 `Specify` 逐题回复；`count === 0` 时保留原有非空快捷回复框。
