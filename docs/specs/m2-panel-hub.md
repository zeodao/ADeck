# M2 `panel-hub` 模块实施 Spec、工票拆解与验收标准

> **模块定位**：外网侧 B/S 主控服务端（Rust + Axum + SQLite WAL），负责全局四阶段工作流状态机推进、Attention Inbox 动态优先级排序与 Quick Batch 聚合、防锚定调用 `solution-mcp`、Worker `25s` HTTPS Long-Polling 网关与三域鉴权隔离。  
> **依赖边界**：依赖 `panel-protocol`（M1）；通过 HTTP Bearer Token 单向调用 `solution-mcp`（M3）；面向 `panel-web`（M5）提供 REST + SSE 接口；**严禁存储或处理任何未脱敏私有源码**。  
> **关联文档**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [m1-panel-protocol.md](file:///home/zd/panel/docs/specs/m1-panel-protocol.md) · [ADR-0020](file:///home/zd/panel/docs/adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md) · [ADR-0024](file:///home/zd/panel/docs/adr/0024-archive-driven-worktree-reclamation-and-subagent-convergence.md) · [ADR-0025](file:///home/zd/panel/docs/adr/0025-action-deck-taxonomy-gesture-invariants-and-custom-decision-directives.md)
>
> > **ADR-0020 状态说明**：Stage 2 主引擎已切换为持久对话式 Grill → `WrappingUp` → `WaitDecision`（只读 `Stage2SpecSnapshot`）→ 原地 `DispatchImplementFlow`；旧版 `McpSolving` 盲 MCP 双方案在主链路中已暂停（Suspended），仅保留兼容历史轮次数据反序列化与旧卡审阅。
>
> > **ADR-0024 状态说明（`Brief Archive` 统一回收边界、`Reconcile` 白名单与归档豁免清理告警卡）**：
> > - `archived_at_ms IS NOT NULL` 成为唯一工作区回收收敛边界：`WorkerEvent::AcceptanceFinalized` 触发 Hub 自动置 `archived_at_ms` 并广播 `BriefArchived`（合入失败 `AcceptanceFinalizeFailed` 绝不归档）。
> > - 对未签收需求调用 `POST /api/v1/briefs/{brief_id}/archive` 或 `/cancel` 均合流至 `WorkflowStage::Cancelled` + `archived_at_ms = now`，关闭未决业务卡片（**保留** `WorktreeCleanupFailed`），并向 Worker 下发 `HubCommand::ArchiveBrief { already_accepted: false }`（已签收需求下发 `already_accepted: true`，幂等回收残留 worktree 并保留原有 `Merged` / `Accepted (Tagged)` 标记）。
> > - `POST /api/v1/worker/reconcile` 在 `ReconcileDirective.retained_briefs_by_project` 中按项目下发全部 `archived_at_ms IS NULL` 的保留白名单。
> > - `WorkerEvent::WorktreeCleanupFailed` 在 `AttentionInbox` 创建/按 `(project_id, brief_id)` 合并刷新归档豁免的 `WorktreeCleanupFailed` 卡片（`notice` 牌堆告警，不可被一键清空），支持 `retry_worktree_cleanup`（下发 `HubCommand::RetryWorktreeCleanup`）与 `dismiss_worktree_cleanup`（直接结案）。
>
> > **ADR-0025 状态说明（`custom_decision` 自由回答与纯通知跨项目一键清空）**：
> > - `resolution_for` 对 `Stage3BlockedQuestion` / `UnmanagedHumanQuestion` 放行 `CARD_OPTION_CUSTOM_DECISION`（`"custom_decision"`），要求 `note.trim()` 非空（否则返回 `400` `InvalidRequest`），绕过 `card.options` 成员校验并走 `ResolveRoute::DecisionReply` 原位唤醒；其余 `AttentionKind` 仍返回 `UnknownCardOption`。
> > - 新增原子端点 `POST /api/v1/attention-inbox/dismiss-notices`（可选 `project_id` / `card_ids` 过滤），仅批量结案满足 `is_pure_dismissable_notice`（`Open`、含 `CARD_OPTION_DISMISS_NOTICE` 且为 `UnmanagedNotification` 或不含 `CARD_OPTION_REPLY_UNMANAGED_PI` 的只读 `UnmanagedInteractiveIdle`）的纯通知并逐张广播 `HubEvent::AttentionCardResolved`；严格保护全部告警卡（`UnmanagedLongTool`、`WorkerOffline`、`UnmanagedUnexpectedStop`、`WorktreeCleanupFailed`）与可回复 `pi` 空闲卡。
> > - `attention_ranker::quick_batches` 与 `web_api::is_batchable` 同步收敛至纯知晓通知，不再把提问卡或运维告警纳入自动批处理组。

---

## Problem Statement

在多项目、多 Agent 并行工作时，开发者面临三大服务端协同难题：
1. **企业内网穿透与重连状态失步**：工作电脑位于企业 NAT 与 TLS 代理之后，不能开放入站端口，且企业代理会在 30~60 秒空闲后静默掐断长连接；一旦网络闪断或 Worker 重启，如果主控端没有持久化指令队列、幂等事件去重（`seq_id`）和 `ReconcileSnapshot` 状态对齐机制，就会导致指令丢失、重复派发工票或僵尸任务卡死。
2. **人工注意力无序过载**：当多个项目同时产生 Stage 2 方案拍板、Stage 3 Tier 2 权限确认、Agent 求助或 Stage 4 验收请求时，缺乏按“解锁下游工票数量（ROI）、阶段权重、预计决策耗时与等待时长”量化排序的统一队列，导致高杠杆门控被低价值提示淹没。
3. **跨阶段编排与双方案防锚定缺乏硬约束**：如果由人工或散乱脚本在 Stage 2 转发方案、在 Stage 3 手工按依赖顺序派发工票，不仅极易误将 `WorkerProposal` 传给外网模型造成锚定偏见，也无法在上游工票合入集成分支后毫秒级自动解锁并派发所有就绪的下游工票。

---

## Solution

构建基于 Rust + Axum + SQLite WAL 的单二进制主控中心 `panel-hub`：
1. **三域鉴权物理隔离（`auth` & `db`）**：Web 用户采用 Argon2id 密码哈希 + `HttpOnly; Secure; SameSite=Lax` Cookie Session（带 CSRF Token 与登录失败速率限制）；Worker 节点采用仅存储 SHA-256 哈希的独立 `Node Token`（支持面板一键吊销）；对 `solution-mcp` 的出站调用使用独立的 `MCP Bearer Token`。
2. **企业代理友好的 `25s` Long-Polling 与幂等网关（`worker_gateway`）**：提供持久化 `outbox_commands` 队列，将轮询挂起上限固定为 **`25s`**（新指令入队时通过 `tokio::sync::Notify` 0 延迟唤醒）；对上报事件按 `(worker_id, seq_id)` 严格幂等去重；在 Worker 启动或重连时通过 `POST /api/v1/worker/reconcile` 双向对齐活跃会话与未完成指令。
3. **四阶段工作流与会话级 `ImplementFlow` 调度引擎（`workflow_engine`、`ImplementFlowScheduler` & `mcp_client`）**：
   * 在 Stage 2 中通过编译期签名级隔离的 `BlindMcpClient` 驱动双盲方案流转（或 `fast_track` 单方案快车道），支持 `/grill-with-docs` 对话澄清产生脱敏 `clarified_constraints`（`solution-mcp` 与 Stage 2.3 均消费）与 `grill_ledger`，处理 `FailedDegraded` 降级与 `round + 1` 打回重跑（自动将旧轮次 `AttentionCard` 置为 `Superseded`），并支持无状态只读 `SpecQuery`（`POST /api/v1/briefs/{brief_id}/spec-query` → `RunSpecQuery` → `SpecQueryAnswered`，失败时透传 `SpecQueryResult.error`）。
   * 在 Stage 3/4 中（见 `docs/adr/0014-stage3-delegates-to-implement-flow-session.md`、`docs/adr/0015-stage2-domain-docs-land-locally-before-worktree-branch.md`、`docs/adr/0016-worktrees-root-and-isolated-integration-worktree-lifecycle.md`、`docs/adr/0017-unbounded-implement-flow-sessions-and-reconcile-safety.md`），当人工批准 `SpecFrozen` 时 `ImplementFlowScheduler` 按项目配置的 `default_target_branch` 与 `domain_doc_draft` 下发 `PrepareImplementFlowBranch`（直接在 `<worktrees_dir>/<project_id>/<brief_id>-integration` 隔离建支，不再阻断脏 `repo_root`），随后通过 `DispatchImplementFlow` 启动 `/pi-matt-implement-flow` 会话，实时投影 `ImplementFlowLedgerSnapshot`；活体 Stage 3 会话收到 `HumanDecisionRequested` 时原地通过 `DecisionReply` 恢复，崩溃失联由 `reconcile` 开出含 `stage3_cold_resume` / `cancel_brief` 的 `DegradedRecovery` 卡；任意在途需求支持 `CancelBrief`（`POST /api/v1/briefs/{brief_id}/cancel` / `DELETE /api/v1/attention-inbox/{card_id}?cancel_brief=true` → `WorkflowStage::Cancelled`），并支持 Stage 4 `Reject & Rework`（`CARD_OPTION_STAGE4_REJECT_AND_REWORK` → `ReworkStage4`）与分支感知 `FinalizeAcceptance`。
4. **Attention Ranker 与 Quick Batch 聚合器（`attention_ranker` & `web_api`）**：按确定性 ROI 公式实时计算每张 `Open` 状态 `AttentionCard` 的 `priority_score`，自动将同构 `Tier 1` 二元/枚举确认卡（含非托管通知 `CARD_OPTION_DISMISS_NOTICE`）聚合为 `QuickBatch`，并通过 REST API 与 SSE 增量流实时推送给 `panel-web`。
5. **非托管会话监督与 `AnonymousProject` 容器（`ADR-0018`）**：
   * 支持可空 `AttentionCard.brief_id` 与会话溯源字段（`session_id`、`agent_kind`、`session_cwd`、`session_label`）；当非托管事件指向 `anon:<worker_id>` 时自动幂等创建 `AnonymousProject`（`is_anonymous = true`），并拒绝在其上创建 `RequirementBrief`（`422 anonymous_project_cannot_host_briefs`）；
   * 自动处理非托管卡片生命周期与自动覆盖（`Running` 覆盖 `UnmanagedInteractiveIdle`；`UnmanagedToolCompleted` / `active_tool: None` 覆盖 `UnmanagedLongTool`；正常 `SessionEnded` 关闭 `ended_at_ms` 并覆盖挂起提问/空闲/长耗时卡；`UnmanagedUnexpectedStopDetected` 覆盖并引用挂起提问）；`UnmanagedHumanQuestion` 仅派发 `DecisionReply`，永不触发 Stage 3 Cold Resume；
   * 后台周期检测拥有活体 `agent_sessions` 但超过 `worker_offline_threshold_secs`（默认 `90s`）未轮询的 Worker，为其开启单张 `WorkerOffline` 告警卡并在重连后自动置为 `Superseded`。

---

## User Stories

1. As a **Commander**, I want to log into `panel-web` using an Argon2id-verified password that establishes an `HttpOnly; Secure; SameSite=Lax` session cookie with brute-force rate limiting, so that my internet-facing control plane is protected against credential stuffing and XSS token theft.
2. As a **Commander**, I want to issue and revoke per-workstation Worker `Node Token` credentials from `panel-hub` (where only the SHA-256 hash is stored in SQLite), so that a compromised or decommissioned workstation can be cut off immediately without affecting my Web session or other workers.
3. As a **Commander**, I want `panel-hub` to enforce strict domain separation so that a valid Worker `Node Token` is rejected (`401/403`) on Web admin/inbox endpoints and a Web session cookie is rejected on `/api/v1/worker/*` endpoints.
4. As a **`panel-worker` Daemon**, I want `GET /api/v1/worker/poll?timeout_s=25` to return immediately if unacknowledged `outbox_commands` exist, or hold the connection for at most 25 seconds (waking immediately via async notification if a command is enqueued mid-poll) before returning `204 No Content`, so that enterprise proxies with 30-second idle timeouts never drop the connection with spurious gateway errors.
5. As a **`panel-worker` Daemon**, I want `POST /api/v1/worker/events` to accept a batch of `WorkerEventEnvelope` items plus `ack_cmd_ids`, persist state changes atomically in SQLite WAL, and silently ignore any event with `seq_id <= worker.last_ack_seq_id`, so that network retries never trigger duplicate workflow transitions or duplicate `AttentionCard` creation.
6. As a **`panel-worker` Daemon**, I want `POST /api/v1/worker/reconcile` to compare my `ReconcileSnapshot` (currently running Stage 2 `(brief_id, round)` or Stage 3 `SessionBinding::ImplementFlow` sessions and local `seq_id`) against `panel-hub`'s database and return a `ReconcileDirective` (keeping live Stage 3 sessions undisturbed, opening `DegradedRecovery` cards when expected Stage 3 sessions disappear across crashes, and returning orphan sessions to abort), so that temporary disconnects or daemon restarts self-heal safely.
7. As a **Commander**, I want `panel-hub` to accept `RepoBaselineFacts` uploaded by a Worker and associate them with the project's `baseline_commit_sha`, so that Stage 1 (`Discuss`) in `panel-web` always displays current module topology and build/test commands.
8. As a **Commander**, I want freezing a `RequirementBrief` with `fast_track = false` to automatically enqueue `DispatchExplore(round = 1)` to the project's Worker and transition the brief to `Stage2SubState::WorkerExploring`.
9. As a **Commander**, I want `panel-hub` to invoke `solution-mcp` via `BlindMcpClient::submit_blind_solution(&RequirementBrief, &SanitizedRepoFacts)` as soon as `WorkerExploring` returns in `fast_track = false` mode, guaranteeing at the Rust type signature level that `WorkerProposal` cannot be passed to `solution-mcp`.
10. As a **Commander**, I want `panel-hub` to poll or receive completion from `solution-mcp` and automatically enqueue `DispatchCompare(round, worker_proposal, mcp_proposal)` to the Worker, transitioning the brief to `WorkerComparing`.
11. As a **Commander**, I want `panel-hub` to transition a brief to `Stage2SubState::FailedDegraded` and create a high-priority `DegradedRecovery` `AttentionCard` if `solution-mcp` fails or times out, allowing me to choose between retrying `McpSolving` or degrading to single-proposal `WorkerComparing`.
12. As a **Commander**, I want `panel-hub` to validate incoming `ComparisonReport` payloads using `panel-protocol`'s `ComparisonReport::validate()` before transitioning to `WaitDecision` and creating the `Stage2SpecGate` `AttentionCard`.
13. As a **Commander**, I want rejecting a Stage 2 report (`Reject & Re-Explore` or `Refine MCP Solution`) to increment `active_round` to `round + 1`, transition any open `AttentionCard` from `round` to `Superseded`, and immediately dispatch the new round's command, so that obsolete cards vanish from my Attention Inbox in real time.
14. As a **Commander**, I want approving a Stage 2 `ComparisonReport` (with any inline `TicketDAGDraft` edits, `DomainDocDraft`, and `open_questions` resolutions) to freeze the spec (`SpecFrozen`), transition the project to `WorkflowStage::Implement`, and enqueue `HubCommand::PrepareImplementFlowBranch` (carrying `domain_doc_draft` and `base_commit_sha` so the Worker builds an isolated integration worktree from `default_target_branch` and commits domain docs without blocking on uncommitted `repo_root` edits) followed by `DispatchImplementFlow`.
15. As a **Commander**, I want `POST /api/v1/briefs/{brief_id}/spec-query` to dispatch `HubCommand::RunSpecQuery` and persist/broadcast `SpecQueryAnswered` (including structured `error` text when a query fails), and I want `ImplementFlowScheduler` to ingest `ImplementFlowLedgerUpdated`, `ImplementFlowCompleted`, `ImplementFlowFailed`, and `HumanDecisionRequested` (delivering `DecisionReply` directly to live sessions while offering `stage3_cold_resume` / `cancel_brief` recovery cards after crashes), as well as handle `POST /api/v1/briefs/{brief_id}/cancel` (`CancelBrief`) and Stage 4 `Reject & Rework` (`ReworkStage4`).
16. As a **Commander**, I want the Attention Inbox API (`GET /api/v1/attention-inbox`) to rank open `AttentionCard` items by the deterministic ROI priority score formula (factoring in total transitive downstream tickets blocked $N_{\text{downstream}}$, stage weight, estimated decision speed, business priority, and wait time) and group homogeneous `Tier 1` cards under a shared `batch_group_id` for one-click Quick Batch resolution.
17. As a **Commander**, I want `GET /api/v1/events/stream` (SSE) to push real-time incremental events whenever an `AttentionCard` is created/resolved/superseded, a `Stage2SubState`, `TicketStatus`, `SpecQueryAnswered`, `ImplementFlowLedgerUpdated`, or `ImplementFlowCompleted` event arrives, or an agent heartbeat arrives, so `panel-web` stays live without polling.

---

## Implementation Decisions

### 1. Internal Architecture & Submodule Boundaries
* **`db`**: SQLite connection pool configured with `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;`. Encapsulates atomic transactions for event ingestion + state transition + outbox command insertion.
* **`auth`**:
  * Domain A (Web User): Argon2id password verification, sliding-window login failure rate limiter (per IP / username), session management stored in `web_sessions` (`session_token_sha256`, `csrf_token`, `expires_at_ms`), validated via Cookie + `X-CSRF-Token` header on mutating requests.
  * Domain B (Worker Node): Extracts `Authorization: Bearer <node_token>`, computes SHA-256, verifies against `workers.token_sha256` where `revoked_at_ms IS NULL`, and updates `last_seen_at_ms`.
* **`worker_gateway`**:
  * Manages per-worker `tokio::sync::Notify` wake channels.
  * `poll`: Queries `outbox_commands WHERE worker_id = ? AND acked_at_ms IS NULL ORDER BY created_at_ms ASC`. If non-empty, marks `dispatched_at_ms` and returns `200 OK`. If empty, waits on `tokio::time::timeout(Duration::from_secs(25), notify.notified())`; returns `200 OK` if woken with commands or `204 No Content` on timeout.
  * `events`: Ingests a `WorkerEventBatch` and defers its effects to a durable ledger (see `docs/adr/0001-ingested-events-are-applied-through-a-durable-ledger.md`, which supersedes the earlier reading of this paragraph). One transaction marks `ack_cmd_ids` as acknowledged, skips any `event.seq_id <= worker.last_ack_seq_id`, writes one `worker_event_log` row per newly applied event, and advances `worker.last_ack_seq_id`; `WebRuntime::apply_pending` then applies those rows in `(worker_id, seq_id)` order, closes each row only after its state-machine effect committed, and broadcasts the SSE frames. An event whose effect fails keeps its row, so it is retried after the next batch, on reconcile and at boot rather than lost.
  * `reconcile`: Compares `ReconcileSnapshot.active_sessions` (tracking both Stage 2 rounds and Stage 3 `SessionBinding::ImplementFlow`) with Hub's expected in-flight commands; returns `ReconcileDirective { abort_session_ids, reenqueue_commands }`, keeps live Stage 3 sessions undisturbed, and opens `DegradedRecovery` (`stage3_cold_resume` / `cancel_brief`) when an expected Stage 3 session disappeared across a crash/reboot.
* **`mcp_client` (`BlindMcpClient`)**:
  * Struct physically isolated from `WorkerProposal`:
    ```rust
    impl BlindMcpClient {
        pub async fn submit_blind_solution(
            &self,
            brief: &RequirementBrief,
            repo_facts: &SanitizedRepoFacts,
        ) -> Result<McpJobTicket, HubError>;
    }
    ```
  * Spawns a background polling/await task for `get_solution_status` with configurable retry and timeout budget; transitions the brief to `WorkerComparing` on success or `FailedDegraded` on timeout/error.
* **`workflow_engine` & `ImplementFlowScheduler`**:
  * Enforces all transitions through `panel_protocol::state` guards (`Stage2SubState::can_transition_to`, `TicketStatus::can_transition_to`).
  * Computes transitive downstream blocked count $N_{\text{downstream}}$ for any ticket or Stage 2 gate from the DAG adjacency list.
  * `ImplementFlowScheduler` (`crates/panel-hub/src/web_api.rs`, replacing per-ticket `TicketScheduler` per ADR-0014): enqueues `PrepareImplementFlowBranch` (`domain_doc_draft`, `base_commit_sha`), `DispatchImplementFlow`, `ReworkStage4`, `FinalizeAcceptance`, and `CancelBrief`; preserves live vs crashed `Stage3BlockedQuestion` ask handling (`DecisionReply` vs `stage3_cold_resume`), ingests `SpecQueryAnswered` (with `error`) / `ImplementFlowLedgerUpdated` / `ImplementFlowCompleted` / `ImplementFlowFailed`, handles `POST /api/v1/briefs/{brief_id}/cancel` and `DELETE /api/v1/attention-inbox/{card_id}?cancel_brief=true` (`WorkflowStage::Cancelled`), and drives `Stage4Rework` (`Accept -> Implement`).
* **`attention_ranker` & `web_api`**:
  * Evaluates the deterministic priority score. The shipped form is an **additive weighted sum with a capped wait-age term**:
    $$\text{Score} = W_{\text{block}} \cdot N_{\text{downstream}} + W_{\text{stage}} \cdot \text{stage\_weight} + W_{\text{quick}} \cdot \text{quick\_win\_speed} + W_{\text{biz}} \cdot \text{business\_priority} + \min(W_{\text{age\_max}},\; \alpha \cdot T_{\text{wait\_min}})$$
    The `W_*` are fixed constants (`attention_ranker::RankerWeights`: `100`, `10`, `5`, `10`, `W_age_max = 20`, `alpha = 0.1`) and `stage_weight`, `quick_win_speed` and `business_priority` are per-card factors carried on `AttentionPriorityFactors`, so the ordering reacts to cards having different stage weights. `quick_win_speed` is a stored per-kind constant that the opening stage's card builder writes (no duration is estimated anywhere: `DegradedRecovery` and `Tier2ApprovalGate` `1.0`, `Stage2SpecGate` and `Stage3BlockedQuestion` `0.5`, `Stage4SignOff` `0.2`), which is why the ranker needs no per-kind duration table; `docs/adr/0005-attention-score-is-an-additive-weighted-sum.md` carries the mapping and the tests that pin it.
    The wait-age term is what stops a card from being buried forever, and it **saturates** at `W_age_max` so a week-old card cannot overtake a fresh decision that unblocks a larger part of the DAG. It is recomputed per request from `now - created_at_ms` rather than read from the row, so the inbox path stays a pure read. `downstream_blocked_count` is the transitive `N_downstream` (`attention_ranker::TicketGraph`) and it *is* the dominant ranking term: one blocked ticket outweighs the heaviest stage. See `docs/adr/0005-attention-score-is-an-additive-weighted-sum.md` for why the additive form is the shipped one and why the multiplicative variant that an earlier revision of this section described was rejected.
  * Groups open `Tier 1` cards sharing `(project_id, kind, options_signature)` into `QuickBatch` descriptors.

### 2. SQLite WAL Schema Design
* **`users`** (`user_id`, `username`, `password_argon2id`, `created_at_ms`)
* **`web_sessions`** (`session_id_sha256`, `user_id`, `csrf_token`, `expires_at_ms`, `created_at_ms`)
* **`workers`** (`worker_id`, `name`, `token_sha256`, `last_seen_at_ms`, `last_ack_seq_id`, `status`, `revoked_at_ms`)
* **`projects`** (`project_id`, `name`, `worker_id`, `current_stage`, `default_target_branch`, `baseline_facts_json`, `baseline_commit_sha`)
* **`briefs`** (`brief_id`, `project_id`, `requirement_json`, `fast_track`, `stage2_substate`, `active_round`, `frozen_spec_json`, `acceptance_bundle_json`, `implement_flow_ledger_json`)
* **`spec_queries`** (`query_id`, `brief_id`, `question`, `answer`, `error`, `asked_at_ms`, `answered_at_ms`)
* **`stage2_rounds`** (`brief_id`, `round`, `head_commit_sha`, `repo_facts_json`, `worker_proposal_json`, `mcp_task_id`, `mcp_proposal_json`, `comparison_report_json`, PRIMARY KEY `(brief_id, round)`)
* **`tickets`** (`ticket_id`, `brief_id`, `depends_on_json`, `spec_json`, `status`, `retry_count`, `verify_report_json`, `integration_commit_sha`, PRIMARY KEY `(brief_id, ticket_id)`)
* **`outbox_commands`** (`cmd_id`, `worker_id`, `project_id`, `payload_json`, `created_at_ms`, `dispatched_at_ms`, `acked_at_ms`)
* **`attention_cards`** (`card_id`, `project_id`, `brief_id`, `round`, `ticket_id`, `kind`, `tier`, `downstream_blocked_count`, `priority_score`, `batch_group_id`, `payload_json`, `resolution_json`, `status`, `created_at_ms`, `resolved_at_ms`)

---

## Testing Decisions

### 1. Highest-Level Testing Seam
* **Primary Seam**: The **Axum Router HTTP Service Seam** (`axum::Router` driven via `tower::ServiceExt::oneshot` or an ephemeral local TCP listener backed by a real SQLite WAL temporary database and a local mock HTTP endpoint for `solution-mcp`).
* All tests interact with `panel-hub` exclusively through its external HTTP/SSE endpoints (`/api/v1/auth/*`, `/api/v1/worker/*`, `/api/v1/attention-inbox/*`, `/api/v1/projects/*`, `/api/v1/events/stream`) rather than calling internal DB helpers directly.

### 2. What Makes a Good Test
* **Test end-to-end state invariants, deduplication, and security boundaries across HTTP requests**:
  * **Good test**: Authenticate as a Web user and attempt to call `/api/v1/worker/poll` (expect `401/403`); authenticate with a Worker `Node Token` and attempt to call `/api/v1/attention-inbox` (expect `401/403`); revoke the `Node Token` and verify the very next Worker poll returns `401`.
  * **Good test**: Send overlapping event batches `seq_id = [1, 2, 3]` followed by `[2, 3, 4]` to `POST /api/v1/worker/events` and verify each event is applied once and `last_accepted_seq_id == 4`.
  * **Good test**: Capture the outbound HTTP request made by `BlindMcpClient` to the stubbed `solution-mcp` server during Stage 2 and assert that no substring of `WorkerProposal` exists anywhere in the request headers or body.
  * **Good test**: Freeze a diamond Ticket DAG (`T1 -> (T2, T3) -> T4`) via `POST /api/v1/attention-inbox/:card_id/resolve`, poll as the Worker to verify only `DispatchTicket(T1)` is returned, report `T1 Succeeded` to verify `T2` and `T3` unlock simultaneously, and verify `T4` does not unlock until both `T2` and `T3` report `Succeeded`.

### 3. Modules to Be Tested
* `auth` & `db`: Three-domain credential isolation, Argon2id login, CSRF protection, rate limiting, and Worker token revocation.
* `worker_gateway`: 25s Long-Poll wake/timeout behavior, `(worker_id, seq_id)` idempotency, outbox command acknowledgement, and `ReconcileSnapshot` recovery (both "task still running on worker" and "worker restarted and lost task").
* `workflow_engine` & `mcp_client`: Stage 2 standard dual-proposal vs `fast_track` flow, `BlindMcpClient` payload isolation, `FailedDegraded` transition, and `round + 1` `Superseded` card cleanup.
* `attention_ranker` & `web_api`: ROI score ordering, transitive $N_{\text{downstream}}$ calculation, Quick Batch resolution, Stage 3 DAG topological unlocking, and SSE event emission.

---

## Out of Scope

* Executing Git commands, managing worktrees, or running `pi` processes (belongs to M4 `panel-worker`).
* Generating `McpProposal` via LLMs or Antigravity Python SDK directly inside `panel-hub` (belongs to M3 `solution-mcp`).
* Sanitizing raw repository files (belongs to M4 `panel-worker::sanitizer`; `panel-hub` only receives pre-sanitized payloads).

---

## Further Notes

* **Long-Polling Proxy Safety**: When deployed behind Caddy or Nginx, the reverse proxy `proxy_read_timeout` for `/api/v1/worker/poll` should be set to `>= 35s` so `panel-hub`'s deterministic `25s` timeout always closes the poll cleanly with `204 No Content` before the proxy intervenes.

---

## Tracer-Bullet Tickets (`/to-tickets`)

### Ticket `M2-T1` (Global `#04`): Hub SQLite WAL Storage Layer & Three-Domain Authentication Middleware

**What to build:**  
Deliver the `panel-hub` database schema initialization in SQLite WAL mode and the complete authentication & authorization layer separating Web user sessions (Argon2id login, rate limiting, `HttpOnly` Cookie + CSRF validation) from Worker `Node Token` bearer authentication (SHA-256 hashed tokens with instant revocation).

**Blocked by:** `M1-T1`, `M1-T3`  
**Blocks:** `M2-T2`, `M5-T1`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-hub/Cargo.toml", "crates/panel-hub/src/lib.rs", "crates/panel-hub/src/main.rs", "crates/panel-hub/src/db.rs", "crates/panel-hub/src/auth.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-hub auth::`
  * `cargo test -p panel-hub db::`
  * `cargo clippy -p panel-hub -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] SQLite database initializes with `journal_mode = WAL` and creates all core tables (`users`, `web_sessions`, `workers`, `projects`, `briefs`, `stage2_rounds`, `tickets`, `outbox_commands`, `attention_cards`).
