# ADR 0011 — `WorkflowStage` belongs to each `RequirementBrief`, with concurrent briefs per `Project`

- Status: accepted
- Date: 2026-11-30
- Amends `docs/specs/m2-panel-hub.md` (`projects.current_stage` / `briefs` schema) and `GLOSSARY.md` (`Project`, `WorkflowStage`)

`projects.current_stage` originally held a single strictly monotonic `WorkflowStage` (`Discuss → Specify → Implement → Accept`), which deadlocked every registered project after its first brief entered `Implement` or `Accept`. We move `WorkflowStage` ownership to `briefs.stage` so one `Project` (a repository container bound to a `Worker`) can host multiple concurrent active `RequirementBrief` lifecycles, each isolated on its own `panel/<brief_id>/integration` branch.

## Considered Options

- **Serial briefs per project** (only one active brief until archived/cancelled): avoids `main` merge collisions, but blocks starting a second requirement on the same repository while a first awaits Stage 4 sign-off.
- **Concurrent briefs per project (chosen)**: aligns with multi-agent parallel work and matches the per-brief integration branch architecture.

## Consequences

- `projects.current_stage` becomes a derived overview display rather than a state-machine gate; `freeze_spec` and `on_acceptance_bundle` check and advance `briefs.stage`.
- If Brief #2's Stage 4 `FinalizeAcceptance` conflicts with `main` after Brief #1 merged, the Worker fails closed without silent overwrite and opens a recovery card so the Commander can choose `accept_and_tag` or resolve locally rather than mutating an already-signed-off branch.
- To prevent concurrent briefs and tickets from saturating the workstation, `panel-worker` enforces a configurable global concurrency limit (`PANEL_MAX_CONCURRENT_SESSIONS`, default `4`), queueing excess dispatches locally.
- Stage 3 events and Tier 2 grants carry `brief_id` so two concurrent briefs declaring the same `ticket_id` (e.g. `T1`) never collide.
