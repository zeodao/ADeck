# M4 `panel-worker` 模块实施 Spec、工票拆解与验收标准

> **模块定位**：工作电脑（Linux / WSL）上的单二进制本地执行守护进程，负责企业代理友好的出站通信、三层确定性脱敏网关（`Sanitizer`）、项目基线扫描、Stage 2 只读快照探索与对比融合调度及本地文档物化（`spec_materializer`）、无状态只读 `SpecQuery`、Stage 3 分支预检与会话级 `/pi-matt-implement-flow` 编排（`implement_flow_runner`）、Stage 4 脱敏验收包生成与 `ReworkStage4` 返工以及本地 Loopback IPC 宿主服务。  
> **依赖边界**：依赖 `panel-protocol`（M1）；内嵌 L2 `PiDriver`（M6-L2）；通过 `127.0.0.1` IPC 对接 L1 `pi-panel-bridge`（M6-L1）；**仅主动出站连接外网 `panel-hub`（M2），绝不向公网或局域网开放入站端口**。  
> **关联文档**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [m6-agent-plugins.md](file:///home/zd/panel/docs/specs/m6-agent-plugins.md)

---

## Problem Statement

在开发者的工作电脑（尤其是受企业网络策略管控的 Linux 或 Windows WSL 环境）上自动化调度多个编码 Agent，面临五大工程挑战：
1. **代码与商业机密外泄风险**：如果依赖大模型 Prompt 自觉“不要输出源码和密钥”，一旦模型幻觉或粘贴了大段业务函数实现体、API Key、内网 IP/域名或本地用户绝对路径，就会造成不可逆的安全违规。
2. **多 Agent 并发写同一工作区的踩踏与合流破损**：多个工票若在主工作目录直接改代码，会互相覆盖且干扰开发者日常编辑；即便每个工票用独立 Git Worktree，若只测各自 Worktree（Phase A）而不测合并进集成分支后的整体语义（Phase B），合流时仍会频繁引发冲突或破坏主线编译。
3. **常规编译/单测/冲突报错频繁打扰人类**：在实现阶段，80% 的首次报错（如漏引包、单测边界失败、非语义合并冲突、误触 `owned_paths` 之外的文件）完全可以通过将错误日志回灌给本地 `pi` 自动修复，若每次都弹窗让人处理，会彻底背离“低人为介入”的初衷。
4. **企业 TLS 解密网关与断网丢包**：企业网络普遍部署自定义 CA 根证书、强制 `HTTPS_PROXY` 及 30~60 秒空闲连接掐断；若出站客户端不支持原生/自定义 CA 或缺乏本地离线 WAL 事件缓冲队列，短暂闪断就会导致 Stage 2/3 执行结果丢失。
5. **WSL `/mnt/c` 跨文件系统性能与文件锁陷阱**：在 WSL 中若将多 Worktree 建在 `/mnt/[a-z]/...`（9P 协议挂载的 Windows NTFS 分区）上，`git worktree` 和 `cargo`/`pnpm` 并发构建会出现严重的性能退化与文件锁死锁。

---

## Solution

构建运行于工作电脑的单二进制守护进程 `panel-worker`：
1. **三层确定性脱敏网关（`sanitizer`）**：对一切出站载荷与 L1 IPC 提交产物强制执行确定性扫描与原地路径擦除：
   * **L1 密钥凭证层**：拦截 AWS/OpenAI/Anthropic/GitHub Token、PEM 私钥块、URL 内嵌账密、`.env` 敏感赋值与高香农熵字符串；
   * **L2 路径重写与内网指纹层**：自动将 `repo_root` 绝对路径原地重写为 `<REPO_ROOT>/...`，将 `home_dir` 重写为 `<HOME>/...`；拦截 RFC1918 私有 IP（`10.x`/`172.16-31.x`/`192.168.x`，排除 `127.0.0.1`）与内网域名后缀（`*.internal`、`*.corp`、`*.local`）；
   * **L3 业务实现代码块拦截层**：精准区分**公共契约签名**（放行任意长度的纯 `struct`/`enum`/`trait`/`interface`/`type` 声明与无实现体的函数签名）与**业务实现源码**（拦截任意连续 `> 15 行` 含有 `if`/`for`/`while`/`match`/`switch`/`return`/`.await` 控制流且位于 `{ ... }` 函数实现体内的代码块）。
2. **企业代理友好的 `hub_link` 与 `local_ipc`**：
   * `hub_link` 加载系统根证书（`rustls-native-certs`）、可选 `custom_ca_cert_path` 及 `HTTPS_PROXY`，维持 `25s` Long-Polling 循环，内置本地 SQLite WAL 离线事件发送队列（分配单调递增 `seq_id`），并在启动/重连时首先执行 `ReconcileSnapshot` 状态对齐；
   * `local_ipc` 仅绑定 `127.0.0.1:<port>`，启动时生成 `0600` 权限的 `~/.panel/ipc.token`，为 L1 `pi-panel-bridge` 提供毫秒级 Turn 内 Schema + `Sanitizer` 同步校验（违规返回 `422` 供 `pi` 当场自修）、Tier 2 越界门控、人工求助转发与非托管会话心跳采集。
3. **只读快照 Worktree、Stage 2 物化与只读 `SpecQuery`（`worktree_mgr`、`explore_compare_runner` & `spec_materializer`）**：
   * 启动时检测 WSL `/mnt/[a-z]/...` 路径并上报性能风险告警；
   * 为 Stage 2.1 和 Stage 2.3 创建独立脱离的只读快照 Worktree（`chmod -R a-w`），通过 L2 `PiDriver` 以 `Stage2ReadOnly` Profile（`--tools read,grep,find,ls`）驱动 `pi` 完成探索或证据化对比拆票，任务结束后自动强制销毁快照 Worktree；
   * 进入 `WaitDecision` 时由 `spec_materializer` 将 `DomainDocDraft`（`GLOSSARY.md`、`docs/adr/NNNN-*.md`）与 `.scratch/<brief_id>/{spec.md,issues/*.md}` 写入 `repo_root`（`.scratch/` 已 gitignore），并响应 `HubCommand::RunSpecQuery` 启动一次性只读 `pi` 会话回传 `SpecQueryAnswered`。
4. **分支预检与会话级 Stage 3 `ImplementFlowRunner`（`implement_flow_runner`，取代原 Phase A+B `verify_loop`）**：
   * **Pre-Flight 干净检查与领域文档先提交（`ADR-0015`）**：收到 `PrepareImplementFlowBranch` 时同步 `TicketDAGDraft` 至 `.scratch/<brief_id>/issues/` 并检查 `git status --porcelain`；若存在无关脏文件则上报 `WorkerEvent::PreFlightDirtyTree` 暂停（支持 `commit_all`、`stash_unrelated_and_commit_docs`、`retry_after_manual_cleanup`），否则检出/创建 `panel/<brief_id>/integration` 并提交 `GLOSSARY.md` 与 `docs/adr/`，确保后续所有 Worktree 均能继承最新领域文档；
   * **会话级 `/pi-matt-implement-flow` 执行（`ADR-0014`）**：收到 `DispatchImplementFlow` 时以 `AgentSessionProfile::ImplementFlowOrchestrator`（注入 `PANEL_PROFILE=implement_flow_orchestrator` 与 `PANEL_ORCHESTRATOR_PID=<child pid>`）启动托管 `pi` 运行 `/pi-matt-implement-flow`；
   * **双通道人工卡点捕获与台账投影**：同时支持 L1 `ask_human_decision` 显式提问与 Turn 结束/进程退出时检查 `.pi/matt-implement/<brief_id>/ledger.md` + `notes.md`（若 `state != complete` 则自动上报 `HumanDecisionRequested` 并在收到答复后 Cold Resume 续跑）；增量 tail `events.jsonl` 与 `ledger.md` 上报 `ImplementFlowLedgerUpdated`；
   * **Stage 4 验收包与 `ReworkStage4`**：当 `ledger.md` 达到 `state: complete` 时在 `panel/<brief_id>/integration` 运行 `global_acceptance_cmds` 上报脱敏 `AcceptanceBundle`（通过 `stage4-offered` 持久标记防重复上报）；支持 `FinalizeAcceptance`（`LocalMerge` / `TagArchive`）与 `HubCommand::ReworkStage4`（清除 `stage4-offered` 并携带审阅反馈恢复 `/pi-matt-implement-flow`）。

---

## User Stories

1. As a **Security-Conscious Developer**, I want every payload leaving `panel-worker` (or submitted via local IPC) to pass through `Sanitizer::scrub_and_validate`, which automatically rewrites my local repo path (`/home/alice/work/repo/...`) to `<REPO_ROOT>/...` and my home path to `<HOME>/...`, so that local filesystem layout and usernames never leak to the external Hub.
2. As a **Security-Conscious Developer**, I want `Sanitizer` L1 to detect and block AWS keys (`AKIA...`), OpenAI/Anthropic keys (`sk-...`), GitHub tokens (`ghp_...`, `github_pat_...`), PEM private keys, basic-auth URLs (`https://user:pass@host`), `.env` secret assignments, and high-entropy token strings, returning the exact JSON `field_path` and rule name.
3. As a **Security-Conscious Developer**, I want `Sanitizer` L2 to detect and block RFC1918 private IPs (`10.x.x.x`, `172.16-31.x.x`, `192.168.x.x`, while allowing `127.0.0.1`) and corporate internal domains (`*.internal`, `*.corp`, `*.local`), returning `SanitizerViolation::PrivateNetworkLeak`.
4. As a **Security-Conscious Developer**, I want `Sanitizer` L3 to allow 40+ line Rust/TypeScript public contract definitions (`trait`, `struct`, `enum`, `interface`, `type`, and bodiless function signatures) while blocking any block of `> 15` contiguous lines containing control-flow keywords (`if `, `for `, `while `, `match `, `switch `, `return `, `.await`) inside a `{ ... }` function implementation body, so that architectural contracts can be shared with `solution-mcp` while proprietary business logic implementation stays 100% inside my workstation.
5. As a **Developer on a Corporate Network**, I want `panel-worker`'s `hub_link` to trust system root certificates (`rustls-native-certs`), accept an optional `custom_ca_cert_path` PEM file, and route outbound requests through `HTTPS_PROXY`, so that it works reliably behind corporate TLS-inspecting firewalls.
6. As a **Developer on an Unstable Network**, I want `panel-worker` to persist every generated `WorkerEventEnvelope` with a monotonic `seq_id` into a local SQLite WAL buffer before transmission and replay unacknowledged events in order after reconnecting and running `POST /api/v1/worker/reconcile`, so that zero stage outputs or ticket results are lost during network outages.
7. As a **`pi-panel-bridge` Extension**, I want `panel-worker` to listen on `127.0.0.1` and authenticate requests via `X-Panel-Ipc-Token` (stored in `0600` `~/.panel/ipc.token`), so that local tools can submit Stage 2 artifacts or check Tier 2 boundaries safely without exposing an unauthenticated localhost port to other local users or browser CSRF requests.
8. As a **Commander**, I want `panel-worker`'s `baseline_scanner` to scan a bound project repository (and re-scan whenever `HEAD` changes) to extract sanitized `RepoBaselineFacts` (`head_commit_sha`, `tech_stack`, `<REPO_ROOT>`-normalized `module_topology`, and `build_and_test_cmds`), so that Stage 1 and Stage 2 always start from accurate repository context.
9. As a **WSL Developer**, I want `worktree_mgr` to detect if a bound repository resides under `/mnt/[a-z]/...` (WSL 9P Windows mount) and emit a structured warning event to `panel-hub`, so that I am alerted to move the repository to native Linux ext4 before suffering 10x slower builds and Git lock contention.
10. As a **Commander**, I want `explore_compare_runner` to execute Stage 2.1 (`DispatchExplore`) and Stage 2.3 (`DispatchCompare`) inside a detached, read-only Git worktree (`chmod -R a-w`) using `Stage2ReadOnly` `PiDriver` profile, wait for `/ipc/v1/stage2/submit-explore` or `/ipc/v1/stage2/submit-compare` to pass validation, and then force-remove the temporary worktree, so that Stage 2 never leaves stale worktrees or touches my active working directory.
11. As a **Commander**, I want `spec_materializer` to write `DomainDocDraft` (`GLOSSARY.md`, `docs/adr/NNNN-*.md`) and `.scratch/<brief_id>/{spec.md,issues/*.md}` into `repo_root` upon `WaitDecision`, and `RunSpecQuery` to spawn a stateless read-only `pi` session over those local files and emit `SpecQueryAnswered`.
12. As a **Commander**, I want `PrepareImplementFlowBranch` to check `git status --porcelain` before opening Stage 3 worktrees: pausing with `WorkerEvent::PreFlightDirtyTree` if unrelated dirty files exist (supporting `commit_all`, `stash_unrelated_and_commit_docs`, `retry_after_manual_cleanup`), and otherwise committing `GLOSSARY.md` and `docs/adr/` onto `panel/<brief_id>/integration`.
13. As a **Commander**, I want `ImplementFlowRunner` to run `/pi-matt-implement-flow` under `PANEL_PROFILE=implement_flow_orchestrator` and `PANEL_ORCHESTRATOR_PID`, catching human pauses via both `ask_human_decision` and `.pi/matt-implement/<brief_id>/ledger.md` + `notes.md` (with Cold Resume), and emitting `ImplementFlowLedgerUpdated` snapshots by tailing `events.jsonl` and `ledger.md`.
14. As a **Commander**, I want `ImplementFlowRunner` to run `global_acceptance_cmds` on `panel/<brief_id>/integration` once `ledger.md` reaches `state: complete`, emit a sanitized `AcceptanceBundle` (guarded by `stage4-offered`), execute `LocalMerge`/`TagArchive` on `FinalizeAcceptance`, and resume `/pi-matt-implement-flow` with Git-review feedback on `ReworkStage4`.

---

## Implementation Decisions

### 1. Submodule Responsibilities
* **`sanitizer`**: Pure deterministic inspection and path-rewriting engine operating on `serde_json::Value` tree walkers so every string leaf in any outbound struct is inspected with its exact JSON path (e.g., `comparison_report.rejected_from_mcp[0].evidence_summary`).
* **`baseline_scanner`**: Inspects workspace manifests (`Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`, `Makefile`, `.github/workflows`), directory tree (respecting `.gitignore`), and current `HEAD` SHA to build `RepoBaselineFacts`, passing the result through `Sanitizer::scrub_and_validate`.
* **`hub_link`**:
  * Configures `reqwest::Client` with `rustls-native-certs`, optional PEM certificate from `custom_ca_cert_path`, and optional `reqwest::Proxy::https`.
  * Persists outbound `WorkerEventEnvelope` records in local SQLite (`~/.panel/worker-state.db`, WAL mode) with monotonic `seq_id`.
  * Runs the lifecycle state machine: `Connecting (POST /reconcile)` → `Active (concurrent 25s GET /poll loop + batched POST /events flush loop)` → `BackoffRetry (exponential backoff with jitter on disconnect)`.
* **`local_ipc`**:
  * Binds `127.0.0.1:0` (or configured loopback port), writes `0600` token to `~/.panel/ipc.token`.
  * Exposes `/ipc/v1/stage2/submit-explore`, `/ipc/v1/stage2/submit-compare`, `/ipc/v1/tier2/gate-check`, `/ipc/v1/human/ask`, and `/ipc/v1/unmanaged/heartbeat`.
  * On Stage 2 submissions, runs both `panel_protocol` validators (`TicketDAGDraft::validate` / `ComparisonReport::validate`) and `Sanitizer::scrub_and_validate`. Returns `422 Unprocessable Entity` with unified `Vec<ViolationEntry>` on any failure, or `200 OK` and signals the waiting `explore_compare_runner` channel on success.
* **`worktree_mgr`**:
  * Checks canonical repository path against `/mnt/[a-z]/` on Linux/WSL (`proc/version` containing `microsoft`/`WSL`).
  * Provides `create_readonly_snapshot(project_id, head_sha, round) -> Result<ReadOnlyWorktreeGuard>` (`git worktree add --detach`, `chmod -R a-w`, and RAII/explicit `chmod -R u+w` + `git worktree remove --force` cleanup).
  * Provides `ensure_integration_branch(brief_id, base_sha)` and `create_ticket_worktree(brief_id, ticket_id)`.
* **`explore_compare_runner` & `spec_materializer`**:
  * `explore_compare_runner` coordinates Stage 2.1 and Stage 2.3 sessions by creating a `ReadOnlyWorktreeGuard`, spawning `PiDriver` with `AgentSessionProfile::Stage2ReadOnly`, feeding the structured exploration or comparison prompt, awaiting the validated artifact from `local_ipc`, and enqueueing `WorkerEvent::Stage2ExploreCompleted` or `WorkerEvent::Stage2CompareCompleted`.
  * `spec_materializer` materializes `DomainDocDraft` (`GLOSSARY.md` / `docs/adr/NNNN-*.md`) and `.scratch/<brief_id>/{spec.md,issues/*.md}` in `repo_root`, and `RunSpecQuery` spawns a fresh read-only `pi` (`--tools read,grep,find,ls`) over `repo_root` to emit `SpecQueryAnswered`.
* **`implement_flow_runner`** (replacing Stage 3 Phase A/B `verify_loop` per `ADR-0014` & `ADR-0015`):
  * Handles `PrepareImplementFlowBranch` (`PreFlightDirtyTree` check + committing `GLOSSARY.md` and `docs/adr/` onto `panel/<brief_id>/integration`), `DispatchImplementFlow` (spawning `ImplementFlowOrchestrator` with `PANEL_PROFILE=implement_flow_orchestrator` and `PANEL_ORCHESTRATOR_PID`, two-channel pause catching via `ask_human_decision` and `ledger.md`/`notes.md` Cold Resume, tailing `events.jsonl` / `ledger.md` into `ImplementFlowLedgerUpdated`), Stage 4 `AcceptanceBundle` generation (`stage4-offered` guard), `FinalizeAcceptance`, and `ReworkStage4`.

### 2. Three-Layer Sanitizer Algorithm Specification

```rust
pub struct SanitizerConfig {
    pub repo_root: PathBuf,
    pub home_dir: PathBuf,
    pub max_impl_lines: usize, // Default: 15
}

pub enum SanitizerViolation {
    SecretDetected { field_path: String, rule_name: String, redacted_preview: String },
    PrivateNetworkLeak { field_path: String, matched_host_or_ip: String },
    ImplementationCodeBlock { field_path: String, line_count: usize, snippet_head: String },
}
```

* **L3 Control-Flow Implementation Block Classifier**:
  * Scans fenced code blocks and multi-line code segments line-by-line while tracking brace depth (`{` vs `}`).
  * Lines that declare types/signatures (`pub trait`, `pub struct`, `pub enum`, `interface `, `type `, `fn foo(...) -> Bar;`) without an implementation body do not count as control-flow implementation lines.
  * Inside brace depth `>= 1` of a function/method body, counts contiguous non-comment lines containing control-flow or statement execution markers (`if `, `else `, `for `, `while `, `loop `, `match `, `switch `, `return `, `.await`, `?`, local variable assignments `let mut ` / `const ` inside function scope). If a contiguous implementation block exceeds `max_impl_lines` (15 lines), emits `SanitizerViolation::ImplementationCodeBlock`.

---

## Testing Decisions

### 1. Highest-Level Testing Seam
* **Primary Seam**:
  1. **Sanitizer & Baseline Scanner Seam**: Direct public calls to `Sanitizer::scrub_and_validate` and `BaselineScanner::scan` against real temporary directory structures and realistic multi-language code/secret payloads.
  2. **Worker Daemon Integration Seam (`local_ipc` + `hub_link` + `worktree_mgr` + `verify_loop`)**: Real temporary Git repositories (`git init` with initial commits), real `127.0.0.1` local IPC HTTP server, real local HTTPS test server (with custom self-signed CA certificate) emulating `panel-hub`, and a deterministic scripted `AgentDriver` implementation that performs real file edits in ticket worktrees and invokes real HTTP requests against `local_ipc`.

### 2. What Makes a Good Test
* **Test real Git worktrees, real file permissions, real TLS/CA handshakes, and real multi-ticket merge conflicts**:
  * **Good test (Sanitizer L1/L2/L3)**: Feed a 45-line Rust `trait` + `struct` contract block (assert **PASS**), alongside a 22-line function body containing `match / if / return`, an `sk-proj-...` key, `/home/alice/repo/src/lib.rs`, and `10.10.2.5` (assert path is rewritten in-place to `<REPO_ROOT>/src/lib.rs` and exact `SecretDetected`, `PrivateNetworkLeak`, and `ImplementationCodeBlock` violations are returned with their JSON field paths).
  * **Good test (Read-Only Snapshot Isolation)**: Start `explore_compare_runner` on a temp Git repo while mutating an uncommitted file in the main working tree; verify the snapshot worktree rejects write attempts with `PermissionDenied` (`chmod -R a-w`), the main working tree's dirty file is untouched, and the snapshot worktree is cleanly removed after completion.
  * **Good test (Phase A Boundary & Self-Repair)**: Run a ticket with `owned_paths = ["src/auth/**"]` where the scripted agent first modifies `src/billing/pay.rs` (assert Phase A rejects the out-of-bounds edit and prompts the agent to revert it), then reverts `src/billing/pay.rs` and causes a test failure in `src/auth/mod.rs` (assert Phase A feeds the test failure log back to the agent), and on attempt 2 fixes the test and passes Phase A with zero human `AttentionCard` created.
  * **Good test (Phase B Concurrent Merge Lock & Conflict Self-Healing)**: Run two concurrent tickets `T1` and `T2` branched from the same commit on `panel/b1/integration` that modify adjacent lines in a shared file; verify `IntegrationMergeLock` serializes their Phase B merges, `T1` fast-forwards `panel/b1/integration`, `T2` hits a real Git rebase/merge conflict during Phase B, `verify_loop` feeds the conflict back to `T2`'s agent, the agent resolves the conflict, re-passes `verify_cmds`, and fast-forwards `panel/b1/integration` to include both `T1` and `T2`.

### 3. Modules to Be Tested
* `sanitizer` & `baseline_scanner`: Three-layer deterministic scrubbing/blocking and `<REPO_ROOT>` baseline extraction.
* `hub_link` & `local_ipc`: Custom CA TLS handshake, offline SQLite WAL event buffering & reconnect replay, `ReconcileSnapshot` handshake, `0600` `ipc.token` auth, and `422` in-turn validation error responses.
* `worktree_mgr` & `explore_compare_runner`: WSL `/mnt/*` detection, detached read-only snapshot lifecycle, and Stage 2.1/2.3 execution loop.
* `verify_loop`: Phase A (`owned_paths` + `verify_cmds` + retry feedback), Phase B (`IntegrationMergeLock` + rebase/merge + conflict self-healing), and Stage 4 `AcceptanceBundle` generation & branch finalization.

---

## Out of Scope

* Hosting the public Web console or storing global multi-worker user accounts (belongs to M2 `panel-hub` and M5 `panel-web`).
* Invoking external cloud LLMs directly from `panel-worker` for Stage 2.2 blind proposals (belongs to M3 `solution-mcp`).

---

## Further Notes

* **Clean Teardown of Read-Only Worktrees**: Because `Stage2ReadOnlyWorktree` applies `chmod -R a-w`, `worktree_mgr`'s cleanup guard must first restore user write bits (`chmod -R u+w`) before invoking `git worktree remove --force` so Git and OS directory deletion never fail with `EACCES`.

---

## Tracer-Bullet Tickets (`/to-tickets`)

### Ticket `M4-T1` (Global `#10`): Three-Layer Deterministic `Sanitizer` & Project `BaselineScanner`

**What to build:**  
Deliver `panel-worker`'s outbound security gate (`Sanitizer::scrub_and_validate`) enforcing L1 credential/entropy blocking, L2 `<REPO_ROOT>`/`<HOME>` in-place path normalization and private IP/hostname blocking, and L3 `>15`-line control-flow implementation code block blocking (while allowing arbitrary-length public contract signatures), alongside `BaselineScanner` for extracting sanitized `RepoBaselineFacts`.

**Blocked by:** `M1-T1`, `M1-T2`  
**Blocks:** `M4-T2`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-worker/Cargo.toml", "crates/panel-worker/src/lib.rs", "crates/panel-worker/src/main.rs", "crates/panel-worker/src/sanitizer.rs", "crates/panel-worker/src/baseline_scanner.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-worker sanitizer::`
  * `cargo test -p panel-worker baseline_scanner::`
  * `cargo clippy -p panel-worker -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `Sanitizer::scrub_and_validate` traverses any `Serialize + DeserializeOwned` payload, automatically rewriting occurrences of `repo_root` to `<REPO_ROOT>` and `home_dir` to `<HOME>` in-place across all nested string fields.
- [ ] L1 check detects AWS keys (`AKIA...`), OpenAI/Anthropic keys (`sk-...`), GitHub PATs (`ghp_...`, `github_pat_...`), PEM private keys (`-----BEGIN ... PRIVATE KEY-----`), URL basic-auth credentials (`://user:pass@`), `.env` secret assignments, and high-entropy token strings, returning `SanitizerViolation::SecretDetected` with the exact JSON `field_path`.
- [ ] L2 check detects RFC1918 private IPv4 addresses (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, excluding `127.0.0.1`) and corporate internal domains (`*.internal`, `*.corp`, `*.local`), returning `SanitizerViolation::PrivateNetworkLeak` with the exact JSON `field_path`.
- [ ] L3 check passes a 40+ line Rust/TypeScript code block containing only `trait`, `struct`, `enum`, `interface`, `type`, and bodiless function signatures, and rejects a `>15` line function implementation block containing control-flow statements (`if`, `for`, `while`, `match`, `switch`, `return`, `.await`) inside `{ ... }` with `SanitizerViolation::ImplementationCodeBlock`.
- [ ] `BaselineScanner::scan(&repo_root)` extracts `head_commit_sha`, `tech_stack`, `<REPO_ROOT>`-normalized `module_topology`, and `build_and_test_cmds` from a real Git repository and passes `Sanitizer::scrub_and_validate` with zero violations.

---

### Ticket `M4-T2` (Global `#11`): Enterprise-Proxy `hub_link` (Custom CA, Offline WAL Buffer, 25s Long-Poll) & `127.0.0.1` `local_ipc` Server

**What to build:**  
Deliver `panel-worker`'s outbound communication client (`hub_link`) supporting system/custom CA certificates, `HTTPS_PROXY`, persistent local SQLite WAL event buffering with monotonic `seq_id`, reconnect `ReconcileSnapshot` alignment, and 25-second Long-Polling, together with the loopback-only `local_ipc` server (`127.0.0.1` + `0600` `~/.panel/ipc.token`) providing synchronous Stage 2 validation/sanitization (`422` self-repair responses), Tier 2 gate checks, human decision forwarding, and unmanaged session heartbeats.

**Blocked by:** `M1-T3`, `M4-T1`  
**Blocks:** `M4-T3`, `M6-T2`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-worker/src/hub_link.rs", "crates/panel-worker/src/local_ipc.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-worker hub_link::`
  * `cargo test -p panel-worker local_ipc::`
  * `cargo clippy -p panel-worker -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `hub_link` connects over HTTPS to a local test server using a self-signed root certificate configured via `custom_ca_cert_path` and honors proxy routing configuration.
- [ ] Events emitted while the Hub connection is offline are persisted in the Worker's local SQLite WAL queue with strictly increasing `seq_id`; upon reconnection, `hub_link` first sends `POST /api/v1/worker/reconcile` and then flushes all buffered events in order without loss or duplication.
- [ ] `local_ipc` binds exclusively to `127.0.0.1`, generates `~/.panel/ipc.token` with `0600` permissions, and rejects any IPC request missing or mismatching the `X-Panel-Ipc-Token` header with `401 Unauthorized`.
- [ ] `POST /ipc/v1/stage2/submit-explore` and `POST /ipc/v1/stage2/submit-compare` run both `panel-protocol` structural validators (`TicketDAGDraft::validate` / `ComparisonReport::validate`) and `Sanitizer::scrub_and_validate`; on any violation they return HTTP `422 Unprocessable Entity` with structured `ViolationEntry` items (`field_path`, `code`, `message`, `remediation_hint`), and on success return `200 OK` with the scrubbed artifact.
- [ ] `POST /ipc/v1/tier2/gate-check`, `POST /ipc/v1/human/ask`, and `POST /ipc/v1/unmanaged/heartbeat` validate payloads, enforce `owned_paths` / Tier 2 policy rules, and enqueue sanitized outbound events to `hub_link`.

---

### Ticket `M4-T3` (Global `#12`): `worktree_mgr` (WSL Guard, Read-Only Snapshot Worktree) & Stage 2 `explore_compare_runner`

**What to build:**  
Deliver `worktree_mgr` (WSL `/mnt/[a-z]/...` performance guard, detached `chmod -R a-w` read-only snapshot worktrees, and Stage 3 worktree creation/cleanup) and `explore_compare_runner` (driving `AgentDriver` in `Stage2ReadOnly` profile to execute `DispatchExplore` and `DispatchCompare` end-to-end with in-turn IPC validation).

**Blocked by:** `M4-T2`, `M6-T1`  
**Blocks:** `M4-T4`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-worker/src/worktree_mgr.rs", "crates/panel-worker/src/explore_compare_runner.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-worker worktree_mgr::`
  * `cargo test -p panel-worker explore_compare_runner::`
  * `cargo clippy -p panel-worker -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] `worktree_mgr::detect_wsl_mnt_path` accurately identifies paths mounted under `/mnt/[a-z]/...` on WSL/Linux and emits a structured performance/locking warning event.