- [ ] `POST /api/v1/auth/login` verifies credentials against Argon2id hashes, enforces brute-force rate limiting (returning `429 Too Many Requests` after threshold failures), and sets an `HttpOnly; Secure; SameSite=Lax` session cookie plus CSRF token.
- [ ] `POST /api/v1/admin/worker-tokens` issues a new Worker `Node Token`, returning the plaintext token once while storing only its SHA-256 hash (`token_sha256`) in `workers`, and `DELETE /api/v1/admin/worker-tokens/:worker_id` immediately revokes the token.
- [ ] Cross-domain boundary test passes: calling `/api/v1/worker/*` with a Web session cookie returns `401 Unauthorized`, calling `/api/v1/admin/*` or `/api/v1/attention-inbox` with a Worker `Node Token` returns `401/403`, and calling `/api/v1/worker/*` with a revoked `Node Token` returns `401 Unauthorized`.

---

### Ticket `M2-T2` (Global `#05`): Worker `25s` Long-Polling Gateway, `(worker_id, seq_id)` Idempotent Ingestion & Reconcile Alignment

**What to build:**  
Deliver the enterprise-proxy-friendly Worker communication gateway (`/api/v1/worker/poll`, `/api/v1/worker/events`, `/api/v1/worker/reconcile`) supporting persistent outbox command delivery, 25-second Long-Polling with instant async wake-up, strict `(worker_id, seq_id)` event deduplication, and reconnect state reconciliation.

