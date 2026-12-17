# ADR 0007 — Stage 4 acceptance is triggered by the Worker, from its own durable expectation set

- Status: accepted
- Date: 2026-02-21
- Amends `docs/specs/m4-panel-worker.md` (Stage 4 / `M4-T4`) and the daemon's dispatch description

## Context

`VerifyLoop::stage4_accept` is the only producer of `WorkerEvent::AcceptanceBundleReady`, and the
Hub's `Stage4SignOff` card, `FinalizeAcceptance` path and `enter_accept_stage` transition all hang
off that event. Nothing called it in the shipped binaries:

- the protocol offers no command that asks for a bundle (the seven `HubCommand` variants are
  `ScanBaseline`, `DispatchExplore`, `DispatchCompare`, `DispatchTicket`, `DecisionReply`,
  `AbortSession`, `FinalizeAcceptance`), and
- `Daemon::accept` took an `expected_ticket_ids` argument from a caller who did not exist.

So the Hub waited on a bundle forever. The gap is structural rather than an oversight in one ticket:
"which tickets complete this brief" is knowledge the Hub has and the Worker does not, while "the last
ticket just landed" is knowledge the Worker has and the Hub does not.

## Decision

The Worker owns both halves of the trigger:

1. **Expectation is durable.** Every `HubCommand::DispatchTicket` writes the ticket id to
   `~/.panel/worktrees/<project_id>/<brief_id>/expected/<ticket_id>` *before* the agent session
   starts. That directory is the requirement's expected set; it survives restarts, and `restart_stage3`
   clears it together with the landed-ticket ledger (a fresh run re-dispatches its own tickets).
2. **Completion is decided locally.** `VerifyLoop::accept_when_complete` reads the expected set from
   disk, joins it with the landed-ticket ledger, and:
   - refuses quietly (`Ok(None)`) when nothing is expected or a ticket is still owed;
   - refuses quietly (`Ok(None)`) when the offer was already made — a durable marker,
     `~/.panel/worktrees/<project_id>/<brief_id>/stage4-offered`, written after the
     `AcceptanceBundleReady` event is in the outbound WAL queue and cleared only by `restart_stage3`;
   - otherwise builds, sanitizes and queues the `AcceptanceBundle`.
3. **Two trigger points, no new protocol.** The daemon calls it after every successful ticket landing
   (in the same task that landed it) and once at startup for every brief with a recorded expectation
   that has not been offered yet — the restart case, where the last landing happened in a previous
   process.

