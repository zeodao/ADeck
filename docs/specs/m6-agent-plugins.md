# M6 `agent-plugins`（L2 `PiDriver` + L1 `pi-panel-bridge`）模块实施 Spec、工票拆解与验收标准

> **模块定位**：编码 Agent（首发支持 `pi`）的双层标准化接入与控制层，由内嵌于 `panel-worker` 的 **L2 托管进程驱动层（`AgentDriver` / `PiDriver` via `pi --mode rpc`）** 与加载于 `pi` 内部的 **L1 原生扩展插件（`pi-panel-bridge` TypeScript Extension）** 组成。  
> **依赖边界**：L2（`crates/panel-worker/src/drivers/`）与 L1（`packages/pi-panel-bridge/`）均消费 `panel-protocol`（M1）导出的契约；L1 通过 `127.0.0.1` HTTP + `X-Panel-Ipc-Token` 与 `panel-worker::local_ipc`（M4）同步交互。  
> **关联文档**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [m4-panel-worker.md](file:///home/zd/panel/docs/specs/m4-panel-worker.md) · [ADR-0020](file:///home/zd/panel/docs/adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md) · [ADR-0021](file:///home/zd/panel/docs/adr/0021-host-session-lifetime-and-active-subagent-liveness.md)
>
> > **ADR-0020 状态说明**：新增 `AgentSessionProfile::Stage2Grill`（`PANEL_PROFILE=stage2_grill`），保留完整原生工具并在 `pi-panel-bridge` 挂载 `tool_call` 白名单写保护（仅放行 `GLOSSARY.md`、`docs/adr/**`、`.scratch/<brief_id>/**`），L2 `telemetry.rs` 直接从 `agent_end`/`turn_end` 提取 `last_assistant_message`；旧版 `stage2_explore` / `stage2_compare` 与 `submit_stage2_*` 在主链路已退役（Retired）。
>
> > **ADR-0021 状态说明**：**停轮 ≠ 结束**。L2 生命周期遥测新增 `agent_settled`（`AgentTelemetryEvent::SessionSettled`，"本轮 agent 不再行动"）与驱动合成的 `ProcessExited`（仅 stdout 关闭时发出，代表进程真正退出）；`agent_end`（`SessionEnded`）语义不变，供 Stage 2 grill 等既有 runner 继续消费。非托管心跳新增可选 `agent_session_id`（`ctx.sessionManager` 的 `getSessionFile() ?? getSessionId()`），托管会话仍静默；worker 以该身份经共享 `ActiveSubagentProbe` 门控 `Idle` 心跳（活跃子代理存在时压回活跃态），详见 `docs/adr/0021-host-session-lifetime-and-active-subagent-liveness.md`。

---

## Problem Statement

将本地 CLI 编码 Agent（`pi`）接入自动化控制面时，存在四个极易踩坑的设计难点：
1. **绝对不能靠轮询 Git 猜测 Agent 状态**：如果只看文件变更或 Git 提交来猜测 `pi` 是否在工作、是否卡住、在等什么确认，不仅延迟高，而且在 Stage 2 只读探索期间（零文件修改）完全失效。
2. **L1 插件与 L2 RPC 双通道重复上报竞态**：`pi` 既支持 `--mode rpc`（通过 `stdin/stdout` 输出 JSONL 生命周期事件），又支持 TypeScript Extension Hook（`agent_start/end`、`tool_execution_start/end`）。如果让 L1 插件和 L2 驱动同时向 Worker 上报普通生命周期事件，会导致双通道乱序、事件重复计数和状态机抖动。
3. **Stage 2 只读安全与 Turn 内格式/脱敏自修**：在 Stage 2 探索与对比中，既要从进程级彻底剥夺 `pi` 修改文件或执行任意 `bash` 的能力，又要提供安全的只读 Git 查询能力（如 `git log`/`git show`/`git blame`）；同时，当 `pi` 提交的 Stage 2 报告触发 Schema、DAG 环路或 `Sanitizer` 脱敏违规时，若直接结束进程再重启新会话，会丢失全部探索上下文并浪费大量 Token。
4. **Stage 3 越界写操作拦截与非托管手动会话盲区**：在 Stage 3 并发工票执行中，需要阻止 `pi` 在运行期触碰 `owned_paths` 之外的文件或执行危险命令（如 `git push`、`rm -rf`）；此外，当开发者在普通终端手动打开 `pi` 写代码时，控制面也应无感感知其运行状态并在 `FleetMonitor` 中统一展示。

---

## Solution

采用**职责正交切分的 L2 + L1 双层插件架构**：
1. **L1 / L2 职责正交不变量（消除双通道竞态）**：
   * **L2 `PiDriver`（`pi --mode rpc` over `stdin/stdout`）**：作为 `panel-worker` 拉起的**托管会话（携带 `PANEL_SESSION_ID`）唯一权威的生命周期与遥测通道**，负责进程级 `--tools` 物理卸载、Prompt 注入、自检错误回灌、`stdout` JSONL 事件流解析及超时进程组强杀；
   * **L1 `pi-panel-bridge`（TypeScript Extension）**：当检测到环境变量 `PANEL_SESSION_ID`（托管模式）时，**静默所有普通生命周期事件上报**，仅专注于：**① 按 `PANEL_PROFILE` 注入控制面结构化工具**（`git_ro_query`、`submit_stage2_explore`、`submit_stage2_compare`、`ask_human_decision`）并在 `execute()` 内部完成 Turn 内 `422` 校验打回自修；**② 子进程隔离（`ADR-0014`）**：在 `PANEL_PROFILE=implement_flow_orchestrator` 下，通过 `PI_SUBAGENT_CHILD=1` 与 `process.pid !== PANEL_ORCHESTRATOR_PID` 识别 `pi-subagents` 子进程（`coder`、`reviewer`、`final-reviewer`），禁止子进程注册 `ask_human_decision` 或劫持编排器生命周期。当检测不到 `PANEL_SESSION_ID`（开发者手动终端运行 `pi`）时，自动激活非托管心跳探针，向 `/ipc/v1/unmanaged/heartbeat` 上报会话状态。
2. **角色级工具白名单与只读 Git 沙箱**：
   * 在 `Stage2ReadOnly` Profile 下，L2 启动命令固定传入 `--mode rpc --tools read,grep,find,ls`（从 `pi` 进程级卸载 `bash`、`edit`、`write`）；L1 注册 `git_ro_query`，内部仅使用 `child_process.execFile("git", ...)` 执行白名单只读子命令（`status`、`log`、`show`、`diff`、`ls-files`、`blame`），拒绝一切写参数与 Shell 元字符。
3. **Turn 内零重启自修闭环**：
   * `submit_stage2_explore` 与 `submit_stage2_compare` 在 `execute()` 中同步 `POST` 到 Worker `local_ipc`。若返回 `422 Unprocessable Entity`，工具直接返回 `{ isError: true, content: [...] }` 包含精确的违规字段路径与修复提示，驱动 `pi` 在同一个 Turn 内立即修正并重调工具。

---

## User Stories

1. As a **`panel-worker` Scheduler**, I want a generic `AgentDriver` Rust Trait with a `PiDriver` implementation that spawns `pi --mode rpc` with role-specific CLI flags and `PANEL_*` environment variables, so that the control plane can manage `pi` deterministically today and plug in additional agent drivers (such as Claude Code or Codex) in the future.
2. As a **Security-Conscious Developer**, I want `PiDriver` in `Stage2ReadOnly` profile to spawn `pi` with `--mode rpc --tools read,grep,find,ls` (physically unloading `bash`, `edit`, and `write`), so that a Stage 2 exploration agent cannot execute arbitrary shell scripts or mutate files even if prompt-injected.
3. As a **Stage 2 Exploration Agent (`pi`)**, I want `pi-panel-bridge` to provide a `git_ro_query` tool when `PANEL_PROFILE` is `stage2_explore` or `stage2_compare`, allowing me to run read-only Git queries (`status`, `log`, `show`, `diff`, `ls-files`, `blame`) via `execFile("git", ...)` without shell interpolation, so that I can inspect commit history and symbol evolution safely without `bash`.
4. As a **Stage 2 Exploration Agent (`pi`)**, I want `submit_stage2_explore` and `submit_stage2_compare` to synchronously validate my submission against `panel-worker`'s `local_ipc` (`/ipc/v1/stage2/submit-explore` and `/ipc/v1/stage2/submit-compare`) and return `isError: true` with structured violation details if HTTP `422` is returned, so that I can fix any schema error, DAG cycle, missing `<REPO_ROOT>/...` code reference, or sanitizer leak within the same turn without losing my conversation context.
5. As a **`panel-worker` Telemetry Collector**, I want `PiDriver` to parse `pi --mode rpc`'s `stdout` JSONL event stream (`agent_start`, `agent_end`, `agent_settled`, `tool_execution_start`, `tool_execution_end`, `turn_end`) as the single authoritative lifecycle source for managed sessions — where `agent_settled` ("the agent will not act again this turn") decides keep-alive/pause/completion in Stage 3 (`ADR-0021`) and a closed stdout is surfaced as the driver-synthesised `ProcessExited` — and I want `pi-panel-bridge` to suppress duplicate lifecycle HTTP posts whenever `PANEL_SESSION_ID` is present, so that dual-channel race conditions are impossible.
6. As a **Commander**, I want `pi-panel-bridge` to automatically enable lifecycle and heartbeat reporting to `POST /ipc/v1/unmanaged/heartbeat` whenever `PANEL_SESSION_ID` is absent (i.e., when I manually run `pi` in my own terminal) — capturing pi's session identity (`sessionManager.getSessionFile() ?? getSessionId()`) from lifecycle events as the optional `agent_session_id` so the worker can gate `Idle` reports while detached subagents still run (`ADR-0021`) — so that `FleetMonitor` in `panel-web` shows both managed worktree agents and my manual terminal sessions in one unified dashboard.
7. As a **Commander**, I want `pi-panel-bridge`'s `tool_call` hook in Stage 3 (`PANEL_PROFILE=stage3_ticket`) to intercept every `write` and `edit` tool invocation and synchronously block it (`{ block: true, reason: ... }`) if the target file path falls outside `PANEL_OWNED_PATHS`, so that an agent is stopped before it even touches a file owned by another concurrent ticket.
8. As a **Commander**, I want `pi-panel-bridge`'s `tool_call` hook to intercept high-risk `bash` commands (such as `git push`, `git reset --hard`, `rm -rf /`, modifying `.git/config`, or outbound network curl/ssh commands) and call `POST /ipc/v1/tier2/gate-check` to either block immediately or pause for my explicit Tier 2 approval in `panel-web`.
9. As a **Stage 3 Coding Agent (`pi`)**, I want an `ask_human_decision` tool that posts structured questions (`question`, `options`, `recommended_option`, `context`) to `POST /ipc/v1/human/ask` and awaits the human Commander's `AttentionResolution` from `panel-web`, so that genuine ambiguity during implementation can be escalated cleanly through the prioritized Attention Inbox.
10. As a **`panel-worker` Verify Loop**, I want `ManagedAgentSession::send_prompt` and `inject_feedback` to send structured JSONL commands over `stdin` to the running `pi --mode rpc` process, so that Phase A verification failures and Phase B merge conflicts can be fed back into the warm agent session for immediate self-repair.
11. As a **`panel-worker` Supervisor**, I want `ManagedAgentSession::abort` to send an RPC abort command and, if the process does not exit within the grace period, forcibly terminate the entire OS process group (`SIGKILL`), so that aborted or timed-out sessions never leave stray child processes running.

---

## Implementation Decisions

### 1. L1 & L2 Responsibility Matrix

| Responsibility | L2 `PiDriver` (Rust, `stdin/stdout` JSONL) | L1 `pi-panel-bridge` (TypeScript Extension, `127.0.0.1` IPC) |
| :--- | :--- | :--- |
| **Session Scope** | Managed sessions spawned by `panel-worker` (`PANEL_SESSION_ID` set) | Managed `pi` sessions and Unmanaged `pi` / OpenCode / Antigravity sessions (`panel-unmanaged-bridge`, `ADR-0018`) |
| **Lifecycle Telemetry** | **Sole authoritative source** for managed sessions | **Silent in managed sessions** (`PANEL_SESSION_ID != null`); **Active in unmanaged sessions** (dynamic `~/.panel/ipc.addr` discovery, `/ipc/v1/unmanaged/heartbeat` with `agent_end` `Last Assistant Message` and the optional `agent_session_id` identity (`getSessionFile() ?? getSessionId()`, `ADR-0021`), `/ipc/v1/unmanaged/poll-input` → `sendUserMessage(..., { deliverAs: "followUp" })`, `/ipc/v1/unmanaged/notify`, and `ask_human_decision`) |
| **Built-in Tool Restriction** | Passes `--tools read,grep,find,ls` in `Stage2ReadOnly` profile | Registers role-specific extension tools based on `PANEL_PROFILE` |
| **Stage 2 Artifact Submission** | Awaits IPC completion signal from `local_ipc` | Registers `submit_stage2_explore` / `submit_stage2_compare`; returns `isError: true` on IPC `422` for in-turn self-repair |
| **Stage 3 编排与子进程隔离** | `ImplementFlowOrchestrator` 注入 `PANEL_PROFILE=implement_flow_orchestrator` 与 `PANEL_ORCHESTRATOR_PID` | `pi-subagents` 子进程（`PI_SUBAGENT_CHILD=1` 或 PID 不匹配）跳过 `ask_human_decision` 注册与编排器 Hook |

### 2. L2 `AgentDriver` & `PiDriver` Interface Decisions

```rust
// Decision prototype: L2 AgentDriver trait & session profile
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSessionProfile {
    Stage2ReadOnly { round: u32, is_compare: bool },
    ImplementFlowOrchestrator,
}

pub struct SpawnConfig {
    pub session_id: String,
    pub cwd: PathBuf,
    pub profile: AgentSessionProfile,
    pub ipc_url: String,
    pub ipc_token: String,
    pub pi_binary_path: PathBuf,
}

#[async_trait]
pub trait AgentDriver: Send + Sync {
    async fn spawn(&self, cfg: SpawnConfig) -> Result<Box<dyn ManagedAgentSession>, DriverError>;
}

#[async_trait]
pub trait ManagedAgentSession: Send + Sync {
    async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError>;
    async fn inject_feedback(&mut self, message: &str) -> Result<(), DriverError>;
    async fn abort(&mut self) -> Result<(), DriverError>;
    fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<AgentTelemetryEvent>;
}
```

* **Environment Variables Injected by `PiDriver`**:
  * `PANEL_SESSION_ID`: Unique UUID for the managed session.
  * `PANEL_PROFILE`: `"stage2_explore"`, `"stage2_compare"`, or `"implement_flow_orchestrator"`.
  * `PANEL_IPC_URL`: `"http://127.0.0.1:<port>"`.
  * `PANEL_IPC_TOKEN`: The `0600` token from `~/.panel/ipc.token`.
  * `PANEL_ORCHESTRATOR_PID`: Child orchestrator PID injected at `exec` time when `profile == ImplementFlowOrchestrator` (used alongside `PI_SUBAGENT_CHILD=1` by `pi-panel-bridge` to isolate `pi-subagents` child processes).
* **Session identity & settle/exit telemetry (`ADR-0021`)**:
  * `PiDriver` parses `get_state` responses into `PiSessionIdentity { session_file, session_id }` and exposes `candidates()` — both the `sessionFile` path and the bare `sessionId` UUID — because pi-subagents lifecycle artifacts (`<runId>/status.json`) may name the owning session in either form; the managed Stage 3 runner matches the `ActiveSubagentProbe` against both.
  * `AgentTelemetryEvent::SessionSettled` maps from pi's `agent_settled` ("the agent will not act again this turn") and drives the Stage 3 keep-alive/pause/completion decisions; `AgentTelemetryEvent::ProcessExited` is driver-synthesised when the child's stdout closes (the only "process is gone" signal). `SessionEnded` (`agent_end`) keeps its existing semantics for Stage 2 grill and other runners.

### 3. L1 `pi-panel-bridge` Extension Architecture (`packages/pi-panel-bridge`)
* **`git_ro_query` Security Guard**:
  * Accepts `{ subcommand: "status" | "log" | "show" | "diff" | "ls-files" | "blame", args: string[] }`.
  * Rejects any `args` entry starting with `--output`, `--exec`, `--upload-pack`, `-c`, or containing path traversal outside repository root; executes `execFile("git", ["--no-pager", subcommand, ...args], { cwd, timeout: 10_000 })`.
* **In-Turn Self-Repair Tool Execution & `pi-subagents` Isolation**:
  * `submit_stage2_explore` (registered when `PANEL_PROFILE === "stage2_explore"`) and `submit_stage2_compare` (registered when `PANEL_PROFILE === "stage2_compare"`), supporting `OpenQuestion.recommended`, `allow_custom_answer`, and `DomainDocDraft` (`glossary_updates`, `adr_drafts`).
  * When `local_ipc` returns HTTP `422`, formats each `ViolationEntry` (`[source] field_path: message (Hint: remediation_hint)`) into a tool error response (`isError: true`) so `pi` immediately corrects the JSON and re-calls the tool in the same turn.
  * When `PANEL_PROFILE === "implement_flow_orchestrator"`, `ask_human_decision` is registered only in the parent orchestrator (`PI_SUBAGENT_CHILD !== "1"` and `process.pid === PANEL_ORCHESTRATOR_PID`); spawned `pi-subagents` child processes (`coder`, `reviewer`, `final-reviewer`) are isolated via `isSubagentChild` so they neither register `ask_human_decision` nor hijack orchestrator lifecycle state.
* **`tool_call` Boundary & Tier 2 Interceptor**:
  * For `write` / `edit`: resolves target path relative to worktree root (`cwd`), matches against `PANEL_OWNED_PATHS` globs (and rejects any `..` traversal escaping `cwd`). If unmatched, returns `{ block: true, reason: "File path '<path>' is outside ticket owned_paths boundary: [...]" }`.
  * For `bash`: checks command against deterministic local high-risk patterns (`git push`, `git checkout`, `git worktree`, `rm -rf`, network exfiltration tools) and calls `POST /ipc/v1/tier2/gate-check`.

---

## Testing Decisions

### 1. Highest-Level Testing Seams
* **L2 `PiDriver` Seam**: Spawns a real child process running a deterministic mock `pi` executable script over real OS `stdin/stdout` pipes, asserting exact CLI flags (`--mode rpc --tools read,grep,find,ls`), environment variables (`PANEL_*`), JSONL command/event streaming, and process-group termination on `abort()`.
* **L1 `pi-panel-bridge` Seam**: Runs the TypeScript extension registration against a realistic `pi` Extension host harness connected to a real local HTTP IPC test server on `127.0.0.1`, invoking tool `execute()` methods and `tool_call` hooks end-to-end over HTTP.

### 2. What Makes a Good Test
* **Test physical tool restrictions, in-turn 422 self-repair, synchronous path blocking, and dual-channel silence**:
  * **Good test (L2 CLI & RPC)**: Spawn `PiDriver` with `Stage2ReadOnly` and verify the child process receives `--mode rpc --tools read,grep,find,ls` and `PANEL_PROFILE=stage2_explore`; send a prompt over `stdin`, verify `AgentTelemetryEvent` emission from `stdout` JSONL, and verify `abort()` kills the process group cleanly.
  * **Good test (L1 422 Self-Repair)**: Invoke `submit_stage2_explore.execute()` against a test IPC server that returns `422` with a `SecretDetected` violation on call 1 and `200 OK` on call 2; verify call 1 returns `{ isError: true }` with the exact field path and remediation hint, and call 2 returns `{ isError: false }`.
  * **Good test (L1 `owned_paths` Pre-Execution Block)**: Configure `PANEL_OWNED_PATHS='["crates/panel-protocol/**"]'` and trigger the `tool_call` hook for `edit` targeting `crates/panel-hub/src/lib.rs` (and `../outside.txt`); verify the hook returns `{ block: true }` synchronously before any file I/O occurs.
  * **Good test (Managed vs Unmanaged Telemetry Isolation)**: Run the L1 lifecycle hooks once with `PANEL_SESSION_ID="sess-1"` (assert `0` HTTP requests hit `/ipc/v1/unmanaged/heartbeat`) and once without `PANEL_SESSION_ID` (assert heartbeat requests are delivered with unmanaged session metadata).

### 3. Modules to Be Tested
* `crates/panel-worker/src/drivers/**`: `AgentDriver` trait, `PiDriver` process spawning, CLI flag generation, JSONL event stream parsing, prompt injection, and process-group abort cleanup.
* `packages/pi-panel-bridge/src/**`: `git_ro_query` whitelist & argument sanitization, `submit_stage2_explore` / `submit_stage2_compare` `422` in-turn self-repair, `ask_human_decision`, `tool_call` `owned_paths` & Tier 2 blocking, and managed vs unmanaged heartbeat gating.

---

## Out of Scope

* Implementing LLM token streaming UI directly inside `pi-panel-bridge` (telemetry is consumed by `panel-worker` and summarized for `panel-web`).
* Supporting non-`pi` proprietary IDE plugins in V1 (V1 implements the generic `AgentDriver` Trait in Rust and delivers `PiDriver` + `pi-panel-bridge` as the complete first agent implementation).

---

## Further Notes

* **Path Traversal Hardening in `tool_call` and `git_ro_query`**: Before matching `owned_paths` globs, `pi-panel-bridge` resolves the target path via `path.resolve(cwd, targetPath)` and verifies that `path.relative(cwd, resolved)` does not start with `..` or `/`, preventing `crates/panel-protocol/../../crates/panel-hub/src/lib.rs` bypasses.

---

## Tracer-Bullet Tickets (`/to-tickets`)

> **ADR-0014 更新说明**：Stage 3 已由逐票 `Stage3Ticket` 切换为会话级 `ImplementFlowOrchestrator`（`PANEL_PROFILE=implement_flow_orchestrator` + `PANEL_ORCHESTRATOR_PID` / `PI_SUBAGENT_CHILD` 子进程隔离），且 Stage 2 Schema 已扩展 `OpenQuestion.recommended`、`allow_custom_answer` 与 `DomainDocDraft`，详见 `docs/adr/0014-stage3-delegates-to-implement-flow-session.md`。

### Ticket `M6-T1` (Global `#14`): L2 `AgentDriver` Trait & `PiDriver` (`pi --mode rpc` Subprocess Supervisor)

**What to build:**  
Deliver the L2 `AgentDriver` Trait and `PiDriver` implementation inside `crates/panel-worker/src/drivers/`, supporting role-profile CLI flag generation (`Stage2ReadOnly` unloading write/bash tools vs `Stage3Ticket`), `PANEL_*` environment injection, `stdin/stdout` JSONL command/telemetry streaming, feedback prompt injection for verification retries, and clean process-group termination on abort/drop.

**Blocked by:** `M1-T1`, `M1-T3`  
**Blocks:** `M4-T3`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-worker/src/drivers/**"]`
* `verify_cmds`:
  * `cargo test -p panel-worker drivers::`
  * `cargo clippy -p panel-worker -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `PiDriver::spawn` constructs the exact command line for `AgentSessionProfile::Stage2ReadOnly` including `--mode rpc --tools read,grep,find,ls` (physically excluding `bash`, `edit`, and `write`), and injects `PANEL_SESSION_ID`, `PANEL_PROFILE`, `PANEL_IPC_URL`, and `PANEL_IPC_TOKEN`.
- [ ] For `AgentSessionProfile::Stage3Ticket`, `PiDriver::spawn` injects `PANEL_PROFILE="stage3_ticket"` and `PANEL_OWNED_PATHS` JSON array into the child environment.
- [ ] `ManagedAgentSession::send_prompt` and `inject_feedback` write valid JSONL RPC commands to the child process `stdin` and flush immediately.
- [ ] `PiDriver` parses `stdout` JSONL events from the child process and broadcasts typed `AgentTelemetryEvent` items (`SessionStarted`, `ToolExecutionStart`, `ToolExecutionEnd`, `TurnCompleted`, `SessionEnded`, `SessionSettled` from `agent_settled`, and the driver-synthesised `ProcessExited` on stdout close) to subscribers, and parses `get_state` into `PiSessionIdentity` exposing both `sessionFile` and bare `sessionId` candidate forms (`ADR-0021`).
- [ ] `ManagedAgentSession::abort` sends a graceful abort command and forcibly terminates the entire child OS process group (`kill_on_drop` / process group kill) if the process does not exit within the timeout, leaving zero orphan processes.

---

### Ticket `M6-T2` (Global `#15`): L1 `pi-panel-bridge` Extension (In-Turn Stage 2 Self-Repair Tools, `git_ro_query`, Tier 2 / `owned_paths` Blocker & Unmanaged Probe)

**What to build:**  
Deliver the `packages/pi-panel-bridge` TypeScript extension for `pi`, implementing `git_ro_query` (read-only Git whitelist via `execFile`), `submit_stage2_explore` and `submit_stage2_compare` (synchronous localhost IPC validation returning `isError: true` on `422` for in-turn self-repair), `ask_human_decision`, synchronous `tool_call` blocking for out-of-bounds `owned_paths` writes and Tier 2 high-risk bash commands, and unmanaged terminal session heartbeat reporting (strictly muted when `PANEL_SESSION_ID` is present).

**Blocked by:** `M1-T3`, `M4-T2`  
**Blocks:** `INT-T1`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["packages/pi-panel-bridge/**"]`
* `verify_cmds`:
  * `pnpm --filter pi-panel-bridge test`
  * `pnpm --filter pi-panel-bridge typecheck`

**Acceptance Criteria (验收标准):**
- [ ] `git_ro_query` is registered in `Stage2ReadOnly` profile, executes only whitelisted read-only subcommands (`status`, `log`, `show`, `diff`, `ls-files`, `blame`) via `execFile("git", ["--no-pager", ...])`, and rejects forbidden flags (`--exec`, `--output`, `-c`) or path traversal outside the worktree.
- [ ] `submit_stage2_explore` and `submit_stage2_compare` send payloads to `PANEL_IPC_URL` with `X-Panel-Ipc-Token`; when the server responds with `422 Unprocessable Entity`, `execute()` returns `{ isError: true, content: [...] }` containing every violation's `field_path`, `message`, and `remediation_hint` so `pi` can self-repair in the same turn; when the server responds `200 OK`, `execute()` returns success.
- [ ] `ask_human_decision` posts structured decision requests to `/ipc/v1/human/ask` and returns the resolved human choice to `pi`.
- [ ] The `tool_call` hook resolves target file paths with `path.resolve(cwd, target)` (blocking `..` traversal) and synchronously returns `{ block: true, reason: ... }` whenever a `write` or `edit` call in a `stage3_ticket` session targets a file outside `PANEL_OWNED_PATHS`.
- [ ] The `tool_call` hook intercepts high-risk `bash` commands (e.g., `git push`, `rm -rf /`, `.git/config` mutation) and consults `/ipc/v1/tier2/gate-check` before allowing execution.
- [ ] Dual-channel anti-race check passes: when `PANEL_SESSION_ID` is set in `process.env`, L1 lifecycle hooks emit `0` calls to `/ipc/v1/unmanaged/heartbeat`; when `PANEL_SESSION_ID` is unset, L1 reports session start, active tool status, and periodic heartbeats to `/ipc/v1/unmanaged/heartbeat`, each carrying the captured `agent_session_id` (`sessionManager.getSessionFile() ?? getSessionId()`, omitted while unknown) (`ADR-0021`).