- [ ] `worktree_mgr::create_readonly_snapshot` creates a detached Git worktree at `~/.panel/worktrees/<project_id>/stage2-ro-r<round>` and sets all files/directories to read-only (`chmod -R a-w`); any attempt to create or modify a file inside the snapshot worktree fails with OS permission denied (`EACCES`).
- [ ] While `explore_compare_runner` executes in the detached read-only snapshot worktree, concurrent edits to uncommitted files in the main repository working tree remain 100% intact and do not affect the snapshot exploration.
- [ ] `explore_compare_runner` spawns `AgentDriver` with `AgentSessionProfile::Stage2ReadOnly`, awaits a validated submission via `local_ipc` (`/ipc/v1/stage2/submit-explore` or `/ipc/v1/stage2/submit-compare`), restores write permissions (`chmod -R u+w`) and removes the temporary worktree (`git worktree remove --force`) on completion or timeout/abort, and enqueues the scrubbed Stage 2 completion event to `hub_link`.

---

> **ADR-0014 / ADR-0015 更新说明**：原 `M4-T4` 的 Stage 3 Phase A/B `verify_loop` 已被 `implement_flow_runner.rs`（`PrepareImplementFlowBranch` / `PreFlightDirtyTree`、`DispatchImplementFlow` 会话级 `/pi-matt-implement-flow` 编排、双通道人工暂停捕获与 Cold Resume、`ImplementFlowLedgerUpdated` 以及 `ReworkStage4`）和 `spec_materializer.rs`（`DomainDocDraft` + `.scratch/<brief_id>/` 本地物化与 `RunSpecQuery`）取代，详见 `docs/adr/0014-stage3-delegates-to-implement-flow-session.md` 与 `docs/adr/0015-stage2-domain-docs-land-locally-before-worktree-branch.md`。

