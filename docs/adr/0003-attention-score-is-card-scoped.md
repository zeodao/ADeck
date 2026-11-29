# ADR 0003 — The Attention Inbox score is card-scoped and multiplicative

- Status: **superseded by [ADR 0005](0005-attention-score-is-an-additive-weighted-sum.md)**
- Date: 2026-02-20
- Superseded: 2026-02-21

> **Correction (2026-02-21).** This record described a multiplicative score that the shipped
> `attention_ranker` never implemented: `crates/panel-hub/src/attention_ranker.rs` and its own tests
> (`score_grows_with_every_term_of_the_formula`, `one_blocked_ticket_outweighs_the_heaviest_stage`,
> `the_age_term_saturates_at_the_cap`) assert the additive form all along. An ADR that describes code
> it does not describe is worse than no ADR, so it is superseded rather than quietly edited: read
> [ADR 0005](0005-attention-score-is-an-additive-weighted-sum.md) for the score that ships. The text
> below is kept only as the record of a rejected proposal.

## Context

`attention_ranker` ranks open `AttentionCard`s for `GET /api/v1/attention-inbox`. The spec's draft
formula was additive:

```
Score = (W_block × N_downstream) + W_stage + W_quick / max(1, T_est_sec) + W_biz
      + min(W_age_max, α × T_wait_min)
```

Two problems were believed to show up once the ranker was written against real cards:

1. **The wait term reorders identical cards by age.** Two Tier 1 confirmations that differ only in
   when they were created would swap places every minute, which is not a ranking the Commander can
   learn or trust.
2. **`N_downstream` is not additive with stage weight.** A Stage 2 gate blocking twelve tickets and a
   Tier 2 approval blocking one were said to be unrelated by addition.

## Decision (rejected — never shipped)

The proposed score was multiplicative over card-scoped factors:

```
Score = (W_stage × stage_weight) × (W_quick × quick_win_speed) × (W_biz × business_priority)
```

## Why it was rejected

- The justification was false for the form it proposed. "A card that blocks no downstream work
  cannot outrank one that unblocks a whole branch" does not follow from a product in which
  `N_downstream` is not a factor at all: with the shipped default factors a Stage 2 gate carries
  `stage_weight = 3.0` and a blocked ticket `0.0`, so the multiplication would have ranked the
  blockers *below* the gate regardless of leverage, and any zero factor would collapse the score to
  zero, erasing the tie-breaks the Commander actually needs.
- Starvation: with no age term a low-leverage card is never promoted, which is the failure mode the
  capped wait-age term exists to prevent.
- The additive form satisfies AC4 directly, because `stage_weight`, `quick_win_speed` and
  `business_priority` are per-card factors of the constants rather than constants themselves.

See [ADR 0005](0005-attention-score-is-an-additive-weighted-sum.md).
