# Worktree Lifecycle, Global `worktrees_dir` & Workflow Hardening Spec (`worktree-lifecycle-and-workflow-hardening`)

> **Status:** Ready for Execution (`/grill-with-docs` Rounds 1–3 Confirmed)
> **Baseline:** `develop`
> **Local Tracker:** `.scratch/worktree-lifecycle-and-workflow-hardening/{spec.md,issues/*.md}`
> **Related ADRs:** [ADR-0014](../adr/0014-stage3-delegates-to-implement-flow-session.md) · [ADR-0016](../adr/0016-worktrees-root-and-isolated-integration-worktree-lifecycle.md) · [ADR-0017](../adr/0017-unbounded-implement-flow-sessions-and-reconcile-safety.md)
> **Glossary & Tracker:** [GLOSSARY.md](../../GLOSSARY.md) · [docs/agents/issue-tracker.md](../agents/issue-tracker.md)

---

## 1. Problem Statement

End-to-end workflow review and `/grill-with-docs` audit identified two groups of structural gaps across `panel-worker`, `panel-hub`, `solution-mcp`, and `panel-web`:

### A. Worktree Configuration, Isolation & Teardown Gaps (`ADR-0016`)
1. **No configurable `worktrees_dir` & mixed state directory**: `panel-worker` hardcodes `~/.panel/worktrees` (`worker.toml` has no worktree directory setting) and writes durable `stage4-offered` markers inside `~/.panel/worktrees/<project_id>/<brief_id>/`, risking state loss during worktree cleanup and missing `Sanitizer` / WSL `/mnt/[a-z]` coverage when worktrees live outside `$HOME`.
2. **Stage 2 & Stage 3 mutate `repo_root` in place**: Stage 2 writes uncommitted `GLOSSARY.md` / `docs/adr/` directly into `repo_root`, and Stage 3 runs `git checkout -b panel/<brief_id>/integration` and `/pi-matt-implement-flow` directly inside `repo_root` (`ADR-0015`), hijacking the developer's active checkout, breaking multi-brief concurrency on the same project, and leaving uncommitted tracked files in `repo_root` that block Stage 4 merges.
3. **Stage 2 snapshots cannot see in-flight `.scratch/` specs**: `Stage2ReadOnlyWorktree` is created via `git worktree add --detach`, omitting gitignored `repo_root/.scratch/`, so subsequent requirement explorations cannot inspect active specs to avoid duplicate or conflicting work.
4. **Stage 4 `LocalMerge` corrupts checked-out `target_branch` & lacks lifecycle cleanup**: `finalize_acceptance(LocalMerge)` uses raw `git update-ref refs/heads/<target_branch>`, desynchronizing `repo_root`'s index/working tree whenever `repo_root` has `target_branch` checked out; neither Stage 4 completion nor brief abandonment (`CancelBrief` / inbox gate-card deletion) tears down integration worktrees, orphaned child `pi-worktree-*` checkouts, or merged integration branches.

### B. Full-Pipeline Workflow Reliability Defects (`ADR-0017`)
5. **Premature command ack causes reconnect `Reconcile` to kill live sessions**: `Daemon::dispatch` acknowledges session-spawning directives immediately on task spawn (and `session_binding` omits `PrepareImplementFlowBranch`), causing `WorkerGateway::reconcile_directive` to classify running Stage 2/3 sessions as orphans (`abort_session_ids`) on any network reconnect while failing to recover genuine Worker crashes.
6. **`Finish Grill` drops finalized Q&A constraints & `DomainDocDraft`**: Answers and Commander notes submitted on `Finish Grill` are neither passed to `solution-mcp` (`McpSolving`) nor forwarded in `DispatchCompareCommand` to Stage 2.3 `Compare`, and Stage 2.1's `DomainDocDraft` is lost when Stage 2.3 leaves `domain_doc_draft` unset.
7. **Stale `HEAD` baselines & discarded per-project `default_target_branch`**: `panel-hub` discards `WorkerProjectDescriptor.default_target_branch` (falling back to `"main"`), while `BaselineScanner` scans `rev-parse HEAD` once at startup rather than tracking `refs/heads/<target_branch>` across merges and new briefs.
8. **Stage 3 10-minute `human/ask` duplicate cards, 60-minute hard timeout & multi-project IPC sanitizer mismatch**: `/ipc/v1/human/ask` times out after 600s and causes `ImplementFlowRunner` to emit a duplicate fallback `Stage3BlockedQuestion` card; `DEFAULT_IMPLEMENT_FLOW_TIMEOUT` kills multi-hour runs at 60 minutes with silent `eprintln!` logging (same for `SpecQuery` errors); and `LocalIpcServer` uses only `projects[0]`'s `Sanitizer` while running `ComparisonReport::validate()` before L2 path normalization.

