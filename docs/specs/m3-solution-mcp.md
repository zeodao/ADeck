# M3 `solution-mcp` 模块实施 Spec、工票拆解与验收标准

> **模块定位**：外网侧受独立 Bearer Token 保护的高阶方案生成 MCP 服务（Rust + 内置受控 Python Runner `agy_runner.py`），仅接收 `RequirementBrief` 与脱敏 `SanitizedRepoFacts`，调度可插拔强推理后端（首选 Antigravity Python SDK Runner）独立生成显式标注 `assumptions` 的 `McpProposal`。  
> **依赖边界**：依赖 `panel-protocol`（M1）；与 `panel-hub`（M2）的 Web 用户登录态及 Worker `Node Token` 完全隔离；**不接触任何企业私有业务实现源码，也不接触 `WorkerProposal`**。  
> **关联文档**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [stage2-dual-proposal.md](file:///home/zd/panel/docs/specs/stage2-dual-proposal.md)

---

## Problem Statement

在双域物理隔离的架构下，工作电脑处于受限内网（无法直接访问 Google / 外网顶级推理模型或 Antigravity Python SDK 规划环境），而外网主机具备完整的高阶推理资源。要利用外网算力辅助 Stage 2 架构设计，必须解决以下核心问题：
1. **长耗时推理阻塞与连接超时**：高阶模型或 Antigravity SDK 进行深度架构推演往往需要 20~120 秒，若采用同步 HTTP 请求-响应，极易触发网关超时或阻塞调用端线程。
2. **盲出方案的假设黑盒化**：外网模型只能看到 `RequirementBrief` 和脱敏后的模块拓扑与公共接口契约（`SanitizedRepoFacts`），看不到函数内部实现；如果外网模型隐式假定了某个内部实现细节而未明确标注，下游 Worker 在对比融合时就容易漏检不兼容假设。
3. **非结构化输出与进程失控风险**：大模型或外部 Python SDK Runner 偶尔会输出损坏的 JSON、遗漏必填的 `assumptions` 字段，或者在异常时挂起成为僵尸进程；此外，由于服务暴露在外网主机的受保护端口上，若缺乏独立的 Token 鉴权与并发配额限制，存在被未授权调用耗尽算力配额的风险。

---

## Solution

构建独立的 Rust MCP 服务 `solution-mcp`，配对轻量无状态的 Python Antigravity SDK Runner：
1. **独立域 C Bearer Token 鉴权与并发配额（`token_auth`）**：维护独立于 `panel-hub` 的 MCP Token 校验器，支持每 Token 最大并发任务数限制（超出返回 `429 Too Many Requests`）。**逐次调用的持久化审计日志不随首发交付**：本服务刻意不持有数据库；可观测手段为进程级 `stderr` 诊断输出（鉴权失败、配额拒绝各一行，以及每次任务状态迁移一行，含 `token_id`、`task_id`、状态与耗时；实现见 `crates/solution-mcp/src/diagnostics.rs`）与 `JobManager` 的内存任务记录（见 `docs/adr/0004-mcp-invocation-audit-is-not-shipped.md`）。
2. **异步 Job 状态机与超时进程组回收（`job_manager` & `mcp_server`）**：通过标准 JSON-RPC / Streamable HTTP 暴露三个 MCP 工具：
   * `submit_solution`：校验入参并立即创建异步任务返回 `{ task_id, status: "queued" }`；
   * `get_solution_status`：查询任务进度（`queued` / `running` / `succeeded` / `failed`）及最终通过 `ProposalBody` Schema 校验的 `McpProposal`；
   * `refine_solution`：在用户于 Stage 2 选择“仅重跑 MCP 方案”时，关联上一轮 `previous_task_id`、人工反馈与代码冲突约束生成新一轮任务。
3. **可插拔 `SolutionBackend` 与单次 Schema 自修闭环（`backend` & `agy_runner.py`）**：
   * 定义 `SolutionBackend` Trait，首发实现 `AntigravitySdkBackend`（通过受控子进程 `stdin/stdout` JSON 协议调用 `runners/agy_runner.py`），并内置 `LlmApiBackend` 与测试用 `MockSolutionBackend`；
   * 在 System Prompt 与输出校验层强制要求 `McpProposal.source == ProposalSource::SolutionMcp` 且 `assumptions` 非空（明确区分 `verified_in_repo` 与 `inferred`）；
   * 若 Runner 首次返回的 JSON 不符合 `ProposalBody` Schema 或缺失 `assumptions`，包装器自动附带精确的 Schema 错误原因重试 1 次；若超时则立即强杀整个 Python 子进程组（`kill_on_drop` / process group kill），杜绝僵尸进程。

---

## User Stories

1. As a **`panel-hub` Client**, I want to authenticate to `solution-mcp` using a dedicated `Authorization: Bearer <mcp_token>` header that is completely separate from Web user cookies and Worker `Node Token` credentials, so that credential compromise in one domain never grants access to another.
2. As a **System Administrator**, I want `solution-mcp` to enforce per-token concurrency and rate quotas (returning `429 Too Many Requests` when exceeded) and to emit a process-level diagnostic line for every job — token ID, task ID, state, and elapsed duration — plus one for each authentication and quota rejection, so that external reasoning compute cannot be abused and its use is reconstructable from the host's `stderr` log. The diagnostic line *is* the deliverable: a durable per-invocation audit log is deliberately not shipped (`docs/adr/0004-mcp-invocation-audit-is-not-shipped.md`).
3. As a **`panel-hub` Client**, I want `submit_solution` to validate `RequirementBrief` and `SanitizedRepoFacts`, enqueue an asynchronous generation job, and return `{ task_id, status: "queued" }` in under 50ms, so that `panel-hub` never blocks on long-running LLM inference.
4. As a **`panel-hub` Client**, I want `submit_solution` to reject any request payload containing unknown fields or any `worker_proposal` key with a JSON-RPC invalid params error (`-32602`), enforcing blind proposal isolation at the server ingress boundary.
5. As a **`panel-hub` Client**, I want `get_solution_status` to return the live status (`queued`, `running`, `succeeded`, or `failed`) for a `task_id`, including the validated `ProposalBody` when `succeeded` or a structured diagnostic string when `failed`.
6. As a **Commander**, I want `refine_solution` to accept `{ previous_task_id, human_feedback, conflict_constraints }`, load the prior round's `RequirementBrief`, `SanitizedRepoFacts`, and `McpProposal` from `job_manager`, and spawn a new asynchronous task that addresses my feedback and repository constraints without requiring Stage 2.1 re-exploration.
7. As a **Commander**, I want `AntigravitySdkBackend` to instruct the reasoning model to anchor all architectural proposals strictly on `SanitizedRepoFacts` and explicitly classify every item in `assumptions` as `verified_in_repo` (directly backed by `SanitizedRepoFacts`) or `inferred` (extrapolated capability, dependency, or behavior), so that `panel-worker` can systematically verify every `inferred` assumption in Stage 2.3.
8. As a **`solution-mcp` Operator**, I want `AntigravitySdkBackend` to invoke `runners/agy_runner.py` as a stateless child process per job, passing `McpSolutionInput` JSON over `stdin` and reading `ProposalBody` JSON from `stdout`, so that Python SDK state never leaks across concurrent tasks.
9. As a **`solution-mcp` Operator**, I want the `SolutionBackend` validation wrapper to verify that the returned JSON conforms to `ProposalBody`, has `source == "solution_mcp"`, and has a non-empty `assumptions` array; if validation fails on the first attempt, I want it to automatically re-invoke the backend once with the exact schema error before marking the job `failed`.
10. As a **`solution-mcp` Operator**, I want `job_manager` to enforce a hard timeout (`job_timeout_secs`, e.g., 180s) on every running job and terminate the underlying Python child process group on timeout or cancellation, so that hung SDK calls never leak zombie processes or block worker slots forever.
11. As a **Test / CI Engineer**, I want `solution-mcp` to support a configurable `MockSolutionBackend` (including deterministic success, malformed-first-then-valid retry, and simulated slow hang modes), so that `panel-hub` and end-to-end tests can verify all Stage 2 state transitions deterministically without external network calls.

---

## Implementation Decisions

### 1. Module Structure & Separation of Concerns
* **`token_auth`**: Middleware & registry verifying `Authorization: Bearer <mcp_token>` against configured SHA-256 token hashes, tracking active concurrent jobs per token via atomic counters, and rejecting unauthorized (`401`) or over-quota (`429`) requests.
* **`job_manager`**: In-memory + optional SQLite/file-backed async task coordinator managing job lifecycle (`Queued` → `Running` → `Succeeded` / `Failed`), storing input context (`McpSolutionInput`) and output `ProposalBody` so `refine_solution` can reference `previous_task_id`.
* **`mcp_server`**: JSON-RPC 2.0 / MCP Streamable HTTP endpoint handling `tools/list` and `tools/call` for `submit_solution`, `get_solution_status`, and `refine_solution` with strict `#[serde(deny_unknown_fields)]` on input argument structs.
* **`backend`**:
  * `SolutionBackend` Trait + `ValidatingBackendWrapper` (enforces `ProposalBody` schema, `source == ProposalSource::SolutionMcp`, non-empty `assumptions`, and 1x automatic schema-repair retry).
  * `agy_sdk` (`AntigravitySdkBackend`): Spawns `python3 crates/solution-mcp/runners/agy_runner.py` inside a dedicated process group (`process_group(0)` / `kill_on_drop(true)`), pipes `McpSolutionInput` JSON to `stdin`, and awaits `stdout` under `tokio::time::timeout`.
  * `llm_api` & `mock`: Alternative direct HTTP LLM backend and deterministic test double.

### 2. Core Trait & Protocol Signatures

```rust
// Decision prototype: SolutionBackend trait & input contract
#[async_trait]
pub trait SolutionBackend: Send + Sync {
    async fn generate_proposal(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpSolutionInput {
    pub brief: RequirementBrief,
    pub repo_facts: SanitizedRepoFacts,
    pub focus_hints: Vec<String>,
    pub refinement_context: Option<RefinementContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinementContext {
    pub previous_proposal: ProposalBody,
    pub human_feedback: String,
    pub conflict_constraints: Vec<String>,
}
```

### 3. `agy_runner.py` Subprocess Protocol & Prompt Invariants
* **Stateless Execution**: Reads a single UTF-8 JSON document from `sys.stdin`, constructs the prompt for the Antigravity Python SDK (or configured model client), and writes a single JSON object matching `ProposalBody` to `sys.stdout` (all diagnostics/logs go strictly to `sys.stderr`).
* **Mandatory Prompt Rules**:
  1. Design solely against the module topology and public contract signatures provided in `SanitizedRepoFacts`.
  2. Populate `assumptions` with every architectural or library assumption; mark an assumption `verified_in_repo` ONLY if its signature is explicitly present in `SanitizedRepoFacts.public_contracts`, and mark all other assumptions `inferred`.
  3. If `schema_error_feedback` is present (retry attempt), correct the exact JSON schema violation while preserving the architectural content.

---

## Testing Decisions

### 1. Highest-Level Testing Seam
* **Primary Seam**: The **JSON-RPC HTTP Server Seam** (`POST /mcp` on `solution-mcp`'s Axum router) wired to real `token_auth`, real `job_manager`, real `ValidatingBackendWrapper`, and either a test Python runner script or configurable `MockSolutionBackend`.
* Subprocess management (`AntigravitySdkBackend`) is tested at the process boundary by invoking `agy_runner.py` (or a test fixture script) over real OS `stdin/stdout` pipes to verify timeout killing and single-retry schema repair.

### 2. What Makes a Good Test
* **Focus on auth boundaries, async job lifecycle, process cleanup, and schema self-repair**:
  * **Good test**: Send requests with missing token, revoked token, a Worker `Node Token`, and an over-quota token to `POST /mcp` (`submit_solution`) and assert `401` and `429` responses respectively.
  * **Good test**: Send a `submit_solution` request whose JSON arguments include an extra `"worker_proposal": {...}` field and assert that `#[serde(deny_unknown_fields)]` rejects it immediately with JSON-RPC `-32602 Invalid params`.
  * **Good test**: Configure a test subprocess runner that sleeps longer than `job_timeout_secs`; call `submit_solution`, verify `get_solution_status` transitions to `failed` with a timeout error, and verify via OS PID check that the child Python process was terminated with zero zombie processes left behind.
  * **Good test**: Configure the runner to emit malformed JSON (or a `ProposalBody` with `assumptions: []`) on attempt 1 and a valid `ProposalBody` (with `inferred` assumptions) on attempt 2; verify `ValidatingBackendWrapper` automatically passes `schema_error_feedback` on attempt 2 and the job finishes as `succeeded`.

### 3. Modules to Be Tested
* `token_auth`: Bearer Token verification, domain isolation, and per-token concurrency quota enforcement (`429`).
* `job_manager` & `mcp_server`: `submit_solution`, `get_solution_status`, `refine_solution` lifecycle, `deny_unknown_fields` anti-anchoring guard, and job timeout state transitions.
* `backend` (`ValidatingBackendWrapper` & `AntigravitySdkBackend`): Subprocess `stdin/stdout` JSON pipe, process group termination on timeout, `assumptions` non-empty invariant, and 1x schema-error retry loop.

---

## Out of Scope

* Persisting project workflow state or managing Stage 3 tickets (belongs to M2 `panel-hub`).
* Accessing the user's git repository or executing any code against the target project (belongs to M4 `panel-worker`).

---

## Further Notes

* **Zero Zombie Guarantee**: On Linux, `AntigravitySdkBackend` sets `kill_on_drop(true)` on `tokio::process::Command` and places the Python runner in its own process group so that if `agy_runner.py` spawns any sub-threads or helper processes, timing out the future kills the entire process group cleanly.

---

## Tracer-Bullet Tickets (`/to-tickets`)

### Ticket `M3-T1` (Global `#08`): MCP Bearer Authentication, Quota Limiter, Async `JobManager` & JSON-RPC Tool Endpoints

**What to build:**  
Deliver the `solution-mcp` HTTP/JSON-RPC server with Domain C Bearer Token authentication, per-token concurrency quota limiting, asynchronous `JobManager` (`Queued → Running → Succeeded / Failed` with timeout supervision), and the `submit_solution`, `get_solution_status`, and `refine_solution` MCP tool endpoints with `#[serde(deny_unknown_fields)]` anti-anchoring validation.

**Blocked by:** `M1-T1`, `M1-T3`  
**Blocks:** `M3-T2`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/solution-mcp/Cargo.toml", "crates/solution-mcp/src/lib.rs", "crates/solution-mcp/src/main.rs", "crates/solution-mcp/src/token_auth.rs", "crates/solution-mcp/src/job_manager.rs", "crates/solution-mcp/src/mcp_server.rs"]`
* `verify_cmds`:
  * `cargo test -p solution-mcp mcp_server::`
  * `cargo test -p solution-mcp job_manager::`
  * `cargo clippy -p solution-mcp -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `POST /mcp` rejects requests without a valid `Authorization: Bearer <mcp_token>`, with a revoked token, or with a `panel-hub` Worker `Node Token` with `401 Unauthorized`.
- [ ] When a token exceeds its configured `max_concurrent_jobs` quota, `submit_solution` and `refine_solution` return HTTP `429 Too Many Requests` until an active job for that token completes.
- [ ] `submit_solution` enforces `#[serde(deny_unknown_fields)]` on `SubmitSolutionArgs`, immediately rejecting any payload that attempts to smuggle a `worker_proposal` field with JSON-RPC error `-32602`.
- [ ] `submit_solution` enqueues a background job in `JobManager` and returns `{ task_id, status: "queued" }` immediately without waiting for backend inference to finish.
- [ ] `get_solution_status` returns accurate live job state (`queued`, `running`, `succeeded` with `ProposalBody`, or `failed` with error message).
- [ ] `refine_solution` looks up `previous_task_id`, combines its original `RequirementBrief`, `SanitizedRepoFacts`, and output `ProposalBody` with `human_feedback` and `conflict_constraints`, and enqueues a new refinement job.

---

### Ticket `M3-T2` (Global `#09`): `SolutionBackend` Trait, Single-Retry Schema Self-Repair Wrapper & `AntigravitySdkBackend` Python Runner

**What to build:**  
Deliver the `SolutionBackend` abstraction, `ValidatingBackendWrapper` (enforcing `ProposalBody` schema, `source == SolutionMcp`, non-empty `assumptions` with `verified_in_repo | inferred` tags, and 1x automatic schema-error retry), `AntigravitySdkBackend` subprocess supervisor with process-group timeout termination, the `runners/agy_runner.py` script, and `MockSolutionBackend`.

**Blocked by:** `M3-T1`  
**Blocks:** `INT-T1`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/solution-mcp/src/backend/**", "crates/solution-mcp/runners/**"]`
* `verify_cmds`:
  * `cargo test -p solution-mcp backend::`
  * `cargo clippy -p solution-mcp -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `AntigravitySdkBackend` spawns `runners/agy_runner.py` (or a configured runner binary), writes `McpSolutionInput` JSON to `stdin`, closes `stdin`, and reads `stdout` under `tokio::time::timeout(job_timeout)`.
- [ ] When a runner subprocess exceeds `job_timeout`, `AntigravitySdkBackend` aborts the child process group (`kill_on_drop` / SIGKILL), transitions the job in `JobManager` to `Failed`, and leaves zero zombie processes.
- [ ] `ValidatingBackendWrapper` validates the raw stdout JSON against `ProposalBody` and verifies `proposal.source == ProposalSource::SolutionMcp` and `!proposal.assumptions.is_empty()`.
- [ ] When the first backend response is malformed JSON or has empty `assumptions`, `ValidatingBackendWrapper` automatically retries once, passing the exact validation error in `schema_error_feedback`; if the second response is valid, the job succeeds; if the second response also fails, the job transitions to `Failed` with the recorded validation diagnostic.
- [ ] `runners/agy_runner.py` embeds the anti-anchoring system prompt requiring every assumption to be classified as `verified_in_repo` or `inferred`, and supports a deterministic local test/dry-run mode when `AGY_RUNNER_MODE=mock` is set.