**Blocked by:** `M2-T1`  
**Blocks:** `M2-T3`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-hub/src/worker_gateway.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-hub worker_gateway::`
  * `cargo clippy -p panel-hub -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `GET /api/v1/worker/poll?timeout_s=25` immediately returns `200 OK` with pending `Vec<HubCommandEnvelope>` when unacknowledged commands exist in `outbox_commands`.
- [ ] When `outbox_commands` is empty, `GET /api/v1/worker/poll` suspends and either wakes within `< 50ms` via `tokio::sync::Notify` as soon as a new command is enqueued, or returns `204 No Content` upon reaching the timeout ceiling.
- [ ] `POST /api/v1/worker/events` atomically marks `ack_cmd_ids` as acknowledged, processes events with `seq_id > worker.last_ack_seq_id` in order, and silently ignores duplicate or retransmitted events where `seq_id <= worker.last_ack_seq_id` (verified by sending `[1, 2, 3]` then `[2, 3, 4]` and asserting each event applies exactly once and returns `last_accepted_seq_id: 4`).
- [ ] `POST /api/v1/worker/reconcile` inspects `ReconcileSnapshot`: if the Worker reports an active session matching Hub's in-flight command, Hub keeps waiting without re-dispatching; if the Worker reports no active session for an unacknowledged in-flight Stage 2 command, Hub re-queues the command for the next poll, whereas lost Stage 3 `ImplementFlow` sessions retire the in-flight command and surface a `DegradedRecovery` card (`stage3_cold_resume` / `cancel_brief` per `ADR-0017`) rather than blindly re-launching; if the Worker reports an orphan session from a superseded round or cancelled brief, Hub returns its `session_id` in `ReconcileDirective.abort_session_ids`.

