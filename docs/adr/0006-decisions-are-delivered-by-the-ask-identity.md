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
  session-only rule is **the Tier 2 rule**, not a guess: a Tier 2 approval gate blocks a *tool call*
  rather than a registered ask, so its card carries `session_id` with `ask_id: None` and there is
  nothing more precise to name. A resolution with no identity at all (`answer_to: None`) matches
  nothing, and a resolution whose identity matches no waiter is answered `false` and logged —
  guessing is how one Commander's answer reached the wrong agent's question.
- Tier 2 approvals have a card but **no consumer yet**, and pretending otherwise is what made the
  earlier revision of this paragraph read as a contradiction. `POST /ipc/v1/tier2/gate-check`
  answers synchronously with `Tier2GateResolved` and registers no waiter, so an agent's Tier 2 gate
  is decided by that response, never by a `DecisionReply`. The card exists so the Commander can
  record the decision, and the only thing a `DecisionReply` for it can reach today is an unrelated
  `/ipc/v1/human/ask` the same session happens to hold open. The consumer is the L1
  `pi-panel-bridge` (m6 US8, ticket 15), which will hold the gated `tool_call` open instead of
  answering inline; until it lands, a Tier 2 answer that reaches no waiter is logged, not guessed.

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
- A Tier 2 decision is recorded for the Commander but not yet delivered to the gated tool call: the
  card is a record, and the delivery seam is ticket 15's. Stating that here is deliberate — the
  alternative was an ADR that forbade guessing in one bullet and legitimised it in the next.
