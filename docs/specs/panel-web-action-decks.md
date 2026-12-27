# ADeck (`packages/panel-web`) 实体卡台前端与交互契约 Spec

> **状态**：已被 `ADR-0025` 修订并对齐（`/grill-with-docs` Q1–Q10 二期重构拍板）  
> **目标代码库**：`crates/panel-protocol`、`crates/panel-hub`、`crates/panel-worker`、`packages/pi-panel-bridge`、`packages/panel-unmanaged-bridge`、`packages/panel-web`  
> **最新实施规格与工票**：`.scratch/action-decks-clarity-and-custom-decision/{spec.md,issues/*.md}`（历史初版工票见 `.scratch/panel-web-action-decks/`）  
> **相关 ADR**：[ADR-0018](../adr/0018-unmanaged-agent-attention-and-liveness-supervision.md) · [ADR-0019](../adr/0019-unmanaged-pi-idle-message-and-remote-reply.md) · [ADR-0020](../adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md) · [ADR-0024](../adr/0024-archive-driven-worktree-reclamation-and-subagent-convergence.md) · [ADR-0025](../adr/0025-action-deck-taxonomy-gesture-invariants-and-custom-decision-directives.md)

---

## 1. 核心原则与架构红线

1. **完整保留既有业务视图**：`AttentionInbox`（四卡台 `Action Decks`）、四阶段 `BriefWorkspace`、`FleetMonitor`（会话注入/中止）与 `AuthAndTokens`（Worker 节点与 Token 签发/吊销）。严禁添加假 KPI、装饰图表或模拟数据面板。
2. **反「AI 看板感」极简文案红线**：
   - 卡叠标题仅保留 `[图标] 标题 [数量徽章]` 一行（第 4 列有可清空纯通知时附带轻量「一键清空通知」操作），禁止副标题堆叠。
   - 卡片正面严格控制在 4 个视觉元素：顶部一行（项目名胶囊 + 相对时间 + 压底/详情/工作台/删除小图标）、加粗标题（`15px–16px`）、自然可读摘要（`13px`，最多 2 行；`worktree_cleanup_failed` 保留可滚动路径错误框）、底部明确主动作区。完整上下文、预设多选项列表、自定义回答输入框、`VerifyReport` 尾日志与脱敏变更明细全部收纳进右侧展开抽屉（`DeckContextDrawer`）或 `BriefWorkspace`。
   - 禁止在页面底部添加口号栏或常驻快捷键提示条；顶栏不设假「撤销」按钮。
3. **安全、协议与二次确认红线（`ADR-0025`）**：
   - 严守 **零源码红线**（仅展示脱敏路径、Diff Stat 与公开契约签名）。
   - `card.tier`（`"tier_1"` / `"tier_2"`）仅作为后端内部批量标记，**严禁用于前端四卡台路由或无差别弹窗**；废除 `0.6s` 长按充能条。
   - 原生 `<dialog>` + `.showModal()` 阻塞式二次确认**仅限真正不可逆操作**：Stage 4 合入目标分支（`accept_and_merge`）、Stage 4 打标归档（`accept_and_tag`）、取消/废弃归档需求（`cancel_brief` / `ArchiveBrief`）、删除卡片、中止会话与吊销 Token。

---

## 2. 四卡台（Action Decks）分桶与全局手势契约（`ADR-0025`）

纯函数模块 `packages/panel-web/src/lib/deck_buckets.ts` 输入 `selectOpenCards(state)`（保持 Hub 降序 `priority_score` 顺序），完全脱离 `card.tier`，按卡片业务种类与交互能力确定性分入四叠：