---

### Ticket `M2-T3` (Global `#06`): Stage 2 Dual-Proposal Workflow Engine & Anti-Anchoring `BlindMcpClient`

**What to build:**  
Deliver the Stage 1 → Stage 2 workflow state machine in `panel-hub`, including project baseline storage, `RequirementBrief` freezing (`fast_track = true/false`), `BlindMcpClient` integration with `solution-mcp` (physically isolating `WorkerProposal`), `FailedDegraded` fallback handling, and multi-round re-exploration/refinement (`round + 1`) with automatic `Superseded` card cleanup.

**Blocked by:** `M2-T2`, `M1-T2`  
**Blocks:** `M2-T4`, `M5-T3`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-hub/src/workflow_engine.rs", "crates/panel-hub/src/mcp_client.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-hub workflow_engine::`
  * `cargo test -p panel-hub mcp_client::`
  * `cargo clippy -p panel-hub -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] Freezing a `RequirementBrief` transitions the brief to `Stage2SubState::WorkerExploring` (`active_round = 1`) and enqueues `HubCommand::DispatchExplore` in `outbox_commands`.
- [ ] In `fast_track = false` mode, receiving `Stage2ExploreCompleted { repo_facts, worker_proposal }` transitions the brief to `McpSolving` and invokes `BlindMcpClient::submit_blind_solution(&brief, &repo_facts)`.
- [ ] Wire inspection test proves `BlindMcpClient`'s outbound HTTP request to `solution-mcp` contains `RequirementBrief` and `SanitizedRepoFacts` and `0` bytes/fields from `WorkerProposal`.
- [ ] When `solution-mcp` completes with `McpProposal`, `workflow_engine` transitions to `WorkerComparing` and enqueues `HubCommand::DispatchCompare { brief, proposal_round, worker_proposal, mcp_proposal }`.
- [ ] When `solution-mcp` times out or returns an error after retries, `workflow_engine` transitions to `FailedDegraded` and creates a `DegradedRecovery` `AttentionCard` supporting both "Retry MCP" (`FailedDegraded → McpSolving`) and "Degrade to Single-Proposal DAG" (`FailedDegraded → WorkerComparing`).
- [ ] Receiving a valid `ComparisonReport` (passing `ComparisonReport::validate()`) transitions the brief to `WaitDecision` and creates an open `Stage2SpecGate` `AttentionCard` with `downstream_blocked_count` equal to `execution_plan.tickets.len()`.
- [ ] Triggering `Reject & Re-Explore` or `Refine MCP Solution` increments `active_round` to `round + 1`, marks the `round` `AttentionCard` as `Superseded`, and enqueues the corresponding `round + 1` command.

