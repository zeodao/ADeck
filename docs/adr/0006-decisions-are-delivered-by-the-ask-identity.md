# ADR 0006 — A `DecisionReply` is addressed by the ask identity, not by the card id

- Status: accepted
- Date: 2026-02-21
- Amends `docs/specs/m1-panel-protocol.md` (`AttentionCard`, `AttentionResolution`,
  `HumanDecisionRequestedEvent`) and `docs/specs/m2-panel-hub.md` (the `DecisionReply` round trip)

## Context

A Stage 3 agent blocks inside `POST /ipc/v1/human/ask` until the Commander decides. The Worker's
`DecisionInbox` keeps waiters in that process; each waiter was registered under a process-local
counter and resolved by an exact `session_id` match. The Hub, meanwhile, opened an `AttentionCard`
whose only identity was a Hub-generated `card_<hex>` id, and `HubCommand::DecisionReply` carried
`AttentionResolution`s that named only that `card_id`.

Nothing carried the ask across the boundary, so the daemon had to guess: it passed `card_id` to
`resolve_human_ask` as if it were a session id. It never matched, every ask ran out its 600-second
timeout as `superseded`, and the m6 US9 / ticket-11 AC5 forward ("await the human Commander's
`AttentionResolution`") was dead in the composition even though each module's own tests passed.

## Decision

The Worker's ask identity travels on the wire, in both directions:

```
                    HumanDecisionRequestedEvent { session_id, ask_id, … }
local_ipc  ─────────────────────────────────────────────────▶  panel-hub
   │ (waiter registered under ask_id)                            │  Stage3BlockedQuestion card
   │                                                             │  carries answer_to { session_id, ask_id }
   │                                                             │
   │        HubCommand::DecisionReply { resolutions: [ AttentionResolution { card_id,
   │                                    answer_to { session_id, ask_id }, … } ] }
   ◀─────────────────────────────────────────────────────────────┘
   └─ DecisionInbox::resolve(answer_to, resolution)
```

- `HumanDecisionRequestedEvent` gains `ask_id`: the Worker's local, process-unique ask id.
- `AttentionCard` and `AttentionResolution` gain
  `answer_to: Option<HumanAskIdentity { session_id, ask_id: Option<String> }>`. The card records who
  is waiting; the resolution echoes it verbatim, because the Hub is a courier here and must not
  invent an identity.
- `DecisionInbox` resolves by that identity: an exact `ask_id` (which must agree with its
  `session_id`) wins, otherwise the resolution goes to that session's oldest open ask. The
  session-only rule is a rule, not a guess: it covers a question from a Worker built before `ask_id`
  existed, whose event deserialises with `""` and whose answer therefore names its session only. A
  resolution with no identity at all (`answer_to: None`) matches nothing, and a resolution whose
  identity matches no waiter is answered `false` and logged — guessing is how one Commander's answer
  reached the wrong agent's question.

  A Tier 2 approval no longer travels this way at all: its card registers no ask, so the Hub sends no
  `DecisionReply` for it and the Escalation Resume is its delivery path
  (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). That is what removed the case where a
  session-only resolution answered whichever `/ipc/v1/human/ask` the session happened to have open.
- Tier 2 approvals block the **turn**, not a waiter, and the answer reaches the ticket as a fresh
  session rather than as a `DecisionReply` (`docs/adr/0009-…` makes it a one-shot grant on that
  re-dispatch). `POST /ipc/v1/tier2/gate-check` answers synchronously
  with `Tier2GateResolved` and registers no waiter, so an agent's Tier 2 gate is decided by that
  response; the L1 `pi-panel-bridge` refuses the gated `tool_call` for the turn and its block message
  says exactly that (`packages/pi-panel-bridge/src/tool-call-guard.ts`). The card exists so the
  Commander records the decision, and the **Hub** is what resumes the ticket: resolving it takes the
  Hub's own `Blocked → Running` edge and re-dispatches the ticket in the same gesture
  (`panel_hub::web_api::TicketScheduler::dispatch_resumes`), so a Worker whose session ended starts a
  fresh one and reports `Ready → Running → VerifyingTicket → MergingIntegration → Succeeded` from a
  lifecycle the Hub can follow. Idempotence is the Worker's: a `DispatchTicket` for a ticket it is
  already running is ignored (the answer reaches that session through the ask identity below, or, for
  a Tier 2 approval, as the grant it arms before asking) and one for a ticket it already landed is
  re-reported from the landed-ticket ledger.

  **The re-dispatch replays the answer.** The fresh session has no memory of the question and is not
  the session that asked, so `DispatchTicketCommand` gains `resume: Option<AttentionResolution>` —
  `None` on a first dispatch, the Commander's resolution (`chosen_option_id`,
  `open_question_answers`, `note`) on an Escalation Resume — and the Worker seeds the session's first
  prompt from it (`panel_worker::verify_loop::stage3_resume_prompt`). Without that replay a
  gated-command ticket re-asked the question it had just had answered, opened a second card, and
  spent its Phase A/B budget without ever landing. The prompt states the decision as taken and tells
  the agent to act on it rather than raise it again; a *new* question with new context is still
  allowed.

  What this ADR does **not** deliver is m6 US8's original shape: holding the gated `tool_call` open
  and answering it from the `DecisionReply`. No ticket on this branch owns that seam — the L1 bridge
  refuses the call for the turn — so it stays a named follow-up, not an assumed waiter. The earlier
  revision of this bullet claimed the bridge (m6 US8, ticket 15) would deliver it; ticket 15 is
  resolved and does not. Its shape, for whoever picks it up: `POST /ipc/v1/tier2/gate-check` would
  have to register the turn as a waiter (the answer arriving later than the response it already sent),
  which is an M1 protocol change, plus the bridge holding the `tool_call` open until that answer lands
  — the same identity this ADR defines for asks, applied to a turn instead of an ask.

  The *approval* half of US8 no longer depends on that seam: the Commander's allow now travels with
  the operation it approves and the Worker holds it as a one-shot grant, so the resumed session's
  identical command runs once instead of being graded again
  (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). The refusal described below is still per
  turn; what changed is that the decision is no longer lost with the turn that asked.