### Ticket `M4-T4` (Global `#13`): Stage 3 Two-Phase `verify_loop` (Phase A + Phase B Integration Lock) & Stage 4 `AcceptanceBundle`

**What to build:**  
Deliver the Stage 3 & Stage 4 execution engine (`verify_loop`): managing `panel/<brief_id>/integration`, running ticket implementations in isolated read-write worktrees, executing Phase A (`owned_paths` diff check + `verify_cmds` + up to 3 automatic agent self-repair retries), executing Phase B under `IntegrationMergeLock` (rebasing/merging into `panel/<brief_id>/integration`, re-running `verify_cmds`, and feeding any merge conflicts or post-merge test failures back to the agent to self-heal), generating the Stage 4 sanitized `AcceptanceBundle`, and executing `FinalizeAcceptance`.

**Blocked by:** `M4-T3`  
**Blocks:** `INT-T1`  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["crates/panel-worker/src/verify_loop.rs"]`
* `verify_cmds`:
  * `cargo test -p panel-worker verify_loop::`
  * `cargo clippy -p panel-worker -- -D warnings`

**Acceptance Criteria (验收标准):**
- [ ] At Stage 3 start, `verify_loop` creates or resets `panel/<brief_id>/integration` from the brief's base commit and creates an isolated read-write worktree `~/.panel/worktrees/<project_id>/<brief_id>-<ticket_id>` for each dispatched ticket.
- [ ] **Phase A (`VerifyingTicket`)**: When the agent signals completion, `verify_loop` checks `git diff --name-only` against `ticket.owned_paths` and executes `ticket.verify_cmds` sequentially. If any modified file lies outside `owned_paths` or any command exits non-zero, `verify_loop` sends the sanitized violation/log tail back to the agent via `ManagedAgentSession::send_prompt` for automatic repair (up to `max_verify_retries = 3`) without emitting a blocking human `AttentionCard`.
- [ ] **Phase B (`MergingIntegration`)**: After Phase A passes, `verify_loop` acquires `IntegrationMergeLock`, rebases/merges the latest `panel/<brief_id>/integration` into the ticket worktree, and re-runs `ticket.verify_cmds`.
- [ ] When two concurrent tickets `T1` and `T2` both finish Phase A, `IntegrationMergeLock` serializes their Phase B execution: if `T1` advances `panel/<brief_id>/integration` and causes a Git merge conflict or test failure for `T2` during Phase B, `verify_loop` aborts the dirty merge state, releases the lock, feeds the conflict details back to `T2`'s agent, re-runs Phase A → Phase B after the agent resolves it, and fast-forwards `panel/<brief_id>/integration` to include both `T1` and `T2`.
- [ ] Upon Phase B success, `verify_loop` removes the ticket worktree, releases `IntegrationMergeLock`, and emits `WorkerEvent::TicketSucceeded { ticket_id, integration_commit_sha }`.
- [ ] Once all tickets succeed, `verify_loop` runs `global_acceptance_cmds` on `panel/<brief_id>/integration`, generates `AcceptanceBundle` (`git diff --stat` file counts, `ContractDiffSummary` public signature diffs, and `VerifyReport`), scrubs it via `Sanitizer`, and merges/tags `target_branch` upon receiving `FinalizeAcceptance`. A completed requirement is bundled **once**: the offer is recorded durably beside the ledgers (`stage4-offered`) so a daemon restart does not re-run `global_acceptance_cmds` for an offer that is already queued (`docs/adr/0007-…`).
