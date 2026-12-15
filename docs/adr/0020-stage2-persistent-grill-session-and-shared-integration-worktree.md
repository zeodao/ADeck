# ADR 0020 — Persistent Stage 2 `/grill-with-docs` session over a shared, gitignore-mounted `Integration Worktree`

- Status: accepted
- Date: 2026-12-15
- Amends [ADR 0014](./0014-stage3-delegates-to-implement-flow-session.md) and [ADR 0016](./0016-worktrees-root-and-isolated-integration-worktree-lifecycle.md)

Running Stage 2 exploration inside ephemeral, `chmod -R a-w`, shell-less `Stage2ReadOnlyWorktree` snapshots created and destroyed on every round caused three severe failures in real multi-round requirements:
1. Roughly half of all grill questions were false ambiguities caused by missing gitignored workstation assets (`runtime/`, `.env`, `.venv/`, `runs/`, external test fixtures) and the inability to run read-only shell probes.
2. Destroying the `pi` session and clearing draft artifacts between grill rounds forced every round to re-scan the repository from scratch and repeatedly ask the same questions under new `question_id`s, while forcing the model to translate conversational `/grill-with-docs` turns into rigid `submit_stage2_explore` JSON schemas.
3. `Sanitizer` L1 high-entropy heuristics repeatedly rejected `brief_<uuid>` identifiers, dotted/kebab question IDs, and filenames with HTTP `422`, prompting the agent to mutate `brief_id` to pass validation.

Just as `ADR-0014` replaced the synthetic Rust per-ticket Stage 3 loop with a persistent `/pi-matt-implement-flow` session, Stage 2 now delegates requirement clarification and spec/ticket authoring directly to a single persistent `/grill-with-docs` `pi` session sharing the requirement's `Integration Worktree` with Stage 3.

## Decision

1. **Unified `Integration Worktree` from Stage 2 start + propagating gitignored mounts**:
   - `Stage2ReadOnlyWorktree` is retired. Entering Stage 2 creates/attaches `<worktrees_dir>/<project_id>/<brief_id>-integration` on `panel/<brief_id>/integration` immediately, keeping concurrent briefs isolated from `repo_root` and from each other.
   - `panel-worker` mounts `repo_root`'s gitignored top-level entries (such as `runtime/`, `.env`, `.venv/`, `node_modules/`, `testsets/`, `runs/`, and `.scratch/`, excluding `.pi/` and configurable build-cache directories such as `target/`) into the worktree via unprivileged symlinks and registers every mounted path in `.git/worktrees/<name>/info/exclude` so `git status --porcelain` stays completely clean (including directory-slash `.gitignore` rules).
   - A repository worktree `post-checkout` hook automatically applies the same symlink mounts and per-worktree `info/exclude` entries to child `pi-worktree-*` checkouts spawned by `/pi-matt-implement-flow` in Stage 3 so `coder` and `reviewer` subagents run tests against the exact same runtime environment.
2. **Single persistent `Stage2GrillSession` with documentation-only write guard and natural-language wrap-up**:
   - Stage 2 spawns one persistent managed `pi` session (`PANEL_PROFILE=stage2_grill`) inside `Integration Worktree` with `bash` and file tools enabled. Modifying production source code is prevented in two layers: L1 `pi-panel-bridge` permits `write`/`edit` only to `GLOSSARY.md`, `docs/adr/**`, and `.scratch/<brief_id>/**`, and `panel-worker` runs a post-turn `git status --porcelain` check that automatically rolls back any unauthorized tracked or unignored code changes made via `bash`.
   - `submit_stage2_explore` / `submit_stage2_compare` JSON questionnaires are retired, and external blind dual-proposal solving (`McpSolving` / `ComparisonReport`) is suspended pending a future redesign spec. Each settled grill turn pushes the session's full Markdown `Last Assistant Message` to `panel-web`; the Commander either sends a natural-language reply to continue grilling in the same live `pi` session (with cold-resume fallback across daemon restarts) or clicks **Wrap Up** once the model has no further questions.
   - On **Wrap Up**, the same `pi` session writes `.scratch/<brief_id>/spec.md` and `.scratch/<brief_id>/issues/<NN>-<slug>.md` (live-shared with `repo_root/.scratch/` via symlink, remaining gitignored) and finalizes `GLOSSARY.md` / `docs/adr/**`. `panel-worker` verifies the spec and ticket files exist on disk, auto-commits tracked `GLOSSARY.md` / `docs/adr/**` changes onto `panel/<brief_id>/integration`, and uploads a read-only `Stage2SpecSnapshot` (`spec.md`, parsed `issues/*.md`, and domain-doc Git diff) to `WaitDecision`.
   - At `WaitDecision`, the Commander either approves to launch Stage 3 `/pi-matt-implement-flow` in place inside the same `Integration Worktree`, or returns natural-language revision notes to the `Stage2GrillSession` so all content edits remain agent-authored.
3. **Default `Sanitizer` passthrough mode & mandatory Simplified Chinese**:
   - `Sanitizer` retains its three-layer implementation in `panel-worker` for staged re-introduction later, but adds an `enabled` configuration toggle defaulting to `false` (full passthrough, zero `422` rejections or `[REDACTED_*]` rewrites) while end-to-end Stage 2–4 workflows stabilize.
   - All managed Stage 2 and Stage 3 agent prompts enforce Simplified Chinese for human-facing messages, questions, `spec.md`, and `issues/*.md` (preserving exact English code symbols, paths, and commands, and following a bound repository's existing language convention when editing an already-present `GLOSSARY.md` or `docs/adr/`).

## Consequences

- Stage 2 explorers and Stage 3 `coder`/`reviewer` subagents can inspect gitignored binaries, `.env` configurations, virtualenvs, and external fixtures and run shell probes without polluting `git status` or racing across concurrent briefs.
- Multi-round grilling preserves full conversation memory in one live `pi` process, eliminating repeated pseudo-questions and JSON schema / `Sanitizer` `422` loops.
- `SpecStudio` / `SpecifyTab` simplifies from a dual-proposal JSON DAG form editor into a conversational `/grill-with-docs` thread plus a read-only Markdown `Stage2SpecSnapshot` approval gate.