---

## 2. Confirmed Architectural Decisions

### D-WL1. Top-Level `worktrees_dir`, Durable State Separation & Path Sanitization (`ADR-0016`)
- `worker.toml` adds optional top-level `worktrees_dir` (alias `worktree_dir`, env override `PANEL_WORKTREES_DIR`, `~/` expansion, default `~/.panel/worktrees`). All projects share `<worktrees_dir>/<project_id>/…`.
- Durable state (`stage4-offered`, `worker-state.db`, `ipc.token`, `ipc.addr`) lives strictly under `~/.panel/` (e.g. `~/.panel/state/<project_id>/<brief_id>/stage4-offered`), never inside `worktrees_dir`.
- Startup and `SIGHUP` reload check `worktrees_dir` with the WSL `/mnt/[a-z]` guard. `SIGHUP` updates `worktrees_dir` only for newly started sessions while in-flight sessions finish and clean up on their original `WorktreeManager`.
- `Sanitizer` L2 rewrites the active session worktree/snapshot path → `<REPO_ROOT>`, `repo_root` → `<REPO_ROOT>`, `worktrees_dir` → `<WORKTREES_DIR>`, and `home_dir` → `<HOME>`. `LocalIpcServer` resolves the submitting session's project/worktree `Sanitizer` and runs L2 path normalization *before* `ComparisonReport::validate()`.

### D-WL2. Stage 2 `.scratch/` Snapshot Mirroring & Zero-Dirty-Tree Materialization (`ADR-0016`)
- Stage 2 materialization writes `spec.md` (`> **Status:** In Progress`), `issues/<NN>-<slug>.md`, and `domain-doc-draft.md` exclusively under gitignored `repo_root/.scratch/<brief_id>/`, never modifying tracked `repo_root/GLOSSARY.md` or `repo_root/docs/adr/` (`PreFlightDirtyTree` retired).
- `WorktreeManager::create_readonly_snapshot` copies `repo_root/.scratch/` into `<snapshot>/.scratch/` (skipping symlinks) prior to `chmod -R a-w`, and `stage2_explore_prompt` instructs the explorer to inspect `.scratch/*/spec.md` (distinguishing `In Progress` from `Merged` / `Archived` / `Cancelled`) to prevent duplicate or conflicting briefs.

### D-WL3. Isolated Stage 3 `Integration Worktree`, Unbounded Runtime & Indefinite `human/ask` (`ADR-0016`, `ADR-0017`)
- Stage 3 never runs `git checkout` in `repo_root`. `ImplementFlowRunner::prepare_branch` creates/attaches `<worktrees_dir>/<project_id>/<brief_id>-integration` on `panel/<brief_id>/integration` (cut from `refs/heads/<target_branch>`), applies and commits `DomainDocDraft` (`GLOSSARY.md` + `docs/adr/NNNN-*.md`) inside that worktree, syncs `.scratch/<brief_id>/`, and spawns `/pi-matt-implement-flow` with `cwd = <brief_id>-integration`.
- Stage 3 imposes **no default wall-clock timeout** (`implement_flow_timeout_secs` optional in `worker.toml`; omitted/`0` = unbounded, supporting >24h runs).
- `/ipc/v1/human/ask` imposes **no default timeout**, keeping the live `pi` orchestrator parked in memory until answered (`DecisionReply` / `resolve_human_ask` wakes it in place without duplicate `DispatchImplementFlow`, falling back to Cold Resume only if the process is no longer alive; turn-end fallback suppresses duplicate cards when an ask is already open or cancelled).
- Any unexpected Stage 3 error/crash emits `WorkerEvent::ImplementFlowFailed`, opening a recovery `AttentionCard` (`Cold Resume` or `CancelBrief`); `SpecQuery` failures return a structured error payload so `panel-web` never hangs.

### D-WL4. Branch-Aware Stage 4 `LocalMerge`, Archival Teardown & `CancelBrief` (`ADR-0016`)
- **`LocalMerge`**:
  - `repo_root` NOT checked out on `target_branch` → merge in detached `<brief_id>-finalize` worktree + `git update-ref` CAS;
  - `repo_root` checked out on `target_branch` and clean → run `git merge` directly in `repo_root` so working tree, index, and `HEAD` advance together;
  - `repo_root` checked out on `target_branch` with dirty/conflicting files → refuse blind `update-ref` and emit `AcceptanceFinalizeFailed`.
