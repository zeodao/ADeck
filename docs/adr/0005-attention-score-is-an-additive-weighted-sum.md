# ADR 0005 — The Attention Inbox score is an additive weighted sum with a saturating wait-age term

- Status: accepted
- Date: 2026-02-21
- Supersedes [ADR 0003](0003-attention-score-is-card-scoped.md) (which proposed a multiplicative form
  the code never implemented)
- Amends `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" →
  `attention_ranker` & `web_api` → "Evaluates deterministic priority score", and `GLOSSARY.md` §5
  (`AttentionInbox`)

## Context

`attention_ranker` ranks the open `AttentionCard`s of the inbox, and ticket 07 AC4 requires the
order to react to cards having different stage weights. The ranking has to be a pure function of
persisted state plus the clock: two Hub processes ranking the same inbox at the same instant must
produce the same order, and the inbox path must not need a background writer.

## Decision

The score is the additive weighted sum implemented by `RankerWeights::score` in
`crates/panel-hub/src/attention_ranker.rs`, and **that is the only form that has ever shipped**:

```
Score = W_block · N_downstream
      + W_stage · stage_weight
      + W_quick · quick_win_speed
      + W_biz   · business_priority
      + min(W_age_max, α · T_wait_min)
```

| Term | Source | Why it is a term |
| :--- | :--- | :--- |
| `N_downstream` | `TicketGraph::transitive_downstream` over the frozen DAG | the ROI of a decision is the work it unblocks, transitively, so this is the dominant term |
| `stage_weight` | the card (set by the stage that opened it) | a Stage 2 gate or Stage 4 sign-off is worth more than one blocked ticket at equal leverage |
| `quick_win_speed` | the card | a one-second binary confirmation beats a ten-minute review of the same leverage |
| `business_priority` | the card | the Commander's own ordering |
| wait age | `now - created_at_ms`, **not** a stored column | starvation control: an ignored card climbs, then stops climbing |

Shipped constants: `W_block = 100`, `W_stage = 10`, `W_quick = 5`, `W_biz = 10`,
`W_age_max = 20`, `α = 0.1` per minute. The per-card factor terms are additive *because* the
weights are chosen so no term can silently trade places with another: one blocked ticket (`100`)
outweighs the heaviest stage (`10 × 3.0`), and the age term saturates at `20`, so it can never
overtake a single unit of unlock leverage.

`quick_win_speed` is stored already inverted — the opening stage writes
`W_quick / max(1, T_est_sec)` into it (`1.0` for a one-second confirmation, `0.2` for a Stage 4
review) — so the ranker needs no per-kind duration table.

## Consequences

- AC4 holds: the ordering reacts to per-card stage weights, quick-win speed and business priority,
  and `one_blocked_ticket_outweighs_the_heaviest_stage` is asserted in the module's own tests.
- The wait-age term is recomputed per request, so the inbox stays a pure read: no background writer,
  no lock contention, and an old card is never buried forever.
- `priority_score` persisted on the card is the score at creation time; the inbox response is the
  authoritative ordering. Persisting the recomputed score would need exactly one writer.
- The multiplicative card-scoped variant recorded in ADR 0003 is rejected, not pending: it made the
  blocked count a non-factor while claiming it as the ranking's justification, it let a zero factor
  erase the tie-breaks, and it had no starvation control.
