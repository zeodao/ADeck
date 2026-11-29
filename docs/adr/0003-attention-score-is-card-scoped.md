# ADR 0003 — The Attention Inbox score is card-scoped and multiplicative

- Status: accepted
- Date: 2026-02-20
- Supersedes `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" →
  `attention_ranker` & `web_api` → "Evaluates deterministic priority score" (additive form).

## Context

`attention_ranker` ranks open `AttentionCard`s for `GET /api/v1/attention-inbox`. The spec's draft
formula was additive:

```
Score = (W_block × N_downstream) + W_stage + W_quick / max(1, T_est_sec) + W_biz
      + min(W_age_max, α × T_wait_min)
```

Two problems showed up once the ranker was written against real cards:

1. **The wait term reorders identical cards by age.** Two Tier 1 confirmations that differ only in
   when they were created would swap places every minute, which is not a ranking the Commander can
   learn or trust. Waiting time is a property of the *inbox*, not of a card's value.
2. **`N_downstream` is not additive with stage weight.** A Stage 2 gate blocking twelve tickets and a
   Tier 2 approval blocking one are not related by addition; a cheap, low-leverage card could climb
   past a high-leverage one by summing enough small terms.

## Decision

The shipped score is multiplicative over card-scoped factors:

```
Score = (W_stage × stage_weight) × (W_quick × quick_win_speed) × (W_biz × business_priority)
```

`stage_weight`, `quick_win_speed` and `business_priority` are the fields of
`AttentionPriorityFactors` carried on the card. `downstream_blocked_count` and the transitive
`N_downstream` are still computed by `TicketGraph` — they are what `TicketScheduler` uses to decide
which tickets unlock, and they are surfaced on the card — but they are not a ranking term.

The multiplicative form gives the property the additive draft lacked: scaling by zero (a card that
blocks nothing downstream) keeps it below any card that does, whatever its stage.

## Consequences

- AC4 ("cards having different stage weights") holds for any positive weights, because a heavier
  stage cannot be cancelled by a cheap neighbour.
- `wait_age_ms` is *recomputed per request* rather than read from the row, so the ranking stays a pure
  read: no background writer, no lock contention on the inbox path.
- `priority_score` stored on the card is the score at creation time; the inbox response is the
  authoritative ordering. A future persistence of the recomputed score would need a single writer.
