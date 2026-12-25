# M1 `panel-protocol` 模块实施 Spec、工票拆解与验收标准

> **模块定位**：全系统唯一的跨模块契约、状态机迁移守卫（State Transition Guards）、纯函数结构校验器、JSON Schema 生成器与 TypeScript 类型导出单一事实源（Single Source of Truth）。  
> **依赖边界**：纯数据结构与纯函数校验层，**严禁依赖任何网络、文件 I/O、异步运行时（Tokio）或数据库驱动**。  
> **关联文档**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [stage2-dual-proposal.md](file:///home/zd/panel/docs/specs/stage2-dual-proposal.md) · [ADR-0020](file:///home/zd/panel/docs/adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md)
>
> > **ADR-0020 状态说明**：Stage 2 主链路已由旧版 `Stage2ReadOnlyWorktree` / `submit_stage2_*` / 盲 MCP 双方案（已暂停 Suspended，仅保留枚举兼容历史数据）升级为持久单会话 `Stage2GrillSession`（`Stage2SubState::WrappingUp`、`Stage2ChatTurn`、`Stage2SpecSnapshot`、`DispatchStage2GrillCommand`、`Stage2GrillTurnCompletedEvent`、`Stage2WrapUpCompletedEvent`）与共享 `IntegrationWorktree`。

> **关联文档**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [ADR-0024](file:///home/zd/panel/docs/adr/0024-archive-driven-worktree-reclamation-and-subagent-convergence.md)

> **ADR-0024 状态说明（归档回收契约与清理失败告警）**：
> * `HubCommand` 新增 `ArchiveBrief { project_id, brief_id, already_accepted }` 与 `RetryWorktreeCleanup { project_id, brief_id, paths, branches }`；`ReconcileDirective` 新增 `retained_briefs_by_project: BTreeMap<String, Vec<String>>` 用于 Worker 启动/重连白名单孤儿 GC。
> * `WorkerEvent` 新增 `AcceptanceFinalized { project_id, brief_id, mode, accepted_at_ms }` 与 `WorktreeCleanupFailed { project_id, brief_id, failed_paths, failed_branches, reason }`。
> * `AttentionKind` 新增 `WorktreeCleanupFailed`（`TierOne`、`batch` 牌堆、归档豁免可见），配套动作常量 `CARD_OPTION_RETRY_WORKTREE_CLEANUP` 与 `CARD_OPTION_DISMISS_WORKTREE_CLEANUP`。
> * `ProjectHealthCode` 新增 `WorktreeHygiene`（`Warning` 级别，不自动弹出 `AttentionCard`）。

---

## Problem Statement

在构建跨公网主控端（`panel-hub`）、外网高算力方案服务（`solution-mcp`）、内网工作电脑守护进程（`panel-worker`）、前端决策控制台（`panel-web`）与编码 Agent 扩展插件（`pi-panel-bridge`）的多 Agent 控制面时，跨语言（Rust 与 TypeScript）和跨进程（HTTPS Long-Polling、JSON-RPC、本地 Loopback IPC、SSE）的数据契约极易发生漂移：
1. 如果各模块各自维护状态枚举或 JSON 字段，前端和插件在运行期才会暴露反序列化失败或字段缺失；
2. 如果状态机合法迁移规则（如 Stage 2 是否允许跳过 `McpSolving`、Stage 3 工票是否必须经过 `VerifyingTicket` 和 `MergingIntegration` 才能标为 `Succeeded`）分散在服务端和客户端各处，会导致非法状态跳转和幂等恢复不一致；
3. 如果 Stage 2 产出的 `ComparisonReport` 和 `TicketDAGDraft` 缺乏统一的结构级不变量校验（如 DAG 环路检测、可并发兄弟工票的 `owned_paths` 重叠冲突检测、拒绝外网方案时必填 `<REPO_ROOT>/...` 代码证据），错误载荷将流入下游调度器并引发执行死锁或确认偏见。

---

## Solution

将所有跨模块共享的领域模型、状态机迁移纯函数、DAG 与对比报告不变量校验器、上下行通信帧以及 JSON Schema / TypeScript 类型导出器收敛至零 I/O 的 `panel-protocol` 模块：
1. **编译期与运行期统一契约**：在 Rust 侧统一定义所有枚举与结构体，并通过 `export_schemas` 导出标准 JSON Schema（`.schema.json`）与 TypeScript 类型声明（`.d.ts`），供 `panel-web` 与 `pi-panel-bridge` 直接消费；
2. **纯函数状态机守卫**：将 `WorkflowStage`、`Stage2SubState`、`TicketStatus`、`AgentRunState` 的迁移合法性封装为无副作用纯函数，作为全系统唯一的状态迁移裁判；
3. **前置结构不变量校验**：内置 `TicketDAGDraft::validate()` 与 `ComparisonReport::validate()`，使 `panel-worker`（在 L1 插件 Turn 内自修时）和 `panel-hub`（在落库流转前）调用完全相同的校验逻辑。

---

## User Stories

1. As a **Commander (Human-on-the-Loop)**, I want the four-stage workflow (`Discuss` → `Specify` → `Implement` → `Accept`) to enforce strict state transition guards, so that no agent or bug can skip architecture approval or two-phase verification before marking work complete.
2. As a **Commander**, I want `Stage2SubState` to enforce `WorkerExploring → McpSolving → WorkerComparing → WaitDecision → SpecFrozen` in standard dual-proposal mode while permitting `WorkerExploring → WaitDecision` only when `fast_track == true`, so that standard requirements always receive blind external cross-validation while small tasks can move fast.
3. As a **Commander**, I want `TicketStatus` transitions to require passing through both `VerifyingTicket` (Phase A) and `MergingIntegration` (Phase B) before reaching `Succeeded`, so that no ticket can be marked done without passing its own tests and cleanly merging into the integration branch.
4. As a **Commander**, I want `ComparisonReport::validate()` to reject any non-fast-track comparison report that lacks `mcp_steelman_strengths` or rejects an `McpProposal` item without a `<REPO_ROOT>/...` `code_reference`, so that the local agent cannot lazily dismiss external architecture ideas out of confirmation bias.
5. As a **Commander**, I want `TicketDAGDraft::validate()` to detect dependency cycles (self-loops and multi-node cycles) and missing dependency IDs before Stage 2 finishes, so that Stage 3 never deadlocks on an unresolvable ticket graph.
6. As a **Commander**, I want `TicketDAGDraft::validate()` to detect when two concurrently executable tickets (tickets without a direct or transitive dependency path between them) declare overlapping `owned_paths` globs, so that parallel Git worktrees do not clobber the same files and trigger avoidable merge conflicts.
7. As a **Commander**, I want `TicketDAGDraft::validate()` to allow two tickets to share `owned_paths` globs when one ticket explicitly depends on the other (directly or transitively), so that sequential tickets can safely evolve the same module one after another.
8. As a **Commander**, I want every `TicketDraftItem` in `TicketDAGDraft` to require at least one non-empty `verify_cmds` entry and at least one `owned_paths` pattern, so that no ticket enters Stage 3 without an automated verification gate and file boundary.
9. As a **`panel-hub` Developer**, I want `HubCommandEnvelope` and `WorkerEventEnvelope` to carry monotonic `seq_id`, `cmd_id`, timestamps, and strongly typed tagged union payloads, so that 25-second Long-Polling and event ingestion can deduplicate retries deterministically.
10. As a **`panel-hub` Developer**, I want a canonical `ReconcileSnapshot` and `ReconcileDirective` contract, so that whenever a `panel-worker` reconnects after an enterprise proxy timeout or process restart, Hub and Worker can reconcile running sessions, abort orphan processes, and re-queue lost commands.
11. As a **`solution-mcp` Developer**, I want dedicated request/response schemas for `submit_solution`, `get_solution_status`, and `refine_solution` that physically exclude `WorkerProposal` fields, so that blind dual-proposal generation is guaranteed at the schema and type boundary.
12. As a **`panel-worker` & `pi-panel-bridge` Developer**, I want typed `LocalIpcRequest` and `LocalIpcResponse` contracts (including structured `ValidationOrSanitizerViolation` items with exact `field_path` and remediation hints), so that L1 tools can feed validation errors straight back to `pi` for in-turn self-repair.
13. As a **`panel-web` Developer**, I want `AttentionCard`, `AttentionKind`, `AttentionPriorityFactors`, and `AttentionResolution` exported directly to TypeScript `.d.ts` and JSON Schema, so that the Attention Inbox and Quick Batch actions compile against the exact Rust wire types without manual synchronization.
14. As a **`panel-web` Developer**, I want `AcceptanceBundle` and `ContractDiffSummary` to have a strict, source-code-free schema representing file diff stats, public trait/interface signature diffs, and verification command results, so that Stage 4 sign-off can be rendered cleanly on the public console without leaking private implementation code.
15. As a **CI / Build Maintainer**, I want a deterministic `export_schemas --check` CLI command in `panel-protocol`, so that CI fails immediately if any Rust contract change is not reflected in the committed `.schema.json` and `.d.ts` artifacts.

---

## Implementation Decisions

### 1. Module Architecture & Zero-I/O Invariant
* `panel-protocol` is organized into five cohesive internal domains:
  * **State Machine Domain (`state`)**: Defines `WorkflowStage`, `Stage2SubState`, `TicketStatus`, `AgentRunState`, and their pure transition guard methods (`can_transition_to`).
  * **Core Business Domain (`domain`)**: Defines `RepoBaselineFacts`, `RequirementBrief`, `SanitizedRepoFacts`, `ProposalBody` (`WorkerProposal` / `McpProposal` / `SynthesizedProposal`), `RealityCheckItem`, `ComparisonReport`, `TicketSpec`, `VerifyCmdResult`, `VerifyReport`, `ContractDiffSummary`, `AcceptanceBundle`, `AttentionCard`, `AttentionKind`, `AttentionTier`, `AttentionPriorityFactors`, `AttentionResolution`, `HumanAskIdentity` and `Tier2ApprovalTarget`. The first two carry the `{ session_id, ask_id }` pair a card and its resolution need so a `DecisionReply` reaches the `/ipc/v1/human/ask` that is waiting (`docs/adr/0006-decisions-are-delivered-by-the-ask-identity.md`); `Tier2ApprovalTarget { ticket_id, tool_name, target }` is the operation a `Tier2ApprovalGate` card gates, echoed onto the resolution **only when the Commander allowed it** so the Worker can hold it as a one-shot approval for the resumed session (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
  * **DAG & Report Validation Domain (`dag` & `validation`)**: Implements topological sorting (Kahn's algorithm + DFS cycle path reconstruction), transitive reachability matrix calculation for parallel `owned_paths` glob overlap detection, and `ComparisonReport` anti-bias invariant checks.
  * **Wire & IPC Envelopes Domain (`wire` & `ipc`)**: Defines `HubCommandEnvelope`, `HubCommand`, `WorkerEventEnvelope`, `WorkerEvent`, `WorkerEventBatch`, `EventsAccepted` (the reply to an upload: the new `last_accepted_seq_id`, plus the applied, ignored and outbox-acknowledged ids — one definition, deserialised by both `panel-hub` and `panel-worker`), `ReconcileSnapshot`, `ReconcileDirective`, `McpToolSchemas` (`SubmitSolutionArgs`, `GetSolutionStatusArgs`, `RefineSolutionArgs`), and `LocalIpcProtocol` (`Stage2ExploreSubmitRequest`, `Stage2CompareSubmitRequest`, `Tier2GateCheckRequest`, `HumanAskRequest`, `UnmanagedHeartbeatRequest`, `IpcValidationErrorResponse`).
  * **Schema & TypeScript Exporter (`export_schemas`)**: Binary target generating JSON Schema Draft 2020-12 files and TypeScript declaration files, supporting `--write` (generate) and `--check` (verify zero diff).
* **Dependency Rule**: Only `serde`, `serde_json`, `schemars`, `ts-rs` (or equivalent pure-Rust TS generator), `thiserror`, and `globset` (or pure glob AST intersection helper) are permitted. No `tokio`, `reqwest`, `sqlx`, or `std::fs` (except inside the standalone `export_schemas` CLI binary).
* **Test-Only Dependency Rule** (decision D2): a `[dev-dependencies]` entry may sit outside the list above when it carries no async runtime, network stack, or database driver into `Cargo.lock` — `jsonschema` with `default-features = false` is the sanctioned example, because schema-conformance tests must validate the committed artifacts with a real Draft 2020-12 implementation. A dev-dependency that pulls in `tokio`, `reqwest`, `rustls`, or `sqlx` (e.g. `jsonschema` with default features) remains forbidden, and dev-dependencies never reach the compiled library or its consumers.

### 2. State Machine Transition Matrix Decisions

```rust
// Decision prototype: exact state enum & transition guard signatures
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStage {
    Discuss,
    Specify,
    Implement,
    Accept,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage2SubState {
    WorkerExploring,
    McpSolving,
    WorkerComparing,
    WaitDecision,
    SpecFrozen,
    FailedDegraded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    Pending,
    Ready,
    Running,
    VerifyingTicket,
    MergingIntegration,
    Succeeded,
    Blocked,
    Failed,
}

impl Stage2SubState {
    pub fn can_transition_to(self, next: Stage2SubState, fast_track: bool) -> Result<(), ProtocolError>;
}

impl TicketStatus {
    pub fn can_transition_to(self, next: TicketStatus) -> Result<(), ProtocolError>;
}

impl WorkflowStage {
    pub fn can_transition_to(self, next: WorkflowStage) -> Result<(), ProtocolError>;
}

impl AgentRunState {
    pub fn can_transition_to(self, next: AgentRunState) -> Result<(), ProtocolError>;
}
```

* **`Stage2SubState` Allowed Transitions**:
  * `WorkerExploring → McpSolving`: Valid only when `fast_track == false`.
  * `WorkerExploring → WaitDecision`: Valid only when `fast_track == true`.
  * `WorkerExploring → WorkerExploring`: Valid (idempotent retry / reconcile continuation).
  * `McpSolving → WorkerComparing`: Valid when `McpProposal` completes.
  * `McpSolving → FailedDegraded`: Valid when `solution-mcp` exhausts retries or times out.
  * `FailedDegraded → McpSolving`: Valid when human retries external MCP.
  * `FailedDegraded → WorkerComparing`: Valid when human degrades to single-proposal DAG decomposition.
  * `WorkerComparing → WaitDecision`: Valid when `ComparisonReport` passes validation.
  * `WaitDecision → SpecFrozen`: Valid when human approves the spec and ticket DAG.
  * `WaitDecision → WorkerExploring`: Valid when human rejects and requests re-exploration (`round + 1`).
  * `WaitDecision → McpSolving`: Valid when human requests `refine_solution` (`round + 1`).
  * All other transitions return `Err(ProtocolError::InvalidStateTransition)`.
* **`TicketStatus` Allowed Transitions**:
  * `Pending → Ready` (when all `depends_on` tickets reach `Succeeded`).
  * `Ready → Running` (when dispatched to a Worker worktree).
  * `Running → VerifyingTicket` (agent signals completion; enters Phase A).
  * `Running → Blocked` (Tier 2 gate or `ask_human_decision` waiting for human resolution).
  * `Running → Failed` (unrecoverable crash or abort).
  * `Blocked → Running` (human resolves blocking `AttentionCard`).
  * `Blocked → Failed` (human rejects/aborts ticket).
  * `VerifyingTicket → Running` (Phase A fails within retry budget; feedback fed back to agent).
  * `VerifyingTicket → Failed` (Phase A exhausts `max_verify_retries`).
  * `VerifyingTicket → MergingIntegration` (Phase A all green; acquires `IntegrationMergeLock` for Phase B).
  * `MergingIntegration → Running` (Phase B merge conflict or post-merge test failure within retry budget; feedback fed back to agent).
  * `MergingIntegration → Failed` (Phase B exhausts retry budget).
  * `MergingIntegration → Succeeded` (Phase B all green and integration branch fast-forwarded).
  * **Forbidden shortcuts**: `Running → Succeeded`, `VerifyingTicket → Succeeded`, `Pending → Running` are strictly rejected.
* **`WorkflowStage` Allowed Transitions** (decision D1):
  * `Discuss → Specify` (the `RequirementBrief` is frozen and Stage 2 opens).
  * `Specify → Implement` (the spec and ticket DAG are `SpecFrozen`).
  * `Implement → Accept` (every ticket reached `Succeeded` and the integration branch is green).
  * `Accept` is terminal; no stage may be skipped, replayed, or walked backwards, and there are no self-transitions (replay idempotency belongs to `(worker_id, seq_id)` dedup, not to the stage machine).
* **`AgentRunState` Allowed Transitions** (decision D1 + `ADR-0018`):
  * `Starting → Running`, `Starting → Idle`, `Starting → Failed`, `Starting → Aborted` (spawn succeeded, interactive session started idle, spawn failed, spawn cancelled).
  * `Running ↔ Idle` (interactive turn completed into `Idle` and resumed on next turn).
  * `Running → AwaitingHuman` (a blocking `AttentionCard` is open), `Running → Completed`, `Running → Failed`, `Running → Aborted`.
  * `Idle → AwaitingHuman`, `Idle → Completed`, `Idle → Failed`, `Idle → Aborted`.
  * `AwaitingHuman → Running` (the human resolved the card), `AwaitingHuman → Failed`, `AwaitingHuman → Aborted`.
  * `Completed`, `Failed`, and `Aborted` are terminal; no state replays itself, so `Aborted → Running` reconnect recovery is a `ReconcileSnapshot` decision, not a run transition.
* **Forbidden in every matrix**: any pair not enumerated above returns `Err(ProtocolError::InvalidStateTransition)`.

### 3. `TicketDAGDraft` & `ComparisonReport` Validation Decisions
* **`TicketDAGDraft::validate(&self) -> Result<Vec<String>, DagValidationError>`**:
  1. Rejects empty `tickets` list (`DagValidationError::EmptyTickets`) or duplicate `ticket_id` (`DagValidationError::DuplicateTicketId`).
  2. Rejects any ticket referencing an unknown `depends_on` ID (`DagValidationError::UnknownDependency`).
  3. Runs topological sort; if visited count < total tickets, reconstructs and returns the exact cycle path (`DagValidationError::CycleDetected { cycle_path }`).
  4. Rejects any ticket with empty `verify_cmds` or blank command strings (`DagValidationError::EmptyVerifyCommands`), or empty `owned_paths` or blank glob patterns (`DagValidationError::EmptyOwnedPaths`).
  5. Computes transitive reachability (`A` reaches `B` or `B` reaches `A`). For every unordered pair of tickets `(Ti, Tj)` that are **unreachable from each other** (i.e. can execute concurrently), checks whether any glob pattern in `Ti.owned_paths` overlaps with `Tj.owned_paths` (via normalized prefix/glob intersection). If an overlap exists, returns `DagValidationError::ParallelOwnedPathOverlap { ticket_a, ticket_b, pattern }`.
  6. Returns the deterministic topological order `Vec<String>` on success.
* **`ComparisonReport::validate(&self) -> Result<(), ReportValidationError>`**:
  1. Validates `self.execution_plan.validate()?`.
  2. Confirm `schema_version == "stage2.v2"`.
  3. When `self.fast_track == false`:
     * Requires `mcp_steelman_strengths` to contain at least 1 non-empty item (`ReportValidationError::MissingSteelmanStrengths`).
     * Requires `reality_checks` to be non-empty.
     * For every entry in `rejected_from_mcp`, verifies that `code_reference` starts with `<REPO_ROOT>/` and contains a non-empty relative path (and optional `:start-end` line range) and `reason` is non-empty (`ReportValidationError::RejectionMissingCodeReference`).

### 4. Wire & Local IPC Contract Decisions
* Every `HubCommandEnvelope` and `WorkerEventEnvelope` uses `#[serde(tag = "type", content = "data", rename_all = "snake_case")]` for inner enum variants so TypeScript discriminated unions work idiomatically.
* `IpcValidationErrorResponse` returns HTTP `422 Unprocessable Entity` with a structured vector of `ViolationEntry { source: "schema" | "dag" | "report" | "sanitizer", field_path: String, code: String, message: String, remediation_hint: String }` so L1 `pi-panel-bridge` can format actionable self-repair prompts for `pi`.

---

## Testing Decisions

### 1. Highest-Level Testing Seam
* **Primary Seam**: The public crate boundary of `panel-protocol` (`panel_protocol::*` public functions, serde JSON serialization/deserialization round-trips, and the compiled `export_schemas` validator against generated `.schema.json` files).
* Because `panel-protocol` is a zero-I/O pure contract and validation crate, **100% of tests run at the public API boundary** with real domain structs and real JSON payloads — zero mocks, zero stubs, and zero internal private-function tests.

### 2. What Makes a Good Test
* **Test contract invariants and state machine laws, never boilerplate**:
  * **Good test**: Exhaustively test `Stage2SubState::can_transition_to` across `fast_track = true/false` and verify that illegal shortcuts (like `Running → Succeeded` in `TicketStatus`) are rejected while legal retry loops (`MergingIntegration → Running → VerifyingTicket → MergingIntegration → Succeeded`) succeed.
  * **Good test**: Feed complex DAGs (diamond graph, disconnected components, self-loop, 3-node cycle, parallel overlapping globs vs sequential overlapping globs) to `TicketDAGDraft::validate()` and assert exact error variants.
  * **Good test**: Serialize every `HubCommandEnvelope` and `WorkerEventEnvelope` variant to JSON and validate against the exported JSON Schema Draft 2020-12 to prove Rust ↔ TypeScript wire compatibility.
  * **Bad test (Forbidden)**: Asserting that a struct field getter returns the value just assigned to it, counting files in `src/`, or testing `Debug` string formatting.

### 3. Modules to Be Tested
* `state`: `WorkflowStage`, `Stage2SubState`, `TicketStatus`, `AgentRunState` transition matrices.
* `domain` & `validation`: `ComparisonReport::validate()` steelman and `<REPO_ROOT>/...` evidence-based rejection invariants.
* `dag`: `TicketDAGDraft::validate()` cycle detection, missing dependency detection, and parallel vs sequential `owned_paths` overlap rules.
* `wire`, `ipc`, and `export_schemas`: JSON round-trip and Schema conformance for all commands, events, MCP tool payloads, and IPC error responses.

---

## Out of Scope

* Regex/entropy secret scanning and AST control-flow line counting (belongs to M4 `panel-worker::sanitizer`).
* SQLite persistence queries or HTTP route handlers (belongs to M2 `panel-hub`).
* Subprocess management or Git worktree filesystem operations (belongs to M4 `panel-worker` and M6 `PiDriver`).

---

## Further Notes

* **Glob Overlap Algorithm**: Two glob patterns `p1` and `p2` in `owned_paths` overlap if their normalized path prefixes share a common ancestor where one pattern includes a wildcard (`*` or `**`) covering the other, or if their static paths are identical (e.g., `crates/panel-hub/src/**` overlaps with `crates/panel-hub/src/auth.rs`, whereas `crates/panel-hub/**` and `crates/panel-worker/**` are disjoint).

---

## Tracer-Bullet Tickets (`/to-tickets`)

### Ticket `M1-T1` (Global `#01`): Workflow State Machine Guards & Core Domain Payloads

**What to build:**  
Deliver the complete, compiling `panel-protocol` crate foundation containing all four-stage workflow state enums (`WorkflowStage`, `Stage2SubState`, `TicketStatus`, `AgentRunState`), their deterministic transition guard pure functions (`can_transition_to`), and all Stage 1–4 domain payload types (`RepoBaselineFacts`, `RequirementBrief`, `SanitizedRepoFacts`, `ProposalBody`, `RealityCheckItem`, `ComparisonReport`, `TicketDAGDraft`, `TicketSpec`, `VerifyReport`, `AcceptanceBundle`, `AttentionCard`, and `AttentionResolution`) with full JSON serialization and `JsonSchema` derive support.

**Blocked by:** None (can start immediately)  
**Blocks:** `M1-T2`, `M1-T3`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-protocol/Cargo.toml", "crates/panel-protocol/src/lib.rs", "crates/panel-protocol/src/state.rs", "crates/panel-protocol/src/domain.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-protocol state::`
  * `cargo test -p panel-protocol domain::`
  * `cargo clippy -p panel-protocol -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `Stage2SubState::can_transition_to(next, fast_track)` rejects `WorkerExploring → WaitDecision` when `fast_track == false` with `ProtocolError::InvalidStateTransition`, and allows it when `fast_track == true`.
- [ ] `Stage2SubState::can_transition_to` permits legal recovery transitions (`McpSolving → FailedDegraded`, `FailedDegraded → McpSolving`, `FailedDegraded → WorkerComparing`, `WaitDecision → WorkerExploring`, `WaitDecision → McpSolving`) and rejects backward or terminal transitions out of `SpecFrozen`.
- [ ] `TicketStatus::can_transition_to` enforces the Two-Phase Verification pipeline (`Pending → Ready → Running → VerifyingTicket → MergingIntegration → Succeeded`), permitting retry loops (`VerifyingTicket → Running` and `MergingIntegration → Running`) while rejecting `Running → Succeeded` and `VerifyingTicket → Succeeded`.
- [ ] All Stage 1–4 domain types (`RepoBaselineFacts`, `RequirementBrief`, `SanitizedRepoFacts`, `ProposalBody`, `ComparisonReport`, `TicketDAGDraft`, `AcceptanceBundle`, `AttentionCard`) serialize and deserialize cleanly with `snake_case` enum tags and preserve round-trip equality in unit tests.
- [ ] `crates/panel-protocol/Cargo.toml` contains zero async runtime, network, or database dependencies.

---

### Ticket `M1-T2` (Global `#02`): `TicketDAGDraft` Topological Validator & `ComparisonReport` Anti-Bias Invariants

**What to build:**  
Deliver the pure-function validation engine for `TicketDAGDraft::validate()` and `ComparisonReport::validate()` so any Stage 2 output is guaranteed to form an acyclic, dependency-complete, parallel-path-safe ticket DAG and satisfy all anti-confirmation-bias evidence rules before being accepted by Worker IPC or Hub.

**Blocked by:** `M1-T1`  
**Blocks:** `M1-T3`, `M4-T1`, `M2-T3`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-protocol/src/dag.rs", "crates/panel-protocol/src/validation.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-protocol dag::`
  * `cargo test -p panel-protocol validation::`
  * `cargo clippy -p panel-protocol -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `TicketDAGDraft::validate()` returns deterministic topological order `Ok(Vec<String>)` for valid linear, tree, and diamond ticket graphs.
- [ ] `TicketDAGDraft::validate()` returns `Err(DagValidationError::EmptyTickets)` when `tickets` is empty, `Err(DagValidationError::DuplicateTicketId)` on duplicate IDs, and `Err(DagValidationError::UnknownDependency { ticket_id, unknown_dep })` when `depends_on` references a non-existent ticket.
- [ ] `TicketDAGDraft::validate()` detects both self-loops (`T1 -> T1`) and multi-node cycles (`T1 -> T2 -> T3 -> T1`) and returns `Err(DagValidationError::CycleDetected { cycle_path })` containing the cycle nodes.
- [ ] `TicketDAGDraft::validate()` returns `Err(DagValidationError::EmptyVerifyCommands { ticket_id })` if any ticket has empty `verify_cmds` or whitespace-only command strings, and `Err(DagValidationError::EmptyOwnedPaths { ticket_id })` if `owned_paths` is empty.
- [ ] `TicketDAGDraft::validate()` computes transitive dependency reachability and returns `Err(DagValidationError::ParallelOwnedPathOverlap { ticket_a, ticket_b, pattern })` when two concurrent (mutually unreachable) tickets have overlapping `owned_paths` globs (e.g., `crates/panel-hub/src/**` and `crates/panel-hub/src/db.rs`).
- [ ] `TicketDAGDraft::validate()` succeeds when two tickets with overlapping `owned_paths` have a direct or transitive dependency relationship (`T2` depends on `T1`, or `T3` depends on `T2` which depends on `T1`).
- [ ] `ComparisonReport::validate()` passes for valid `fast_track = true` reports (without requiring `mcp_steelman_strengths`), and in `fast_track = false` mode rejects reports with empty `mcp_steelman_strengths` or any `rejected_from_mcp` item whose `code_reference` does not start with `<REPO_ROOT>/`.

---

### Ticket `M1-T3` (Global `#03`): Wire Envelopes, Local IPC Contracts, MCP Schemas & TypeScript/JSON Schema Exporter

**What to build:**  
Deliver the cross-process communication envelopes (`HubCommandEnvelope`, `WorkerEventEnvelope`, `ReconcileSnapshot`, `ReconcileDirective`, `McpToolSchemas`, `LocalIpcRequest/Response`) and the `export_schemas` CLI binary that generates and verifies JSON Schema (`.schema.json`) and TypeScript (`.d.ts`) contract files for `panel-web` and `pi-panel-bridge`.

**Blocked by:** `M1-T1`, `M1-T2`  
**Blocks:** `M2-T1`, `M3-T1`, `M4-T2`, `M5-T1`, `M6-T1`, `M6-T2`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-protocol/src/wire.rs", "crates/panel-protocol/src/ipc.rs", "crates/panel-protocol/src/bin/export_schemas.rs", "schemas/**"]`
* `verify_cmds`:
  * `cargo test -p panel-protocol`
  * `cargo run -p panel-protocol --bin export_schemas -- --check`

**Acceptance Criteria (验收标准):**
- [ ] `HubCommandEnvelope` and `HubCommand` cover all 7 control-plane directives (`ScanBaseline`, `DispatchExplore`, `DispatchCompare`, `DispatchTicket`, `DecisionReply`, `AbortSession`, `FinalizeAcceptance`) with tagged-union serde representation (`{"type": "...", "data": {...}}`).
- [ ] `WorkerEventEnvelope`, `WorkerEventBatch`, `ReconcileSnapshot`, and `ReconcileDirective` encode monotonic `seq_id: u64`, `ack_cmd_ids: Vec<String>`, active session lists, and stage artifact payloads.
- [ ] `McpToolSchemas` defines `SubmitSolutionArgs`, `GetSolutionStatusArgs`, `GetSolutionStatusResult`, and `RefineSolutionArgs`, and structural inspection confirms `SubmitSolutionArgs` has zero fields capable of carrying `WorkerProposal`.
- [ ] `LocalIpcProtocol` defines request and response types for `/ipc/v1/stage2/submit-explore`, `/ipc/v1/stage2/submit-compare`, `/ipc/v1/tier2/gate-check`, `/ipc/v1/human/ask`, and `/ipc/v1/unmanaged/heartbeat`, including structured `422` `IpcValidationErrorResponse` with `field_path`, `code`, and `remediation_hint`.
- [ ] Running `cargo run -p panel-protocol --bin export_schemas -- --write` writes deterministic JSON Schema files and TypeScript `.d.ts` definitions under `schemas/`, and running with `--check` exits `0` when up-to-date and non-zero if any schema drifts.
- [ ] Automated round-trip tests serialize sample instances of every `HubCommandEnvelope`, `WorkerEventEnvelope`, and `LocalIpcRequest/Response` variant and validate them against the generated JSON Schemas.
