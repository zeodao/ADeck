# Stage 2 专题实施 Spec：双方案独立生成、证据化对比融合与工票 DAG 拆解

> **文档状态**：Stage 2 Full Implementation Spec (`/to-spec` + Cross-Module `/to-tickets` Traceability)  
> **关联架构**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [stage2-persistent-grill-and-shared-worktree.md](file:///home/zd/panel/docs/specs/stage2-persistent-grill-and-shared-worktree.md) · [ADR-0020](file:///home/zd/panel/docs/adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md)
>
> > **状态声明（Suspended / Superseded by ADR-0020）**：本文件描述的 `Stage2ReadOnlyWorktree`、`submit_stage2_*` 及外部盲 MCP 双方案对比流程已在主链路暂停（Suspended）；现行 Stage 2 主链路以 [stage2-persistent-grill-and-shared-worktree.md](file:///home/zd/panel/docs/specs/stage2-persistent-grill-and-shared-worktree.md)（`Stage2GrillSession` + 共享 `IntegrationWorktree`）为准。  
> **覆盖模块**：M1 `panel-protocol` · M2 `panel-hub` · M3 `solution-mcp` · M4 `panel-worker` · M5 `panel-web` · M6 `agent-plugins`

---

## Problem Statement

在多 Agent 辅助研发中，“从需求描述到动手写代码”是最容易失控的阶段：
1. **单 Agent 视野窄化与确认偏见**：本地工作电脑上的编码 Agent（`pi`）虽然能直接读代码，但受限于内网可用模型或局部代码视角，容易陷入“按最顺手的改法直接糊代码”，忽略架构解耦、并发边界或更优的设计模式；而当让同一个 Agent 评估外部建议时，它又倾向于无脑维护自己的初稿。
2. **双域网络与代码保密红线冲突**：个人外网主机（`solution-mcp`）拥有更强的推理模型与 Antigravity SDK 规划能力，但企业工作电脑上的私有业务实现源码、密钥凭证和内网拓扑绝不能泄露到外网。
3. **探索任务与开发者本地编辑竞态**：如果后台 Agent 在开发者正在编写代码的主工作区直接运行探索或 Git 命令，既可能污染工作区，又会因未提交的脏文件导致混乱。
4. **方案设计与工票执行脱节**：传统流程在批准 Spec 后还要再走一轮冗长的人工拆票；若拆出的工票没有明确的文件独占边界（`owned_paths`）与自动化验证命令（`verify_cmds`），进入 Stage 3 多 Worktree 并发实现时就会频繁爆发合并冲突。

---

## Solution

将 Stage 2（`Specify`）设计为**“只读快照探索 + 物理防锚定盲出方案 + 证据化对比融合 + 一步到位工票 DAG 拆解”**的闭环流水线（同时为小型变更提供 `fast_track` 快车道）：
1. **Stage 2.1 只读快照探索与事实/方案解耦（`WorkerExploring`）**：
   * `panel-worker` 在独立的只读快照 Worktree（`~/.panel/worktrees/<project_id>/stage2-ro-r<round>`，`chmod -R a-w`）中启动进程级卸载写工具与 `bash` 的 `pi`（`--tools read,grep,find,ls` + L1 `git_ro_query`）。
   * `pi` 先提取与需求相关的客观架构与公共接口契约事实 `SanitizedRepoFacts`（仅含类型/Trait 签名，严禁 `>15` 行控制流实现代码），再生成本地初稿 `WorkerProposal`。
   * 提交时通过 L1 工具 `submit_stage2_explore` 同步调用 Worker `local_ipc` 完成 Schema 与三层 `Sanitizer` 校验，违规时在当前对话 Turn 内立即打回自修。
2. **Stage 2.2 物理隔离盲出方案（`McpSolving`，仅 `fast_track == false`）**：
   * `panel-hub` 通过编译期签名级隔离的 `BlindMcpClient::submit_blind_solution(&RequirementBrief, &SanitizedRepoFacts)` 调用外网 `solution-mcp`，**物理杜绝传入 `WorkerProposal`**。
   * `solution-mcp` 驱动 `AntigravitySdkBackend` 独立产出 `McpProposal`，并强制将所有未经 `SanitizedRepoFacts` 证实的前提标记为 `inferred` 假设。
3. **Stage 2.3 证据化对比融合与可执行工票 DAG 拆解（`WorkerComparing`）**：
   * `panel-worker` 在只读快照 Worktree 中对照真实代码核查 `McpProposal` 的每条假设（产出 `reality_checks`）。
   * 强制执行 **Steelman 规则**（先提炼 `McpProposal` 的 1~3 个优胜设计点 `mcp_steelman_strengths`）与 **有据驳回规则**（任何 `rejected_from_mcp` 必须附带 `<REPO_ROOT>/path:line` 真实代码冲突引用）。
   * 融合两者优势生成 `SynthesizedProposal`，产出无环、带 `owned_paths` 和 `verify_cmds` 的 `TicketDAGDraft`、`/grill-with-docs` `open_questions`（含 `recommended` 推荐项与 `allow_custom_answer` 自定义回答开关）以及 `DomainDocDraft`（`glossary_updates`、`adr_drafts`），通过 `submit_stage2_compare` 完成 Turn 内校验后推入 `Attention Inbox`。
4. **Stage 2.4 本地物化、只读 `SpecQuery` 与预检冻结（`WaitDecision` → `SpecFrozen`）**：
   * 进入 `WaitDecision` 时，`panel-worker::spec_materializer` 将 `DomainDocDraft`（`GLOSSARY.md`、`docs/adr/NNNN-*.md`）与 `.scratch/<brief_id>/{spec.md,issues/*.md}`（已 gitignore）本地物化到 `repo_root`（见 `docs/adr/0015-stage2-domain-docs-land-locally-before-worktree-branch.md`）。
   * 用户在 `panel-web` 的 `SpecStudio` 首屏审阅核查仪表条、融合方案、`DomainDocDraftPanel`、采纳/有据拒绝列表，可在 `TicketDagEditor` 中全字段编辑增删工票、在 `SpecQueryDrawer` 发起无状态只读 `SpecQuery`（`POST /api/v1/briefs/{brief_id}/spec-query` → `RunSpecQuery` → `SpecQueryAnswered`）、完成 `open_questions` 后点击 `Approve & Freeze Spec`；冻结后 `PrepareImplementFlowBranch` 检查工作区干净度（有无关脏文件则以 `PreFlightDirtyTree` 暂停），并在 `panel/<brief_id>/integration` 提交领域文档后启动 Stage 3 `/pi-matt-implement-flow`。

---

## User Stories

1. As a **Commander**, I want to toggle `fast_track = true` on a small bugfix or minor tweak in Stage 1, so that Stage 2 skips external `solution-mcp` calling and directly delivers a local `WorkerProposal` plus `TicketDAGDraft` for quick approval.
2. As a **Commander**, I want `fast_track = false` (the default) to automatically run the full three-step dual-proposal pipeline (`WorkerExploring → McpSolving → WorkerComparing → WaitDecision`), so that non-trivial features benefit from both local codebase ground truth and external high-compute architectural design.
3. As a **Commander**, I want Stage 2 exploration and comparison to run inside a detached, read-only Git worktree snapshot (`chmod -R a-w`) with `bash`, `edit`, and `write` physically disabled on the `pi` process, so that my active uncommitted edits in the main working directory are never touched or raced.
4. As a **Commander**, I want the Stage 2.1 agent to extract objective `SanitizedRepoFacts` (module topology, public trait/struct/interface signatures, and architectural constraints within a 24 KB budget) separately from its `WorkerProposal`, so that `solution-mcp` receives unbiased repository context rather than a pre-filtered justification of the Worker's own idea.
5. As a **Security-Conscious Developer**, I want `submit_stage2_explore` and `submit_stage2_compare` to run synchronous Three-Layer Sanitizer checks over localhost IPC and return `isError: true` with exact field violations when a secret, private IP, or `>15`-line control-flow implementation block is detected, so that `pi` repairs the violation within the same turn and zero private source code ever leaves my workstation.
6. As a **Commander**, I want `panel-hub`'s `BlindMcpClient` to accept only `&RequirementBrief` and `&SanitizedRepoFacts` in its Rust function signature, so that it is a compile-time impossibility to leak `WorkerProposal` to `solution-mcp` and anchor the external model.
7. As a **Commander**, I want `solution-mcp` to require the external reasoning model to tag every assumption in `McpProposal.assumptions` as either `verified_in_repo` or `inferred`, so that the Worker knows exactly which external assumptions must be verified against local code in Stage 2.3.
8. As a **Commander**, I want the Worker in Stage 2.3 to verify every `McpProposal` assumption against actual local source files and record a `RealityCheckItem` (`Verified`, `Conflict`, `Infeasible`, or `MissingDep`) with a `<REPO_ROOT>/...` code reference, so that hallucinated external APIs or incompatible crate assumptions are caught before implementation.
9. As a **Commander**, I want the Worker to list 1–3 `mcp_steelman_strengths` before listing any `mcp_proposal_issues`, and to provide a mandatory `<REPO_ROOT>/path:line` `code_reference` for every item in `rejected_from_mcp`, so that valid external architectural improvements are genuinely adopted rather than reflexively dismissed.
10. As a **Commander**, I want Stage 2.3 to produce an executable `TicketDAGDraft` alongside `SynthesizedProposal`—complete with `depends_on`, `owned_paths`, `shared_readonly_paths`, `verify_cmds`, and `acceptance_criteria`—so that approving the spec immediately unlocks Stage 3 execution without a second manual planning ceremony.
11. As a **Commander**, I want `SpecStudio` in `panel-web` to present a conclusion-first view (verification stats bar, synthesized proposal, adopted/rejected highlights, interactive `TicketDAGDraft` editor, and `open_questions` selector) while keeping raw `WorkerProposal` and `McpProposal` in an expandable drawer, so that I can make a high-confidence decision in under two minutes.
12. As a **Commander**, I want `SpecStudio` to block the `Approve & Freeze Spec` button until I select an answer for every mandatory item in `open_questions`, so that unresolved product or architectural ambiguities are never pushed down into coding tickets.
13. As a **Commander**, I want the ability to click `Reject & Re-Explore (Round + 1)` with additional constraints or `Refine MCP Solution (Round + 1)` with targeted direction feedback, and have `panel-hub` automatically mark the old round's `AttentionCard` as `Superseded`, so that the Attention Inbox never contains stale decision cards from outdated rounds.
14. As a **Commander**, I want `panel-hub` to transition to `FailedDegraded` and push a recovery card if `solution-mcp` times out or is unreachable, allowing me to either retry `McpSolving` or degrade gracefully to single-proposal DAG decomposition, so that an external network outage never permanently blocks my local development workflow.
15. As a **Commander**, I want a network blip during `WorkerExploring` or `WorkerComparing` to recover seamlessly via `ReconcileSnapshot` without restarting the running `pi` session or dispatching duplicate Stage 2 rounds.

---

## Implementation Decisions

### 1. Stage 2 End-to-End State Machine & Data Flow
* Governed by `Stage2SubState` (`WorkerExploring`, `McpSolving`, `WorkerComparing`, `WaitDecision`, `SpecFrozen`, `FailedDegraded`) tracked per `(brief_id, active_round)` in `panel-hub`.
* All Stage 2 wire artifacts carry `(project_id, brief_id, proposal_round, parent_round, head_commit_sha, schema_version: "stage2.v2")`.
* When a new round `R + 1` is triggered from `WaitDecision`:
  * `panel-hub` atomically increments `briefs.active_round = R + 1`, inserts a new row in `stage2_rounds(brief_id, round = R + 1)`, updates any open `AttentionCard` for `(brief_id, round = R)` to `status = Superseded`, and broadcasts an SSE `attention_card_updated` event.

### 2. Two-Tier Repository Facts (`RepoBaselineFacts` vs `SanitizedRepoFacts`)
* **`RepoBaselineFacts` (Project-Level Cache)**: Scanned on project binding or `HEAD` change by `panel-worker::baseline_scanner`. Contains `head_commit_sha`, `tech_stack`, `<REPO_ROOT>`-normalized `module_topology`, and `build_and_test_cmds`. Available in Stage 1 (`Discuss`) so the human can select relevant modules when drafting `RequirementBrief`.
* **`SanitizedRepoFacts` (Requirement-Specific Delta, `<= 24 KB`)**: Extracted during Stage 2.1 (`DispatchExplore`) for the modules targeted by `RequirementBrief`. Contains `public_contracts` (pure type/trait/interface definitions and bodiless function signatures) and `constraints_and_debt`. Enforced by M4 `Sanitizer` to contain zero secrets, zero private network addresses, and zero `>15`-line control-flow implementation code blocks.
* **`SpecQuery`（无状态只读计划问答）**: 在 `WaitGrillAnswer` 或 `WaitDecision` 阶段，用户可通过 `POST /api/v1/briefs/{brief_id}/spec-query` 触发 `HubCommand::RunSpecQuery`；`panel-worker` 启动一次性只读 `pi`（`--tools read,grep,find,ls`）直接读取本地 `.scratch/<brief_id>/`、`GLOSSARY.md` 与 `docs/adr/` 并回传脱敏 `SpecQueryAnswered`。

### 3. Read-Only Snapshot Worktree & Process-Level Tool Unloading
* Before spawning `pi` for `DispatchExplore` or `DispatchCompare`, `panel-worker::worktree_mgr` runs `git worktree add --detach ~/.panel/worktrees/<project_id>/stage2-ro-r<round> <head_commit_sha>` and recursively applies read-only permissions (`chmod -R a-w`).
* `PiDriver` spawns `pi --mode rpc --tools read,grep,find,ls` with environment variables `PANEL_SESSION_ID`, `PANEL_PROFILE`, `PANEL_IPC_URL`, and `PANEL_IPC_TOKEN`. `PANEL_PROFILE` is `stage2_explore` for Stage 2.1 and `stage2_compare` for Stage 2.3 — the two values `docs/specs/m6-agent-plugins.md` §"L2 Environment Injection" and `drivers/profile.rs` use; there is no single `stage2_ro` value.
* `pi-panel-bridge` detects either `PANEL_PROFILE=stage2_explore` or `stage2_compare` and registers only `git_ro_query` (`status`, `log`, `show`, `diff`, `ls-files` via `execFile("git", ...)` without shell interpolation) plus the matching termination tool (`submit_stage2_explore` under `stage2_explore`, `submit_stage2_compare` under `stage2_compare`).

### 4. In-Turn Self-Repair via L1 Tool + Local IPC (`422 Unprocessable Entity`)
* `pi` cannot finish Stage 2.1 or Stage 2.3 merely by printing text; it must invoke `submit_stage2_explore` or `submit_stage2_compare`.
* Inside `execute()`, the L1 tool sends the JSON payload to `panel-worker` (`POST /ipc/v1/stage2/submit-explore` or `/ipc/v1/stage2/submit-compare`).
* `panel-worker` runs:
  1. Schema & structural invariant validation (`ComparisonReport::validate()` and `TicketDAGDraft::validate()`);
  2. Three-Layer `Sanitizer::scrub_and_validate()` (rewriting local repo paths to `<REPO_ROOT>/...` in-place and checking for L1 secrets, L2 private IPs/domains, and L3 `>15`-line control-flow implementation code blocks).
* If any check fails, `local_ipc` responds with `422 Unprocessable Entity` and structured `violations`. The L1 tool returns `{ isError: true, content: [...] }` to `pi`, allowing `pi` to fix the offending fields within the same conversation turn (up to 3 attempts).

---

## Testing Decisions

### 1. Highest-Level Testing Seams
Stage 2 spans multiple modules and is tested at three high-level seams:
1. **Contract & Validator Seam (`panel-protocol`)**: Pure-function unit tests on `Stage2SubState::can_transition_to`, `ComparisonReport::validate`, and `TicketDAGDraft::validate`.
2. **Module Integration Seams (`panel-hub`, `solution-mcp`, `panel-worker`, `pi-panel-bridge`, `panel-web`)**:
   * `panel-hub` HTTP router seam verifying `BlindMcpClient` payload isolation, `round + 1` card superseding, and `FailedDegraded` fallback.
   * `panel-worker` + `pi-panel-bridge` local IPC + temporary Git repository seam verifying read-only worktree isolation (`chmod -R a-w`) and `422` in-turn sanitizer/validator self-repair.
3. **End-to-End Pipeline Seam (`INT-T1`)**: Full Stage 1 → Stage 2 → Stage 3 transition across Hub, Worker, Mock/Runner MCP, L1/L2 plugin, and Web store.

### 2. What Makes a Good Test
* Every test must verify an observable cross-component invariant:
  * **Blind Isolation Invariant**: Inspect the raw HTTP body received by `solution-mcp` during Stage 2.2 and assert `0` occurrences of `WorkerProposal` IDs or text.
  * **Zero Leakage & In-Turn Self-Repair Invariant**: Have a scripted/mock agent submit a payload with an API key (`sk-...`), a 25-line `match/if/return` function body, and an invalid DAG cycle on attempt 1; verify it receives `isError: true` with exact violation paths, submits a scrubbed payload on attempt 2, and succeeds with zero leaks on the outbound Hub wire.
  * **Main Working Tree Non-Interference Invariant**: Mutate dirty uncommitted files in the main repo while Stage 2.1 runs in its detached read-only snapshot worktree; verify both complete with zero interference and any write attempt inside the snapshot worktree fails with `EACCES`.
  * **Evidence-Based Rejection Invariant**: Feed an `McpProposal` containing a false assumption; verify `ComparisonReport::validate()` enforces a `<REPO_ROOT>/...` `code_reference` on the rejection and that `SpecFrozen` immediately transitions root tickets in `TicketDAGDraft` to `Ready`.

---

## Out of Scope

* Modifying application/business source code during Stage 2 exploration or comparison (all Stage 2 `pi` sessions run in `Stage2ReadOnlyWorktree`; per `docs/adr/0015-stage2-domain-docs-land-locally-before-worktree-branch.md`, only `panel-worker::spec_materializer` writes drafted `GLOSSARY.md` / `docs/adr/NNNN-*.md` and gitignored `.scratch/<brief_id>/` locally in `repo_root` at `WaitDecision`, and `PrepareImplementFlowBranch` commits those domain docs onto `panel/<brief_id>/integration` upon `SpecFrozen` before Stage 3 worktrees branch).
* Multi-human collaborative voting on Stage 2 proposals (V1 targets a single Commander developer).

---

## Further Notes

* **Cross-Module Ticket Traceability**: Stage 2 functionality is delivered across vertical tickets `M1-T1`, `M1-T2`, `M1-T3`, `M2-T3`, `M3-T1`, `M3-T2`, `M4-T1`, `M4-T3`, `M5-T3`, `M6-T1`, `M6-T2`, and verified end-to-end in `INT-T1`. See the respective module specs and [master-execution-plan.md](file:///home/zd/panel/docs/specs/master-execution-plan.md) for per-ticket blocking edges and acceptance checklists.
