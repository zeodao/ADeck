# ADR 0022 — Stage 3 `Acceptance Self-Repair`, unified Landlock `Managed Session Sandbox`, and `Project Health Inspection`

- Status: accepted
- Date: 2026-12-18
- Amends [ADR 0007](./0007-stage-4-is-triggered-by-the-worker.md), [ADR 0014](./0014-stage3-delegates-to-implement-flow-session.md), [ADR 0016](./0016-worktrees-root-and-isolated-integration-worktree-lifecycle.md), and [ADR 0021](./0021-host-session-lifetime-and-active-subagent-liveness.md)

Three operational gaps remained in `panel-worker`'s unattended execution harness:
1. When `/pi-matt-implement-flow` reached `state: complete`, `stage4_accept` synced `target_branch` (`Stage 4 Target Preflight`) and ran `global_acceptance_cmds` with `offer_on_failed_acceptance = true`, immediately pushing a red `AcceptanceBundle` to `AttentionInbox` and interrupting the Commander whenever an acceptance command failed.
2. Managed agent trees and acceptance commands ran with unrestricted user-level write access across the workstation filesystem (including `repo_root`'s working tree and sibling repositories), while traditional mount-namespace sandboxes (`bwrap`) hide external directories the Commander asks an agent to inspect for reference and fail inside `NoNewPrivs=1` / AppArmor-restricted environments.
3. Bound projects had no cloud-initiated harness inspection to surface `AGENTS.md`/`CLAUDE.md` prompt bloat, broken doc references, missing `acceptance_cmds`, or degraded workstation sandboxing before starting requirements.

## Decision

1. **Bounded Stage 3 `Acceptance Self-Repair` before any `Stage 4 Offer` (amending `ADR-0007`)**:
   - Reaching ledger `state: complete` (on initial completion, `Stage4Rework`, or post-restart `reconcile`) no longer transitions immediately to `WorkflowStage::Accept` when `global_acceptance_cmds` is non-empty and fails.
   - Instead, the requirement stays in `WorkflowStage::Implement`: `panel-worker` projects coarse `AcceptanceGateStatus` (`phase ∈ {checking, repairing}`, `repair_attempt`, `max_repair_attempts`, defaulting to `2` via `max_acceptance_fix_attempts`) onto `ImplementFlowLedgerSnapshot`, and feeds the failing command summary back into the `ImplementFlowSession` (`send_prompt` in-place when live per `ADR-0021`, or Cold Resume on daemon-restart reconcile).
   - Human escalations (`ask_human_decision`) mid-repair do not consume a repair attempt; `Stage4Rework` resets the counter to `0`; an unchanged integration HEAD across a repair attempt trips an early circuit breaker. Only when `global_acceptance_cmds` passes — or `max_acceptance_fix_attempts` is exhausted — does `panel-worker` emit `ImplementFlowCompleted` and `AcceptanceBundleReady` (offering a red bundle only on exhaustion).
2. **Unified Linux Kernel `Landlock` `Managed Session Sandbox` (read-everywhere, write-allowlist)**:
   - Rather than wrapping commands in `bwrap` mount namespaces or masking read paths, `panel-worker` enforces a single unified `ManagedSandbox` policy via Linux kernel `Landlock` (applied in a `#![forbid(unsafe_code)]`-clean self-reexec wrapper `panel-worker __sandbox-exec` that calls `restrict_self()` and replaces its image in-place via `CommandExt::exec`, preserving PID, `process_group(0)`, and RPC stdio pipes) across every workstation subprocess tree it spawns (`Stage2GrillSession`, `SpecQuery`, `ImplementFlowSession`, `conflict-resolution`, and `global_acceptance_cmds`), leaving developer-launched `UnmanagedAgentSession` terminals untouched.
   - The ruleset grants read/execute across `/` so agents can inspect sibling repositories and external reference files mentioned by the Commander, while keeping `<repo_root>`'s tracked working tree read-only and restricting filesystem writes strictly to the requirement's `Integration Worktree`, `<worktrees_dir>/<project_id>/`, `~/worktrees/<brief_id>-integration/`, canonicalized targets of top-level worktree symlinks mounted per `ADR-0020` (excluding `.git` and `.pi`, including secondary external symlink targets; dangling symlinks are skipped), `<repo_root>/.git`, `<repo_root>/.scratch/<brief_id>`, `/tmp`, `~/.pi`, standard toolchain caches (`~/.cargo`, `~/.rustup`, `~/.cache`, `~/.local/share/pnpm`, `~/.npm`), and configured `sandbox_writable_paths`. Network access is unrestricted.
   - `sandbox_mode` defaults to `"auto"` (enforcing Landlock whenever supported by the Linux/WSL2 kernel and recording degradation otherwise; `"required"` fails closed; `"off"` disables enforcement).
3. **Cloud-initiated `Project Health Inspection` unified with `RepoBaselineFacts`**:
   - `panel-hub` exposes `POST /api/v1/projects/{project_id}/inspect` (enqueuing `HubCommand::ScanBaseline`) and `panel-worker` exposes `panel-worker doctor [--json]` over the same deterministic inspection engine.
   - Every baseline scan populates `RepoBaselineFacts.health_findings` (`AGENTS.md`/`CLAUDE.md` bloat, broken repo-relative links, empty `acceptance_cmds`, Landlock sandbox status, `pi` availability, and WSL `/mnt/*` 9P warnings) for display in `panel-web` (Stage 1 and project management) without opening `AttentionCard` items.

## Consequences

- Routine post-merge and global-check regressions are absorbed autonomously inside Stage 3 before interrupting the Commander, while preserving visibility (`checking` vs `repairing (k/N)`) in `BriefWorkspace -> Implement`.
- `panel-worker` remains a zero-external-dependency single Rust binary whose OS write boundary (`repo_root` working tree protected read-only while `.git/` and worktrees remain writable) is kernel-enforced across all `pi-subagents` descendants and testable inside standard `cargo test` harnesses.
- Commanders can trigger and review per-project harness health directly from `panel-web` or `panel-worker doctor` with zero inbox noise.