A brief that completes while the Hub is unreachable is therefore not lost: the bundle goes through
the same WAL queue as every other event. The re-offer question ("what if the bundle is delivered
twice?") is answered on both sides, and the compare-and-set in `enter_accept_stage` alone does **not**
answer it: `on_acceptance_bundle` checked `current_stage.can_transition_to(Accept)` before that CAS,
`Accept → Accept` is illegal, so a second delivery was refused as a transition error and its ledger
row could never drain — the one condition `docs/adr/0001-…` tells operators to watch. The Hub
therefore absorbs a bundle for a project already in `Accept` (the sign-off card exists, open or
decided, so nothing is duplicated and nothing errors), and the Worker does not re-bundle a completed
requirement at all.

## Consequences

- `M4-T4`'s "once all tickets succeed … generates `AcceptanceBundle`" and master plan §4 Scenario 1
  step 7 are reachable from the shipped binaries without a Hub-side change.
- The direction of the coupling is the conservative one: an expectation is only ever added by a
  dispatch, and an unlanded expectation withholds the sign-off rather than offering a partial bundle.
  A requirement whose last ticket was dispatched but never landed blocks on that ticket, which is a
  visible state (the Hub knows the ticket is still `Running`/`Blocked`) rather than a silent merge.
- A rejected alternative was to add a `HubCommand::RequestAcceptance` variant: it would put a
  "please bundle now" round trip in the protocol for a condition the Worker already observes, and the
  Hub would have to poll its own ticket table to decide when to send it.
- Building a bundle runs the brief's `global_acceptance_cmds`, so the startup reconcile runs in a
  background task; the poll loop keeps draining the Hub meanwhile. The offer marker means that cost
  is paid once per completed requirement rather than once per boot.
- Clearing the marker depends on an explicit re-run (`restart_stage3`, `M4-T4` AC1's "or resets"),
  which still has no production caller — a deliberate re-run of an accepted requirement is a
  follow-up entry point, and the marker is cleared with the ledgers when it lands.

## Addendum (INT-T1, ticket 20): the expected set is not the requirement's ticket set

The decision above is sound, and one consequence of it is visible only with a real diamond DAG: the
expected set is written by *dispatch*, and a diamond is dispatched one edge at a time. After the root
ticket of `T1 → (T2, T3) → T4` lands, the Worker's expected set is `{T1}`, so
`accept_when_complete` sees a complete requirement, builds a bundle for a brief that still owes three
tickets, and writes the `stage4-offered` marker. The Hub refuses that bundle (`AcceptanceNotReady`,
because its own ticket table is the authority on completeness) — but the refused event keeps its row in
the applied-event ledger and is replayed the moment the last ticket lands. The result is that
`GET /api/v1/briefs/{brief_id}/acceptance-bundle` returns the *stale* bundle: its `head_commit_sha` and
its `ticket_reports` describe the requirement as it stood after the first ticket, and
`FinalizeAcceptance` names a head the integration branch has moved past (`SignedOffCommitMismatch`).

Two directions would fix it, both outside ticket 20's `owned_paths`:

1. **Arm the marker only for a complete expectation.** The Worker cannot know the graph (ADR-0007's
   premise), so this would need the Hub to tell it — a `HubCommand` carrying the frozen ticket set at
   Stage 3 start, which is the "no new protocol" property this ADR chose against.
2. **Make `enter_accept_stage` refuse (and not persist) a bundle whose reports do not cover the
   brief's tickets**, so a premature offer leaves no stale record to replay and the next landing offers
   again. The Hub already computes exactly this check; the change is to reject rather than to accept
   and log.

Until one lands, `tests/e2e` records the diamond's expected ticket set up front
(`Stack::expect_tickets`, the same durable record a dispatch writes) so the one offer it makes is
complete, and this note is where an operator reading ADR-0007 learns that the marker can be armed
prematurely.

## Addendum (stage4-reconcile-resign, ticket 02): the marker records the offered head, and a changed head re-offers

The decision above said the Worker "does not re-bundle a completed requirement at all" and that the
`stage4-offered` marker is "cleared only by `restart_stage3`". Both statements are superseded by the
stage4-reconcile-resign decision (`Commander`, 2026-12-17): signing off pins the bundle's
`head_commit_sha`, but the integration branch must stay mutable — resolving a merge conflict or
merging a moved `target_branch` adds commits, and re-running `finalize_acceptance` against the old
head fails with `SignedOffCommitMismatch` with no recovery path. A completed requirement therefore
sometimes *must* re-bundle.

The marker semantics change as follows:

1. **The marker records the offered head.** `~/.panel/state/<project_id>/<brief_id>/stage4-offered`
   (the ADR-0016 state location, not the worktrees path above) contains the integration head the
   queued `AcceptanceBundle` described.
2. **The same head keeps the offer idempotent.** Re-delivered batches, restart reconciles of a
   sealed ledger, and re-runs against an unchanged branch never produce a second
   `AcceptanceBundleReady` — the property ADR-0007 originally bought, now keyed on the head instead
   of the marker's mere existence.
3. **A changed head re-offers.** When the integration head differs from the recorded one, the
   Worker builds and queues a fresh bundle naming `previous_head_commit_sha` and the
   `head_change_files` between the two heads, and updates the marker. This runs on the normal
   completion paths and on the new `HubCommand::ReconcileIntegration` (merge the current
   `target_branch` into the integration branch, re-run the acceptance commands, re-offer).
4. **Clearing semantics stay explicit.** `Stage4Rework` (reject & rework) and brief teardown clear
   the marker; nothing else does.

The Hub side changes with it: for a brief already in `Accept`, a same-head bundle is still absorbed
silently, but a changed-head bundle now replaces `briefs.acceptance_bundle_json`, supersedes every
open `Stage4SignOff` card, and opens a fresh sign-off card showing `old head → new head` — so the
Commander signs the new head instead of `finalize_acceptance` failing on the pinned one. Re-signing
is always a human gesture: the head moving never auto-accepts (parent spec §2, decision on
re-sign-off). Conflicts surfaced by `ReconcileIntegration` abort the merge and go through the Stage 4
conflict path (ticket 03); nothing is forced onto disk.

## Addendum (stage4-reconcile-resign, ticket 01): the offer preflights the target

The accident that produced the stage4-reconcile-resign round exposed one more gap upstream of the
re-sign-off loop: a bundle is generated at the Stage 3 completion head, but `target_branch` may have
advanced since (another brief's `LocalMerge`), and the conflict only surfaced at sign-off time inside
`finalize_acceptance`'s `git merge` — after the Commander had already inspected and accepted a bundle
that described a head that could no longer be landed.

The Worker therefore preflights `target_branch` before generating any bundle, inside
`stage4_accept` — the single funnel every bundle-producing path shares (Stage 3 completion, the
restart reconcile of a sealed ledger, and `ReconcileIntegration`). The preflight is a side-effect-free
`git merge-tree --write-tree --name-only <integration head> <target head>` run in the Integration
Worktree:

1. **Clean and the target advanced** → the target is merged into the integration branch (a real
   merge, in the Integration Worktree) before the `global_acceptance_cmds` re-run, so the offered
   bundle's `head_commit_sha` names the synced head and its `global_verify_report` was produced
   there. This composes with the ticket-02 marker semantics: the sync moves the head, so the offer is
   never swallowed by the same-head idempotence. An already-merged target (ancestor or equal head)
   produces no extra merge commit — the pre-upfront behavior is preserved byte for byte.
2. **Conflicts** → no bundle is generated and nothing is touched: the conflicted file list (from
   `merge-tree`'s `--name-only` output) plus both heads are reported to the Hub through
   `WorkerEvent::AcceptanceFinalizeFailed`, the same Stage 4 conflict path ticket 03 turns into
   actionable cards, and `stage4_accept` fails (`Stage4PreflightConflict`).
3. **Any other failure** (unwritable worktree, unexpected git state, a real merge that fails even
   though the simulation was clean) → also reported through `AcceptanceFinalizeFailed`
   (`Stage4PreflightSyncFailed`); the preflight result is never faked into a bundle.

Stage 3 in-session merging and review are untouched: the preflight runs only on the Stage 4
bundle-generation path, after the ledger is sealed.

## Addendum (stage4-reconcile-resign, ticket 03): the conflict card has three resolution paths, and a resolution re-offer must pass acceptance

Tickets 01 and 02 made conflicts surface early and re-offers possible; ticket 03 closes the loop the
2026-12-17 accident exposed at the card level: the `AcceptanceFinalizeFailed` conflict card offered
only `Accept & Tag` and an unconditional `Retry Accept & Merge` that re-failed identically on an
unchanged branch (the user clicked it three times in the incident). Three decisions:

1. **The conflict card names the conflict and offers the paths.**
   `WorkerEvent::AcceptanceFinalizeFailed` carries a structured, sanitized
   `<REPO_ROOT>`-relative `conflict_files` list (`#[serde(default)]` for deploy order — an older
   Worker's prose-only event still deserialises), and the Hub's conflict card shows
   `target_branch`, the integration head, the branch name, and the file list. Its options are the
   three paths from the parent spec §2 decision 3: `resolve_conflict_with_agent` (option a),
   `conflict_resolved_retry` (option b), and `accept_and_tag` (unchanged). The unconditional
   `Retry Accept & Merge` is removed: retrying a head that has not moved is the failure mode the
   round exists to eliminate, and both resolution options already re-run acceptance on a changed
   head before anything is re-offered.
2. **Option (a) — the conflict-resolution agent.** `HubCommand::ResolveConflictWithAgent` runs a
   managed agent session inside the Integration Worktree, prompted with
   `docs/merge-conflict-policy.md`'s whitelist (`.gitignore`, `GLOSSARY.md`, `docs/STATUS.md`) and
   union rules plus both provenances (heads, commit subjects, conflict-hunk summaries, and where
   both sides' documents live). The worktree is the source of truth, not the agent's word: the
   Worker starts the real merge, lets the agent resolve and commit, and then verifies no unmerged
   paths remain and the head advanced. A conflict that touches anything outside the whitelist is
   never auto-resolved: the agent does not even run; a `Stage3BlockedQuestion` card (via
   `HumanDecisionRequested`) opens with both provenances and 2–3 trade-off options, and the
   conflict is reported so a conflict card stays actionable. The Commander's answer returns to the
   Worker as a `DecisionReply` for the `conflict-resolution-<brief_id>` session (the Hub skips the
   Stage 3 cold-resume for that identity): `keep_integration_side` / `keep_target_side` apply the
   chosen side to every conflicted file, conclude the merge, and continue into the gated
   re-offer; `resolve_manually_and_retry` changes nothing and leaves the continuation to the
   conflict card's manual path. An agent that gives up is reported honestly: the merge is
   aborted, the branch stays at its head, and `AcceptanceFinalizeFailed` is emitted — no faked
   success.
3. **Option (b) — manual resolution is head-checked.** `conflict_resolved_retry` dispatches
   `ReconcileIntegration` with a new optional `expected_previous_head` naming the signed-off SHA.
   A merge that leaves the head at that SHA means nothing was resolved; the Worker reports a
   failure instead of silently offering nothing (other callers — ticket 02's restart reconcile and
   the e2e outbox path — leave the field `None` and keep the lenient idempotent behaviour).

One gate binds both options and was missing from every re-offer path: **any commit produced by
conflict resolution changes the integration tree, so the `global_acceptance_cmds` must pass on the
new head before a bundle is re-offered.** A red verdict offers no bundle; the failure (failing
commands, exit codes, output tails) is emitted through `AcceptanceFinalizeFailed` and the conflict
card path stays actionable. Stage 3 completion and the ticket-02 restart reconcile are untouched:
they still offer the bundle with its (possibly red) report attached, as ADR-0007 originally
specified.