`answer_to` is `#[serde(default)]`, so a card stored before this field existed still deserialises;
`HumanDecisionRequestedEvent::ask_id` is `#[serde(default)]` for the same reason, so that **deploy
order does not matter**: one missing correlation key must not make a whole `WorkerEventBatch`
undeserialisable (its WAL queue would retry a poison batch forever). An absent `ask_id` arrives as
`""`, which the Hub turns into `ask_id: None` — the session-only identity above.

## Consequences

- The round trip works for the shipped composition, not only per module: the Hub echoes what the
  Worker sent, and the Worker's own ask id is the correlation key.
- Two asks from one session stay separately answerable (the ask id disambiguates them), which the
  session-only rule could not do.
- The option ids on a `Stage3BlockedQuestion` are still the agent's free-text answers; the ask
  identity is orthogonal to the answer and both travel on the same `AttentionResolution`.
- A `DecisionReply` whose ask already timed out is answered `false` and logged with the session and
  ask ids it named, so "the Commander's answer arrived too late" is now observable rather than
  indistinguishable from "the answer was misaddressed".
- An escalation answered after its agent's run ended resumes the requirement instead of stalling it:
  the answer takes the Hub's `Blocked → Running` edge and re-dispatches the ticket **with the
  answer on the directive**, the Worker starts a fresh session if the old one is gone and prompts it
  from that answer instead of from the plain contract, and a success report the abandoned session had
  already emitted is coalesced through the legal edges instead of being refused and retried for ever
  (`panel_hub::web_api` §`on_ticket_succeeded`). Both halves are tested end to end at the wire: the
  Hub's `an_escalation_answered_after_its_session_ended_redispatches_the_ticket` (which asserts the
  replay on the polled directive) and `panel-worker`'s
  `a_ticket_whose_previous_session_ended_runs_again_from_a_fresh_session` and
  `a_resumed_ticket_starts_from_the_commanders_answer` (the resumed prompt carries the option, the
  note and the "do not ask again" instruction, while `a_first_dispatch_is_prompted_with_no_decision`
  pins the unchanged first dispatch).
- A Tier 2 decision is recorded for the Commander, replayed into the resumed session's prompt, and
  resumes its ticket in a fresh session. It is still not delivered to the gated `tool_call` itself,
  because that seam (hold the call open, answer it from the `DecisionReply`) has no owner on this
  branch; the approval is instead a one-shot grant the resumed session spends
  (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). Stating that here is deliberate — the
  alternative was an ADR that forbade guessing in one bullet and legitimised it in the next.
