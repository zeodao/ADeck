# ADR 0014 — Stage 3 delegates implementation, review, and merge to a session-mode `pi-matt-implement-flow` run

- Status: accepted
- Date: 2026-12-08
- Supersedes the native Stage 3 per-ticket `VerifyLoop` (Phase A / Phase B) and `TicketScheduler` (`DispatchTicket`) execution path in `docs/architecture.md`, `docs/specs/m2-panel-hub.md`, `docs/specs/m4-panel-worker.md`, and `docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md` / `docs/adr/0013-tier2-approval-blocks-in-place-with-resume-fallback.md`

Panel's original Stage 3 orchestrated every ticket individually across `panel-hub::TicketScheduler` and `panel-worker::VerifyLoop` (Phase A ticket self-check + Phase B `IntegrationMergeLock`), with no independent code-reviewer or whole-branch final-reviewer gate. Meanwhile, `pi-matt-implement-flow` already automates dependency-wave worktrees, per-ticket `coder` + two-axis `reviewer` fix loops, integration merges, and whole-branch `final-reviewer` checks inside `pi`. Rather than duplicating that orchestration in Rust, we replace the native Stage 3 execution engine with a session-level `ImplementFlow` integration.

## Considered Options

- **Keep dual Stage 3 engines (`matt_implement_flow` + `native_dag`)**: preserves existing `VerifyLoop` Phase A/B tests untouched, but forces maintaining two divergent Stage 3 state machines, UI boards, and protocol surfaces.
- **Add native Rust Reviewer & Final-Reviewer phases to `VerifyLoop`**: keeps per-ticket `owned_paths` hard blocking in Rust, but duplicates `pi-matt-implement-flow`'s battle-tested ledger, resume, and two-axis review workflow.
- **Session-level `ImplementFlow` replacement (chosen)**: `panel-worker` launches a single managed `pi` orchestrator session running `/pi-matt-implement-flow` on the brief's branch, catches human questions/pauses into `AttentionInbox`, projects a read-only `ImplementFlowLedgerSnapshot` from `.pi/matt-implement/<brief_id>/`, and hands off the finished branch to Stage 4 (`Accept`).

## Consequences

- `panel-hub` and `panel-worker` remove the per-ticket `DispatchTicket` / `VerifyLoop` Phase A/B state machine in favor of `DispatchImplementFlow` / `ImplementFlowRunner`, while preserving Stage 4 `AcceptanceBundle`, `FinalizeAcceptance` (`LocalMerge` / `TagArchive`), and adding `Stage4Rework`.
- Mid-run questions and blockers are caught through two channels: the L1 `ask_human_decision` tool (for explicit tool asks) and a turn-end/exit ledger check on `.pi/matt-implement/<brief_id>/ledger.md` + `notes.md` (when `pi` pauses to ask without calling the tool), resuming the run via `pi-matt-implement-flow`'s native Cold Resume once the Commander answers in `AttentionInbox`.
- `pi-subagents` child processes (`coder`, `reviewer`, `final-reviewer`) spawned by the orchestrator run under `pi-matt-implement-flow`'s own worktree isolation and gates without inheriting `pi-panel-bridge`'s orchestrator profile or duplicate lifecycle hooks.
- `PipelineDagBoard` renders a lightweight read-only projection of `ImplementFlowLedgerSnapshot` alongside `FleetMonitor` live session controls (`InjectFeedback`, `AbortSession`).