| 卡叠 ID | 中文标题 | 强调色 Token | 收纳卡片范围 | 卡面主按钮 / 右滑 (`→`) / `Enter` 统一行为 |
| :--- | :--- | :--- | :--- | :--- |
| `spec` | **定界与规格** | `--c-spec` (`#38bdf8`) | `stage2_grill`、`stage2_spec_gate`、Stage 2 会话/MCP `degraded_recovery` | `stage2_grill`（单动作）：**`↗ 进入定界`**（直达 `BriefWorkspace` Stage 2）。<br>`stage2_spec_gate` 与 Stage 2 恢复卡（多选项）：**`☷ 审阅规格 (N)`**（打开 `DeckContextDrawer` 查看全文入口与全部选项，不暴露单选项盲点）。 |
| `reply` | **提问与回复** | `--c-reply` (`#a78bfa`) | `stage3_blocked_question`、`unmanaged_human_question`、Stage 3 `degraded_recovery`（`stage3_cold_resume`）、历史 `pre_flight_dirty_tree`、以及带 `reply_unmanaged_pi` 的本地 `pi` `unmanaged_interactive_idle` | 所有 `ask_human_decision` 与恢复卡：**`☷ 查看选项 (N)`**（打开 `DeckContextDrawer` 选择预设项或输入互斥的 `custom_decision` 自定义回答）。<br>`pi` 空闲回复卡：内联快捷语 + 输入框 + **`已读`**（一键 `dismiss_notice`）+ **`发送`**；输入框**非空**时右滑为 **`➤ 发送回复`**，**为空**时右滑为 **`☷ 查看详情`**（绝不红字报错）。 |
| `accept` | **审阅与合入** | `--c-batch` (`#34d399`) | **仅限** `stage4_sign_off`（正常验收签收、重签、合并冲突与落盘失败恢复） | 多选项审阅卡：**`☷ 审阅与签收 (N)`**（打开 `DeckContextDrawer` 查看验收摘要、跳转 Stage 4 工作台或选择合入/打标/返工/解冲突；点选合入或打标时触发 `<dialog>` 二次确认）。 |
| `notice` | **通知与告警** | `--c-grant` / `--c-notice` | 纯通知（`unmanaged_notification`、非 `pi` 只读 `unmanaged_interactive_idle`）+ 需人工关注的运维/耗时告警（`unmanaged_long_tool`、`unmanaged_unexpected_stop`、`worker_offline`、`worktree_cleanup_failed`） | 单动作通知与确认卡（`dismiss_notice` / `ack_*` / `snooze_long_tool`）：直接执行 **`✓ 已读`** 或 **`⏱ 延后提醒`**。<br>双选项 `worktree_cleanup_failed`（重试清理 vs 忽略）：**`☷ 查看处理 (2)`** 打开抽屉选择。<br>**列头「一键清空通知 (N)」**：跨项目仅清空 `unmanaged_notification` 与只读 `unmanaged_interactive_idle`，**严禁清空任何长时间运行、离线、异常退出或清理失败告警**。 |

### 2.1 全局统一手势与展开抽屉不变量

- **100% 顶牌整卡可滑**：所有四叠的顶牌在非交互控件（`button`、`input`、`textarea`、`a`）区域均支持直接指针拖拽左右滑（无 `stage2_grill` 禁滑特例，无仅限顶部窄条拖拽限制）。
- **左滑 (`←`) ≡ `E` 键 ≡ 压底图标**：全局唯一语义为 **`压入叠底` (`Skip to Back`)**，纯前端队列轮转，零网络请求、零二次确认。
- **右滑 (`→`) ≡ 卡面右下角主按钮 ≡ `Enter` 键**：拖拽浮标印章动态显示该卡的具体动作动词（如 `进入定界`、`发送回复`、`查看选项`、`审阅签收`、`已读`、`延后提醒`），彻底废除笼统的 `"处理"` 印章。
- **展开抽屉（`DeckContextDrawer`）支持 `custom_decision` 自由回答**：对 `stage3_blocked_question` 与 `unmanaged_human_question`，抽屉上方渲染全部预设选项按钮（点击任一项即刻提交），下方提供互斥的「自定义回答」文本框 + 发送按钮（提交 `chosen_option_id = "custom_decision"` 与非空 `note`）。

---

## 3. 壳层、主题、移动端与键盘流

- **桌面与移动端壳层**（§3–§5 既有布局保持稳定）：顶栏三段导航胶囊（`决策卡台` · `需求工作台` · `舰队与节点`），移动端（`< 768px`）顶部四卡叠切换胶囊（`定界 N` · `提问 N` · `合入 N` · `通知 N`）+ 单叠全宽主卡台 + 底部安全区导航栏。
- **质感主题**：保留 `dark` / `light` / `system` 与 `obsidian` / `porcelain` / `carbon` 预设。
- **键盘快捷键**：
  - `1–4`：聚焦对应卡叠（`spec` / `reply` / `accept` / `notice`）。
  - `E`：将当前聚焦卡叠顶牌压入叠底（含 `stage2_grill` 在内全部顶牌一致生效）。
  - `Space`：打开/关闭聚焦顶牌的 `DeckContextDrawer`。
  - `Enter`：执行聚焦顶牌主动作（单动作卡直接执行，多选项卡打开 `DeckContextDrawer`）。