---

> **ADR-0014 / ADR-0015 / ADR-0016 / ADR-0017 更新说明**：原 `M2-T4` 中的逐票 `TicketScheduler`（`DispatchTicket`）已被 `ImplementFlowScheduler`（`PrepareImplementFlowBranch`、`DispatchImplementFlow`、`ReworkStage4`、`CancelBrief`）与 `POST /api/v1/briefs/{brief_id}/spec-query`（`RunSpecQuery` → `SpecQueryAnswered`）取代，且 `Stage 3` 改为直接创建隔离集成工作树（不再因脏 `repo_root` 触发 `PreFlightDirtyTree` 阻断）、按活体/失联分别处理 Stage 3 恢复、并支持全生命周期需求取消（`WorkflowStage::Cancelled`）。详见 `docs/adr/0014`–`0017`。

> **ADR-0025 更新说明**：`QuickBatch` 与 `is_batchable` 已收敛至纯知晓通知（`UnmanagedNotification` 与只读非 `pi` `UnmanagedInteractiveIdle`），不再将提问卡或运维告警纳入自动批处理组；跨项目纯通知批量已读改由 `POST /api/v1/attention-inbox/dismiss-notices` 承担。

### Ticket `M2-T4` (Global `#07`): Stage 3 Ticket DAG Topological Scheduler, Attention Ranker & Web REST/SSE API

