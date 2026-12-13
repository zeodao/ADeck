# ADR 0015 — Stage 2 `grill-with-docs` writes domain docs locally and commits them on the requirement branch before worktrees open

- Status: superseded by [ADR 0016](./0016-worktrees-root-and-isolated-integration-worktree-lifecycle.md)
- Date: 2026-12-08
- Amends `docs/architecture.md` and `docs/specs/stage2-dual-proposal.md` ("Out of Scope: modifying any repository file or creating branches during Stage 2")

`pi-matt-implement-flow` dispatches every `coder` subagent in a fresh Git worktree cut from the run's base commit and rejects any run whose working tree is dirty (`git status --porcelain` must be empty). If Stage 2 `grill-with-docs` kept `GLOSSARY.md` updates and `docs/adr/` records only inside `panel-hub`'s SQLite database or Hub JSON payloads, newly created Stage 3 worktrees would never see them in Git.

## Decision

1. **Local materialization during Stage 2**: Stage 2 exploration and comparison remain in a `Stage2ReadOnlyWorktree` (`chmod -R a-w`) for codebase inspection, but output a sanitized `DomainDocDraft` (`glossary_updates`, `adr_drafts`) alongside `ComparisonReport` and `TicketDAGDraft`. Before entering `WaitDecision`, `panel-worker` writes the drafted `GLOSSARY.md` / `docs/adr/NNNN-*.md` changes and `.scratch/<brief_id>/{spec.md,issues/*.md}` locally into `repo_root` so the Commander (and any fresh `SpecQuery` `pi` session) can audit them on disk.
2. **Pre-flight clean-tree check & branch commit before Stage 3 worktrees**: Upon `Approve & Freeze Spec`, `panel-worker` syncs any UI `TicketDAGDraft` edits to `.scratch/<brief_id>/`, inspects `repo_root` via `git status --porcelain`, and:
   - If only the brief's `GLOSSARY.md` / `docs/adr/` changes are modified (`.scratch/` is gitignored), checks out or creates `panel/<brief_id>/integration` and commits those domain docs before launching `/pi-matt-implement-flow`;
   - If unrelated dirty files exist in `repo_root`, pauses with a `PreFlightDirtyTree` `AttentionCard` offering explicit Commander choices (`commit_all`, `stash_unrelated_and_commit_docs`, or `retry_after_manual_cleanup`) instead of silently touching uncommitted developer edits.

## Consequences

- Every `coder` and `reviewer` worktree spawned by `pi-matt-implement-flow` inherits the committed `GLOSSARY.md` and `docs/adr/` entries from `panel/<brief_id>/integration` while `main`/`develop` remains untouched until Stage 4 `Sign-off & Merge`.
- `SpecQuery` ("summarize or clarify the current spec") can spawn a fresh read-only `pi` session directly over the local `.scratch/<brief_id>/`, `GLOSSARY.md`, and `docs/adr/` files without persistent chat state.
