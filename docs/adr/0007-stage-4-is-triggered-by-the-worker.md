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