**What to build:**  
Deliver the Stage 3 & Stage 4 workflow orchestration and Web API surface: `SpecFrozen` Ticket DAG instantiation, automatic topological unlocking of downstream tickets as upstream tickets reach `Succeeded`, deterministic ROI `AttentionCard` ranking with `QuickBatch` grouping, Stage 4 `AcceptanceBundle` sign-off, and real-time SSE streaming to `panel-web`.

**Blocked by:** `M2-T3`  
**Blocks:** `M5-T2`, `M5-T4`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-hub/src/attention_ranker.rs", "crates/panel-hub/src/web_api.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-hub attention_ranker::`
  * `cargo test -p panel-hub web_api::`
  * `cargo clippy -p panel-hub -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] Approving a Stage 2 `Stage2SpecGate` card transitions the brief to `SpecFrozen` and the project to `WorkflowStage::Implement`, persists all tickets from the (optionally user-adjusted) `TicketDAGDraft`, sets root tickets (`depends_on == []`) to `TicketStatus::Ready`, and enqueues `HubCommand::DispatchTicket` for each root ticket.
- [ ] In a diamond DAG `T1 -> (T2, T3) -> T4`, receiving `TicketSucceeded(T1)` transitions both `T2` and `T3` from `Pending` to `Ready` and enqueues both `DispatchTicket(T2)` and `DispatchTicket(T3)`; receiving `TicketSucceeded(T2)` alone keeps `T4` in `Pending`; subsequently receiving `TicketSucceeded(T3)` immediately transitions `T4` to `Ready` and enqueues `DispatchTicket(T4)`.
- [ ] When all tickets in a brief reach `Succeeded` and the Worker uploads `AcceptanceBundle`, the project transitions to `WorkflowStage::Accept` and creates a `Stage4SignOff` `AttentionCard`; resolving that card enqueues `HubCommand::FinalizeAcceptance`.
- [ ] `GET /api/v1/attention-inbox` returns only `Open` cards sorted strictly descending by `priority_score` (verified with cards having different transitive downstream blocked counts $N_{\text{downstream}}$, stage weights, and wait durations) and groups homogeneous `Tier 1` binary/enum cards under a shared `batch_group_id`.
- [ ] `POST /api/v1/attention-inbox/batch-resolve` resolves all cards in a `batch_group_id` (excluding any user-deselected `exclude_card_ids`) in one transaction and enqueues the corresponding `DecisionReply` commands to the Worker.
- [ ] Every `DecisionReply` carries the ask identity the card was opened with: a `Stage3BlockedQuestion` card records `answer_to { session_id, ask_id }` from the triggering `HumanDecisionRequested` event and its `AttentionResolution` echoes that identity verbatim, so the Worker can deliver the answer to the `/ipc/v1/human/ask` that is waiting (`docs/adr/0006-decisions-are-delivered-by-the-ask-identity.md`).
- [ ] `GET /api/v1/events/stream` emits valid SSE frames on card creation, card resolution/superseding, Stage 2 substate changes, Stage 3 ticket status changes, and agent telemetry updates.