- **Post-Finalize Archival & Teardown (`LocalMerge` / `TagArchive`)**: sync `<brief_id>-integration/.pi/matt-implement/<brief_id>/` back to `repo_root/.pi/matt-implement/<brief_id>/`; update `repo_root/.scratch/<brief_id>/spec.md` status to `Merged` or `Archived`; remove `<worktrees_dir>/<project_id>/<brief_id>-*` and brief-owned `pi-worktree-*` + `git worktree prune`; on `LocalMerge`, delete `panel/<brief_id>/integration`, clear `stage4-offered`, and automatically rescan `RepoBaselineFacts`.
- **`CancelBrief` vs `AbortSession` vs Single-Card Delete**:
  - `AbortSession` stops the running process and cleans transient snapshots / crashed child `pi-worktree-*` while **preserving** `<brief_id>-integration` for Cold Resume.
  - `POST /api/v1/briefs/{brief_id}/cancel` (`HubCommand::CancelBrief`, also offered when deleting a workflow gate card in `AttentionInbox`) transitions the brief to `WorkflowStage::Cancelled`, closes all open cards for the brief, aborts active sessions, removes all `<brief_id>-*` and recorded/brief-scoped `pi-worktree-*` checkouts + `git worktree prune`, deletes unmerged `panel/<brief_id>/integration`, clears `stage4-offered`, and marks `repo_root/.scratch/<brief_id>/spec.md` `Cancelled`.

### D-WL5. Completion-Bound Command Ack, `/grill-with-docs` Forwarding & `target_branch` Baselines (`ADR-0017`)
- `panel-worker` acknowledges session-driving commands (`DispatchExplore`, `DispatchCompare`, `PrepareImplementFlowBranch`, `DispatchImplementFlow`, `ReworkStage4`, all mapped in `SessionBinding`) only when the session task finishes or parks into an explicit card. On genuine Worker crash/reboot reconcile, Stage 2 commands auto-reenqueue, whereas interrupted Stage 3 runs clean orphaned child `pi-worktree-*` checkouts and open a Stage 3 recovery `AttentionCard`.
- `Finish Grill` passes sanitized `Stage2GrillLedger` Q&A conclusions and Commander notes (`clarified_constraints`, excluding `worker_proposal`) to `solution-mcp`, and passes `grill_ledger` + `domain_doc_draft` in `DispatchCompareCommand` to Stage 2.3 (carrying forward Stage 2.1's `domain_doc_draft` when Stage 2.3 leaves it `None`).
- `panel-hub` persists `default_target_branch` per project from `ProjectSync` and uses it across Stage 3/4. `BaselineScanner` anchors to `refs/heads/<target_branch>` (fallback `HEAD` only if absent), auto-rescanning on `LocalMerge` and refreshing `head_commit_sha` from `refs/heads/<target_branch>` at Stage 2 Round 1 / `Reject & Re-Explore`.

---

## 3. Ticket Index (`.scratch/worktree-lifecycle-and-workflow-hardening/issues/`)

| # | Ticket | Status | Blocked by |
| :-: | :--- | :--- | :--- |
| 01 | `01-protocol-worktree-cancel-and-workflow-contracts.md` | `ready-for-agent` | — |
| 02 | `02-mcp-and-hub-workflow-hardening.md` | `ready-for-agent` | 01 |
| 03 | `03-worker-worktrees-dir-sanitizer-ipc-and-stage2-snapshots.md` | `ready-for-agent` | 01 |
| 04 | `04-panel-web-cancel-brief-recovery-and-spec-query-errors.md` | `ready-for-agent` | 01 |
| 05 | `05-worker-daemon-isolated-implement-flow-and-config-docs.md` | `ready-for-agent` | 02, 03 |
| 06 | `06-e2e-worktree-lifecycle-reconcile-and-docs-sync.md` | `ready-for-agent` | 02, 04, 05 |

---

## 4. Verification Gate

- `cargo run -p panel-protocol --bin export_schemas -- --check`
- `bash scripts/test-all.sh` (fmt, clippy `-D warnings`, workspace Rust tests + E2E, pnpm typecheck + Vitest + Playwright + `panel-web` build)
