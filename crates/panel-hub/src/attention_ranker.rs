//! Deterministic ROI ranking for the Attention Inbox, and the DAG algebra it ranks by.
//!
//! See `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" →
//! `attention_ranker`, and `GLOSSARY.md` §5 for `AttentionInbox`, `AttentionCard` and `QuickBatch`.
//!
//! The Commander's attention is the scarce resource of the whole control plane, so the inbox is
//! ordered by one arithmetic formula rather than by a heuristic:
//!
//! ```text
//! Score = W_block · N_downstream + W_stage · stage_weight + W_quick · quick_win_speed
//!       + W_biz · business_priority + min(W_age_max, α · T_wait_min)
//! ```
//!
//! | Term | Where it comes from | Why |
//! | :--- | :--- | :--- |
//! | `N_downstream` | [`TicketGraph::transitive_downstream`] over the frozen DAG | the ROI of a decision is the work it unblocks, transitively |
//! | `stage_weight` | the card, set by the stage that opened it | Stage 2 gates and Stage 4 sign-offs outrank a single blocked ticket |
//! | `quick_win_speed` | the card | a one-second binary confirmation beats a ten-minute review at equal leverage |
//! | `business_priority` | the card | the Commander's own ordering |
//! | `wait age` | `now - created_at_ms`, **not** a stored column | starvation control: an ignored card climbs, then stops climbing |
//!
//! Every input is either persisted or derived from the clock, so two Hub processes ranking the same
//! inbox at the same instant produce the same order. The age term is capped ([`RankerWeights::age_cap`])
//! so a week-old card cannot outrank a fresh gate that unblocks the larger half of the DAG — it
//! only guarantees an old card is never buried forever.
//!
//! ## How the spec's constants become per-card factors
//!
//! `docs/specs/m2-panel-hub.md` writes the same score. The `W_stage`, `W_quick` and `W_biz` of the
//! formula are the constants of [`RankerWeights`], and they multiply factors that are carried
//! **per card** on `AttentionPriorityFactors`:
//!
//! * `AttentionPriorityFactors` carries a `stage_weight`, a `quick_win_speed` and a
//!   `business_priority`, so a constant-only `+ W_stage` would not satisfy ticket 07's AC4, which
//!   requires the order to react to cards having different stage weights.
//! * `quick_win_speed` is a stored per-kind constant the card builder writes, not a measurement: no
//!   `T_est_sec` is estimated anywhere, and `W_quick / max(1, T_est_sec)` is computed by nobody. The
//!   builders write `1.0` for a `DegradedRecovery` or `Tier2ApprovalGate`, `0.5` for a
//!   `Stage2SpecGate` or `Stage3BlockedQuestion`, and `0.2` for a `Stage4SignOff`, so
//!   `W_quick · quick_win_speed` separates a one-click recovery from a sign-off review without the
//!   ranker needing a per-kind duration table. `docs/adr/0005-attention-score-is-an-additive-weighted-sum.md`
//!   carries the mapping; the `web_api` card builders and the `workflow_engine` ones are what pin it.
//!
//! `docs/adr/0005-attention-score-is-an-additive-weighted-sum.md` records the shipped form and why
//! each term is additive; `docs/specs/m2-panel-hub.md` and `GLOSSARY.md` §5 describe the same score.
//!
//! ## Where the DAG algebra lives
//!
//! `docs/architecture.md` §M2 assigns the `Implement`-stage scheduling
//! to `web_api`'s [`ImplementFlowScheduler`](crate::web_api::ImplementFlowScheduler), and the `N_downstream` count
//! read here ([`TicketGraph`]) is what both the unlock step and this ranker use. `workflow_engine`
//! owns the Stage 2 decisions only.
//!
//! # Quick Batch
//!
//! Homogeneous `Tier 1` binary/enum cards — same project, same `AttentionKind`, same ordered
//! `option_id` list — share one [`batch_group_id`](AttentionCard::batch_group_id) and are resolved
//! with a single click (`POST /api/v1/attention-inbox/batch-resolve`). A group needs at least two
//! open members: a lone binary card is just a card, and a `Tier 2` card is never batched because
//! high-risk operations require individual review (`GLOSSARY.md` §5).
//!
//! Membership is also filtered by the caller ([`AttentionRanker::with_batch_filter`]), because a
//! batch resolves in one transaction and can therefore only carry decisions whose whole effect is
//! "record the answer". The `web_api` decision router installs that rule; this module only enforces
//! it.
//!
//! # The DAG algebra
//!
//! [`TicketGraph`] is the adjacency list of a frozen `TicketDAGDraft`, built from `tickets` rows.
//! It answers the two questions the inbox and the Stage 3 scheduler both need: how many tickets a
//! decision transitively unblocks, and which `Pending` tickets have just become dispatchable.

use std::collections::{BTreeMap, BTreeSet};

use panel_protocol::domain::{
    AttentionCard, AttentionKind, AttentionPriorityFactors, AttentionStatus, AttentionTier,
};
use panel_protocol::state::TicketStatus;
use panel_protocol::{CARD_OPTION_DISMISS_NOTICE, CARD_OPTION_REPLY_UNMANAGED_PI};
use serde::Serialize;

use crate::db::sha256_hex;

/// Bytes of the batch-group digest kept in a [`batch_group_id`](AttentionCard::batch_group_id).
const BATCH_GROUP_DIGEST_CHARS: usize = 16;

/// Milliseconds in the minute the age term is denominated in.
const MS_PER_MINUTE: f64 = 60_000.0;

/// The weights of the ROI formula; see the module docs.
///
/// The defaults are the ones the Hub ships with, ordered so the terms cannot silently trade places:
/// one blocked ticket (100) outweighs the heaviest stage (`10 × 3.0`), the age term saturates at 20
/// so it can never overtake a *single* unlock-leverage difference, and quick-win/business are
/// tie-breakers between decisions of equal leverage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RankerWeights {
    /// `W_block`: score per transitively blocked ticket.
    pub per_blocked_ticket: f64,
    /// `W_stage`: score per unit of the card's `stage_weight`.
    pub stage: f64,
    /// `W_quick`: score per unit of the card's `quick_win_speed`.
    pub quick_win: f64,
    /// `W_biz`: score per unit of the Commander's `business_priority`.
    pub business: f64,
    /// `W_age_max`: the ceiling the wait-age term saturates at.
    pub age_cap: f64,
    /// `α`: wait-age score per minute a card has been open.
    pub age_per_minute: f64,
}

impl Default for RankerWeights {
    fn default() -> Self {
        Self {
            per_blocked_ticket: 100.0,
            stage: 10.0,
            quick_win: 5.0,
            business: 10.0,
            age_cap: 20.0,
            age_per_minute: 0.1,
        }
    }
}

impl RankerWeights {
    /// The ROI score of one card's factors, given how long it has waited.
    pub fn score(&self, factors: &AttentionPriorityFactors, wait_age_ms: u64) -> f64 {
        let blocked = f64::from(factors.downstream_blocked_count);
        let stage = f64::from(factors.stage_weight);
        let quick = f64::from(factors.quick_win_speed);
        let business = f64::from(factors.business_priority);
        let minutes = wait_age_ms as f64 / MS_PER_MINUTE;

        self.per_blocked_ticket * blocked
            + self.stage * stage
            + self.quick_win * quick
            + self.business * business
            + (self.age_per_minute * minutes).min(self.age_cap)
    }
}

/// One open Quick Batch: the homogeneous `Tier 1` cards a single click may resolve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuickBatch {
    /// The shared [`AttentionCard::batch_group_id`].
    pub batch_group_id: String,
    /// The project every member belongs to.
    pub project_id: String,
    /// The decision kind every member asks for.
    pub kind: AttentionKind,
    /// The members, in inbox (priority) order.
    pub card_ids: Vec<String>,
}

/// The ranked Attention Inbox: the open cards in priority order, plus their Quick Batches.
#[derive(Debug, Clone, PartialEq)]
pub struct AttentionInbox {
    /// Open cards, strictly descending by `priority_score`; ties broken by age then `card_id`.
    pub cards: Vec<AttentionCard>,
    /// Every group of two or more homogeneous open `Tier 1` cards, ordered by `batch_group_id`.
    pub batches: Vec<QuickBatch>,
}

/// Which cards a single Quick Batch click may resolve.
///
/// The `web_api` decision router owns the answer (an option that advances a state machine cannot be
/// applied by the batch's one transaction), so the ranker keeps it as a pluggable rule and groups
/// nothing but what the caller declares batchable.
pub type BatchFilter = fn(&AttentionCard) -> bool;

/// The ROI ranker: turns open cards into a deterministic inbox order.
///
/// `PartialEq`/`Eq` compare the weights only: two rankers are the same ranker when they rank the
/// same way, whatever function pointer the batch rule happened to be built from.
#[derive(Debug, Clone, Copy)]
pub struct AttentionRanker {
    weights: RankerWeights,
    batchable: BatchFilter,
}

impl Default for AttentionRanker {
    fn default() -> Self {
        Self::new(RankerWeights::default())
    }
}

impl PartialEq for AttentionRanker {
    fn eq(&self, other: &Self) -> bool {
        self.weights == other.weights
    }
}

impl Eq for AttentionRanker {}

impl AttentionRanker {
    /// A ranker using `weights` that groups every homogeneous `Tier 1` card.
    pub fn new(weights: RankerWeights) -> Self {
        Self {
            weights,
            batchable: |_| true,
        }
    }

    /// Restrict Quick Batch membership to the cards `batchable` accepts.
    pub fn with_batch_filter(mut self, batchable: BatchFilter) -> Self {
        self.batchable = batchable;
        self
    }

    /// Rank `cards` as of `now_ms`, recomputing every score from the clock and the DAG.
    ///
    /// `graphs` maps a `brief_id` to the frozen ticket graph of that requirement; a card whose
    /// brief has no graph yet (a Stage 2 gate before the DAG is frozen, or a card from a brief the
    /// caller did not load) keeps the `downstream_blocked_count` the stage that opened it computed.
    ///
    /// Cards that are not [`AttentionStatus::Open`] are dropped here rather than by the caller, so
    /// "the inbox only ever lists open cards" is a property of the ranker, not of a handler.
    pub fn rank(
        &self,
        cards: impl IntoIterator<Item = AttentionCard>,
        graphs: &BTreeMap<String, TicketGraph>,
        now_ms: i64,
    ) -> AttentionInbox {
        let mut ranked: Vec<AttentionCard> = cards
            .into_iter()
            .filter(|card| card.status == AttentionStatus::Open)
            .map(|card| self.rescore(card, graphs, now_ms))
            .collect();

        // Descending score, then the card that has waited longest, then the identifier: the last
        // two keys only ever break exact ties, so the sequence is total and reproducible.
        ranked.sort_by(|a, b| {
            b.priority_score
                .total_cmp(&a.priority_score)
                .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
                .then_with(|| a.card_id.cmp(&b.card_id))
        });

        let mut batches = quick_batches(&ranked, self.batchable);
        // A card's group is whatever this read computed, never what a previous read wrote back.
        for card in &mut ranked {
            card.batch_group_id = None;
        }
        for batch in &mut batches {
            for card_id in &batch.card_ids {
                if let Some(card) = ranked.iter_mut().find(|card| card.card_id == *card_id) {
                    card.batch_group_id = Some(batch.batch_group_id.clone());
                }
            }
        }

        AttentionInbox {
            cards: ranked,
            batches,
        }
    }

    /// Score one card as of `now_ms` (e.g. before emitting `AttentionCardCreated` over SSE).
    pub fn score_card(
        &self,
        card: AttentionCard,
        graphs: &BTreeMap<String, TicketGraph>,
        now_ms: i64,
    ) -> AttentionCard {
        self.rescore(card, graphs, now_ms)
    }

    /// One card with its factors, score and Quick Batch group recomputed.
    fn rescore(
        &self,
        mut card: AttentionCard,
        graphs: &BTreeMap<String, TicketGraph>,
        now_ms: i64,
    ) -> AttentionCard {
        let wait_age_ms = now_ms.saturating_sub(card.created_at_ms).max(0) as u64;
        card.priority.downstream_blocked_count = downstream_blocked(&card, graphs);
        card.priority.wait_age_ms = wait_age_ms;
        card.priority_score = self.weights.score(&card.priority, wait_age_ms);
        card
    }
}

/// How many tickets `card` transitively blocks.
///
/// A ticket-scoped card unblocks its transitive dependents. A `Stage2SpecGate` gates the whole DAG,
/// so it is worth every ticket in it — the module spec scopes the count to "any ticket or Stage 2
/// gate", which is exactly these two shapes. Anything else ticket-less (a `Stage4SignOff`, a
/// `DegradedRecovery`) blocks no ticket and keeps the count the stage that opened it computed, so a
/// sign-off never advertises unlock leverage it does not have.
fn downstream_blocked(card: &AttentionCard, graphs: &BTreeMap<String, TicketGraph>) -> u32 {
    let Some(brief_id) = card.brief_id.as_deref() else {
        return card.priority.downstream_blocked_count;
    };
    let Some(graph) = graphs.get(brief_id).filter(|graph| !graph.is_empty()) else {
        return card.priority.downstream_blocked_count;
    };
    match card.ticket_id.as_deref() {
        Some(ticket_id) => graph.transitive_downstream(ticket_id),
        None if card.kind == AttentionKind::Stage2SpecGate => graph.len() as u32,
        None => card.priority.downstream_blocked_count,
    }
}

/// Pure predicate for cards eligible for notice-only Quick Batch grouping (`ADR-0025`).
///
/// Only `UnmanagedNotification` and read-only `UnmanagedInteractiveIdle` (without
/// `CARD_OPTION_REPLY_UNMANAGED_PI`) carrying `CARD_OPTION_DISMISS_NOTICE` are batchable.
fn is_notice_only(card: &AttentionCard) -> bool {
    card.options
        .iter()
        .any(|option| option.option_id == CARD_OPTION_DISMISS_NOTICE)
        && (card.kind == AttentionKind::UnmanagedNotification
            || (card.kind == AttentionKind::UnmanagedInteractiveIdle
                && !card
                    .options
                    .iter()
                    .any(|option| option.option_id == CARD_OPTION_REPLY_UNMANAGED_PI)))
}

/// Group the ranked cards into Quick Batches and stamp each member's `batch_group_id`.
///
/// `cards` is in inbox order, so a batch's `card_ids` are too.
fn quick_batches(cards: &[AttentionCard], batchable: BatchFilter) -> Vec<QuickBatch> {
    let mut groups: BTreeMap<String, QuickBatch> = BTreeMap::new();

    for card in cards {
        if card.tier != AttentionTier::TierOne
            || card.options.is_empty()
            || !is_notice_only(card)
            || !batchable(card)
        {
            continue;
        }
        let group_id = batch_group_id(card);
        groups
            .entry(group_id.clone())
            .or_insert_with(|| QuickBatch {
                batch_group_id: group_id,
                project_id: card.project_id.clone(),
                kind: card.kind,
                card_ids: Vec::new(),
            })
            .card_ids
            .push(card.card_id.clone());
    }

    groups
        .into_values()
        .filter(|batch| batch.card_ids.len() > 1)
        .collect()
}

/// The deterministic group id of `card`: the project, the kind and its ordered option list.
///
/// Two cards share a group exactly when one click would answer both, so the id is derived from the
/// three things that make that true — and from nothing else, so re-reading the inbox at a later
/// instant yields the same id.
fn batch_group_id(card: &AttentionCard) -> String {
    let options: Vec<&str> = card
        .options
        .iter()
        .map(|option| option.option_id.as_str())
        .collect();
    let signature = format!(
        "{}\u{1f}{:?}\u{1f}{}",
        card.project_id,
        card.kind,
        options.join("\u{1f}")
    );
    let digest = sha256_hex(&signature);
    format!("batch_{}", &digest[..BATCH_GROUP_DIGEST_CHARS])
}

/// The dependency graph of one frozen `TicketDAGDraft`, indexed both ways.
///
/// Built from a brief's ticket projection as `(ticket_id, depends_on)` pairs (stored rows or
/// `spec_snapshot` + implement-flow ledger). Everything else — transitive dependents,
/// dispatchability — is derived from those two directions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TicketGraph {
    /// `depends_on` of every ticket, direct edges only.
    deps: BTreeMap<String, BTreeSet<String>>,
    /// Reverse edges: who waits on each ticket.
    dependents: BTreeMap<String, BTreeSet<String>>,
}

impl TicketGraph {
    /// Build the graph from `(ticket_id, depends_on)` pairs.
    ///
    /// A dependency nobody declares is kept as an edge: the DAG validator rejects such drafts
    /// before they are frozen, so the only way to see one here is a hand-edited database, and
    /// silently dropping it would make a ticket dispatchable that is not.
    pub fn from_dependencies<I>(tickets: I) -> Self
    where
        I: IntoIterator<Item = (String, Vec<String>)>,
    {
        let mut graph = Self::default();
        for (ticket_id, depends_on) in tickets {
            graph.dependents.entry(ticket_id.clone()).or_default();
            for dependency in depends_on {
                graph
                    .deps
                    .entry(ticket_id.clone())
                    .or_default()
                    .insert(dependency.clone());
                graph
                    .dependents
                    .entry(dependency)
                    .or_default()
                    .insert(ticket_id.clone());
            }
        }
        graph
    }

    /// How many tickets the graph holds.
    pub fn len(&self) -> usize {
        self.dependents.len()
    }

    /// Whether the graph holds no ticket at all.
    pub fn is_empty(&self) -> bool {
        self.dependents.is_empty()
    }

    /// How many distinct tickets wait on `ticket_id`, directly or transitively.
    pub fn transitive_downstream(&self, ticket_id: &str) -> u32 {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut pending: Vec<&str> = Vec::new();
        if let Some(direct) = self.dependents.get(ticket_id) {
            pending.extend(direct.iter().map(String::as_str));
        }

        while let Some(node) = pending.pop() {
            if seen.insert(node) {
                if let Some(next) = self.dependents.get(node) {
                    pending.extend(next.iter().map(String::as_str));
                }
            }
        }

        seen.len() as u32
    }

    /// The `Pending` tickets whose every dependency is `Succeeded`, in ticket-id order.
    ///
    /// This is the topological unlock: it is a pure function of the graph and the statuses, so two
    /// `TicketSucceeded` events racing on the same downstream ticket compute the same answer and
    /// the `Pending → Ready` compare-and-set picks the winner.
    pub fn dispatchable(&self, statuses: &BTreeMap<String, TicketStatus>) -> Vec<String> {
        self.dependents
            .keys()
            .filter(|ticket_id| {
                statuses.get(*ticket_id) == Some(&TicketStatus::Pending)
                    && self
                        .deps
                        .get(*ticket_id)
                        .map(|deps| {
                            deps.iter()
                                .all(|dep| statuses.get(dep) == Some(&TicketStatus::Succeeded))
                        })
                        // A root ticket has no dependency, and `None` means none: vacuously ready.
                        .unwrap_or(true)
            })
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    //! Ranking and DAG-algebra tests, all pure: no database, no clock, no HTTP.
    //!
    //! The inbox is observable through `GET /api/v1/attention-inbox` (see `web_api::tests`); what is
    //! tested *here* is the arithmetic and the topology, so a failure points at the formula or the
    //! graph rather than at a handler.

    use super::*;
    use panel_protocol::domain::AttentionOption;

    fn option(option_id: &str) -> AttentionOption {
        AttentionOption {
            option_id: option_id.to_string(),
            label: option_id.to_string(),
            description: String::new(),
        }
    }

    fn card(card_id: &str, brief_id: &str, factors: AttentionPriorityFactors) -> AttentionCard {
        AttentionCard {
            integration_head_commit_sha: None,
            card_id: card_id.to_string(),
            answer_to: None,
            tier2_approval: None,
            project_id: "project-1".to_string(),
            brief_id: Some(brief_id.to_string()),
            proposal_round: None,
            ticket_id: None,
            session_id: None,
            agent_kind: None,
            session_cwd: None,
            session_label: None,
            kind: AttentionKind::Stage3BlockedQuestion,
            tier: AttentionTier::TierOne,
            status: AttentionStatus::Open,
            title: card_id.to_string(),
            question: "approve?".to_string(),
            options: vec![option("yes"), option("no")],
            priority: factors,
            priority_score: 0.0,
            batch_group_id: None,
            created_at_ms: 0,
            resolved_at_ms: None,
        }
    }

    /// The card ids of `inbox`, in ranked order.
    fn ids(inbox: &AttentionInbox) -> Vec<String> {
        inbox
            .cards
            .iter()
            .map(|card| card.card_id.clone())
            .collect()
    }

    fn factors(downstream_blocked_count: u32, stage_weight: f32) -> AttentionPriorityFactors {
        AttentionPriorityFactors {
            downstream_blocked_count,
            stage_weight,
            quick_win_speed: 0.5,
            business_priority: 0.0,
            wait_age_ms: 0,
        }
    }

    /// The diamond DAG T1 -> (T2, T3) -> T4 the whole ticket is written against.
    fn diamond() -> TicketGraph {
        TicketGraph::from_dependencies([
            ("T1".to_string(), vec![]),
            ("T2".to_string(), vec!["T1".to_string()]),
            ("T3".to_string(), vec!["T1".to_string()]),
            ("T4".to_string(), vec!["T2".to_string(), "T3".to_string()]),
        ])
    }

    fn statuses(pairs: &[(&str, TicketStatus)]) -> BTreeMap<String, TicketStatus> {
        pairs
            .iter()
            .map(|(ticket_id, status)| (ticket_id.to_string(), *status))
            .collect()
    }

    // -- the ROI formula ---------------------------------------------------

    #[test]
    fn score_grows_with_every_term_of_the_formula() {
        let weights = RankerWeights::default();
        let base = factors(0, 0.0);
        let basescore = weights.score(&base, 0);

        let mut more_blocked = base.clone();
        more_blocked.downstream_blocked_count = 1;
        let mut heavier_stage = base.clone();
        heavier_stage.stage_weight = 1.0;
        let mut faster = base.clone();
        faster.quick_win_speed = 1.0;
        let mut business = base.clone();
        business.business_priority = 1.0;

        for (label, bumped) in [
            ("downstream", more_blocked),
            ("stage", heavier_stage),
            ("quick win", faster),
            ("business", business),
        ] {
            assert!(
                weights.score(&bumped, 0) > basescore,
                "a larger {label} factor must raise the score"
            );
        }
        assert!(
            weights.score(&base, 60_000) > basescore,
            "a card that waited a minute must gain on an identical fresh one"
        );
    }

    #[test]
    fn one_blocked_ticket_outweighs_the_heaviest_stage() {
        let weights = RankerWeights::default();
        let one_ticket = weights.score(&factors(1, 0.0), 0);
        let heaviest_stage = weights.score(&factors(0, 3.0), 0);

        assert!(
            one_ticket > heaviest_stage,
            "unlock leverage must dominate the stage a card belongs to"
        );
    }

    #[test]
    fn the_age_term_saturates_at_the_cap() {
        let weights = RankerWeights::default();
        let base = factors(0, 0.0);
        let ten_minutes = weights.score(&base, 10 * 60_000);
        let capped = weights.score(&base, 1_000 * 60_000);
        let later = weights.score(&base, 10_000 * 60_000);

        assert!(ten_minutes > weights.score(&base, 0));
        assert_eq!(
            capped, later,
            "waiting longer than the cap must not keep raising the score"
        );
        assert!(
            capped - weights.score(&base, 0) <= weights.age_cap + f64::EPSILON,
            "the age term never exceeds W_age_max"
        );
    }

    /// Ranking is order-independent: the same cards handed over in any order rank identically.
    ///
    /// This is what makes the inbox reproducible for `panel-web` and for two Hub processes at once;
    /// the scores are compared bit for bit, so a hidden `HashMap` iteration order or a floating-point
    /// summation that depended on arrival order would fail here.
    #[test]
    fn the_inbox_does_not_depend_on_the_order_the_cards_arrive_in() {
        let ranker = AttentionRanker::default();
        let mut graphs = BTreeMap::new();
        graphs.insert("brief-diamond".to_string(), diamond());

        let cards = vec![
            card("leveraged", "brief-diamond", factors(3, 1.5)),
            card("aged", "brief-unknown", factors(0, 1.5)),
            card("staged", "brief-diamond", factors(1, 3.0)),
        ];
        let forward = ranker.rank(cards.clone(), &graphs, 90_000);
        let reversed = ranker.rank(cards.into_iter().rev().collect::<Vec<_>>(), &graphs, 90_000);

        assert_eq!(ids(&forward), ids(&reversed));
        let left: Vec<u64> = forward
            .cards
            .iter()
            .map(|card| card.priority_score.to_bits())
            .collect();
        let right: Vec<u64> = reversed
            .cards
            .iter()
            .map(|card| card.priority_score.to_bits())
            .collect();
        assert_eq!(left, right, "the scores are bit-identical");
    }

    // -- inbox ordering ----------------------------------------------------

    #[test]
    fn the_inbox_orders_by_unlock_leverage_first() {
        let ranker = AttentionRanker::default();
        let inbox = ranker.rank(
            vec![
                card("low", "brief-1", factors(0, 2.0)),
                card("high", "brief-1", factors(5, 2.0)),
                card("mid", "brief-1", factors(1, 2.0)),
            ],
            &BTreeMap::new(),
            0,
        );

        assert_eq!(ids(&inbox), vec!["high", "mid", "low"]);
        assert!(
            inbox.cards[0].priority_score > inbox.cards[1].priority_score
                && inbox.cards[1].priority_score > inbox.cards[2].priority_score,
            "the scores must be strictly descending"
        );
    }

    #[test]
    fn the_score_breaks_equal_leverage_by_stage_then_by_wait_age() {
        let ranker = AttentionRanker::default();
        let mut staged = card("staged", "brief-1", factors(1, 3.0));
        staged.created_at_ms = 0;
        let mut waited = card("waited", "brief-1", factors(1, 1.0));
        waited.created_at_ms = 0;

        let inbox = ranker.rank(vec![staged, waited], &BTreeMap::new(), 0);
        assert_eq!(
            ids(&inbox),
            vec!["staged", "waited"],
            "equal leverage, so the heavier stage wins"
        );

        // Same stage and leverage, but one card has been open for an hour.
        let mut fresh = card("fresh", "brief-1", factors(1, 1.0));
        fresh.created_at_ms = 3_600_000;
        let mut old = card("old", "brief-1", factors(1, 1.0));
        old.created_at_ms = 0;
        let inbox = ranker.rank(vec![fresh, old], &BTreeMap::new(), 3_600_000);
        assert_eq!(
            ids(&inbox),
            vec!["old", "fresh"],
            "the card that waited an hour outranks the identical fresh one"
        );
        assert_eq!(
            inbox.cards[0].priority.wait_age_ms, 3_600_000,
            "the recomputed wait age is exposed on the card"
        );
    }

    #[test]
    fn only_open_cards_enter_the_inbox() {
        let ranker = AttentionRanker::default();
        let mut resolved = card("resolved", "brief-1", factors(9, 2.0));
        resolved.status = AttentionStatus::Resolved;
        let mut superseded = card("superseded", "brief-1", factors(9, 2.0));
        superseded.status = AttentionStatus::Superseded;

        let inbox = ranker.rank(
            vec![
                resolved,
                superseded,
                card("open", "brief-1", factors(0, 0.0)),
            ],
            &BTreeMap::new(),
            0,
        );

        assert_eq!(ids(&inbox), vec!["open"]);
    }

    #[test]
    fn a_brief_scoped_card_is_worth_the_whole_dag_and_a_ticket_card_only_its_dependents() {
        let ranker = AttentionRanker::default();
        let mut graphs = BTreeMap::new();
        graphs.insert("brief-diamond".to_string(), diamond());

        let mut gate = card("gate", "brief-diamond", factors(0, 2.0));
        gate.kind = AttentionKind::Stage2SpecGate;
        let mut first = card("T1", "brief-diamond", factors(0, 1.5));
        first.ticket_id = Some("T1".to_string());
        let mut last = card("T4", "brief-diamond", factors(0, 1.5));
        last.ticket_id = Some("T4".to_string());
        let unknown_brief = card("other", "brief-unknown", factors(2, 1.5));

        let inbox = ranker.rank(vec![gate, first, last, unknown_brief], &graphs, 0);
        let blocked = |card_id: &str| {
            inbox
                .cards
                .iter()
                .find(|card| card.card_id == card_id)
                .expect("the card is in the inbox")
                .priority
                .downstream_blocked_count
        };

        assert_eq!(blocked("gate"), 4, "a spec gate blocks every ticket");
        assert_eq!(blocked("T1"), 3, "T2, T3 and T4 wait on T1");
        assert_eq!(blocked("T4"), 0, "nothing waits on the sink");
        assert_eq!(
            blocked("other"),
            2,
            "without a graph the stage's own count stands"
        );
        assert_eq!(
            inbox.cards[0].card_id, "gate",
            "the gate outranks every ticket card"
        );
    }

    #[test]
    fn a_stage4_sign_off_blocks_no_ticket_even_when_the_dag_is_frozen() {
        let ranker = AttentionRanker::default();
        let mut graphs = BTreeMap::new();
        graphs.insert("brief-diamond".to_string(), diamond());
        let mut sign_off = card("sign-off", "brief-diamond", factors(0, 3.0));
        sign_off.kind = AttentionKind::Stage4SignOff;
        sign_off.tier = AttentionTier::TierTwo;

        let inbox = ranker.rank(vec![sign_off], &graphs, 0);

        assert_eq!(
            inbox.cards[0].priority.downstream_blocked_count, 0,
            "a sign-off blocks nothing, so it must not inherit the graph's size"
        );
    }

    #[test]
    fn a_batch_filter_keeps_engine_owned_decisions_out_of_quick_batches() {
        let mut a = card("notice-a", "brief-1", factors(0, 1.0));
        a.kind = AttentionKind::UnmanagedNotification;
        a.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        let mut b = card("notice-b", "brief-1", factors(0, 1.0));
        b.kind = AttentionKind::UnmanagedNotification;
        b.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        let cards = vec![a, b];

        let open = AttentionRanker::default().rank(cards.clone(), &BTreeMap::new(), 0);
        assert_eq!(
            open.batches.len(),
            1,
            "homogeneous notices batch by default"
        );

        let filtered = AttentionRanker::default()
            .with_batch_filter(|_| false)
            .rank(cards, &BTreeMap::new(), 0);
        assert!(
            filtered.batches.is_empty(),
            "a filter excludes every card it rejects from every group"
        );
        assert!(filtered
            .cards
            .iter()
            .all(|card| card.batch_group_id.is_none()));
    }

    // -- Quick Batch -------------------------------------------------------

    #[test]
    fn homogeneous_tier_one_notices_share_a_batch_group_and_non_notices_never_do() {
        let ranker = AttentionRanker::default();
        let mut second = card("notice-b", "brief-1", factors(0, 1.0));
        second.kind = AttentionKind::UnmanagedNotification;
        second.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        second.created_at_ms = 20;
        let mut first = card("notice-a", "brief-1", factors(0, 1.0));
        first.kind = AttentionKind::UnmanagedNotification;
        first.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        first.created_at_ms = 10;

        // Two read-only idle notices (no reply_unmanaged_pi) also batch.
        let mut idle_a = card("idle-a", "brief-1", factors(0, 1.0));
        idle_a.kind = AttentionKind::UnmanagedInteractiveIdle;
        idle_a.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        let mut idle_b = card("idle-b", "brief-1", factors(0, 1.0));
        idle_b.kind = AttentionKind::UnmanagedInteractiveIdle;
        idle_b.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];

        // pi idle cards with reply_unmanaged_pi must NOT batch.
        let mut pi_a = card("pi-a", "brief-1", factors(0, 1.0));
        pi_a.kind = AttentionKind::UnmanagedInteractiveIdle;
        pi_a.options = vec![
            option(CARD_OPTION_REPLY_UNMANAGED_PI),
            option(CARD_OPTION_DISMISS_NOTICE),
        ];
        let mut pi_b = card("pi-b", "brief-1", factors(0, 1.0));
        pi_b.kind = AttentionKind::UnmanagedInteractiveIdle;
        pi_b.options = vec![
            option(CARD_OPTION_REPLY_UNMANAGED_PI),
            option(CARD_OPTION_DISMISS_NOTICE),
        ];

        // Questions and alerts must NOT batch even when homogeneous.
        let q_a = card("q-a", "brief-1", factors(1, 1.5));
        let q_b = card("q-b", "brief-1", factors(1, 1.5));
        let mut alert_a = card("alert-a", "brief-1", factors(0, 1.5));
        alert_a.kind = AttentionKind::UnmanagedLongTool;
        let mut alert_b = card("alert-b", "brief-1", factors(0, 1.5));
        alert_b.kind = AttentionKind::UnmanagedLongTool;

        let inbox = ranker.rank(
            vec![
                second, first, idle_a, idle_b, pi_a, pi_b, q_a, q_b, alert_a, alert_b,
            ],
            &BTreeMap::new(),
            0,
        );

        assert_eq!(
            inbox.batches.len(),
            2,
            "only notification & read-only idle batch"
        );
        let notif_batch = inbox
            .batches
            .iter()
            .find(|b| b.kind == AttentionKind::UnmanagedNotification)
            .expect("notification batch");
        assert_eq!(notif_batch.card_ids, vec!["notice-a", "notice-b"]);
        assert!(notif_batch.batch_group_id.starts_with("batch_"));

        let idle_batch = inbox
            .batches
            .iter()
            .find(|b| b.kind == AttentionKind::UnmanagedInteractiveIdle)
            .expect("read-only idle batch");
        assert_eq!(idle_batch.card_ids, vec!["idle-a", "idle-b"]);

        for excluded in ["pi-a", "pi-b", "q-a", "q-b", "alert-a", "alert-b"] {
            let c = inbox
                .cards
                .iter()
                .find(|c| c.card_id == excluded)
                .expect(excluded);
            assert!(
                c.batch_group_id.is_none(),
                "{excluded} must never be assigned a batch_group_id"
            );
        }
    }

    #[test]
    fn a_lone_tier_one_card_a_tier_two_card_and_a_different_option_set_are_not_batched() {
        let ranker = AttentionRanker::default();

        let mut tier_two = card("gate", "brief-1", factors(4, 2.0));
        tier_two.kind = AttentionKind::Stage3BlockedQuestion;
        tier_two.tier = AttentionTier::TierTwo;
        let mut enum_card = card("enum", "brief-1", factors(1, 1.5));
        enum_card.options = vec![option("reuse"), option("extract")];

        let inbox = ranker.rank(
            vec![
                // Two Tier 2 cards of the same shape: still never batched.
                tier_two.clone(),
                AttentionCard {
                    integration_head_commit_sha: None,
                    card_id: "gate-2".to_string(),
                    answer_to: None,
                    tier2_approval: None,
                    ..tier_two
                },
                // One binary card on its own: no group even though the shape is common.
                card("lone", "brief-1", factors(0, 1.5)),
                // A different option list breaks homogeneity.
                enum_card,
            ],
            &BTreeMap::new(),
            0,
        );

        assert!(inbox.batches.is_empty(), "nothing here is homogeneous");
        assert!(inbox.cards.iter().all(|card| card.batch_group_id.is_none()));
    }

    #[test]
    fn a_batch_group_id_is_stable_across_reads_and_scoped_to_its_project() {
        let ranker = AttentionRanker::default();
        let mut one = card("one", "brief-1", factors(0, 1.0));
        one.kind = AttentionKind::UnmanagedNotification;
        one.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        let mut two = card("two", "brief-1", factors(0, 1.0));
        two.kind = AttentionKind::UnmanagedNotification;
        two.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        let first = ranker.rank(vec![one.clone(), two.clone()], &BTreeMap::new(), 0);
        let later = ranker.rank(vec![one.clone(), two], &BTreeMap::new(), 60_000);
        assert_eq!(
            first.batches[0].batch_group_id, later.batches[0].batch_group_id,
            "the group id does not depend on when the inbox is read"
        );

        let mut other_project = card("three", "brief-1", factors(0, 1.0));
        other_project.kind = AttentionKind::UnmanagedNotification;
        other_project.options = vec![option(CARD_OPTION_DISMISS_NOTICE)];
        other_project.project_id = "project-2".to_string();
        let split = ranker.rank(vec![one, other_project], &BTreeMap::new(), 0);
        assert!(
            split.batches.is_empty(),
            "cards of different projects never share a batch"
        );
    }

    // -- the DAG algebra ---------------------------------------------------

    #[test]
    fn transitive_downstream_counts_every_blocked_ticket() {
        let graph = diamond();

        assert_eq!(graph.len(), 4);
        assert_eq!(graph.transitive_downstream("T1"), 3);
        assert_eq!(graph.transitive_downstream("T2"), 1);
        assert_eq!(graph.transitive_downstream("T3"), 1);
        assert_eq!(graph.transitive_downstream("T4"), 0);
        assert_eq!(
            graph.transitive_downstream("missing"),
            0,
            "an unknown ticket blocks nothing"
        );
    }

    #[test]
    fn transitive_downstream_does_not_double_count_a_diamond_sink() {
        // T1 feeds both T2 and T3, which both feed T4: T4 is one ticket, not two.
        let graph = diamond();
        assert_eq!(graph.transitive_downstream("T1"), 3);
    }

    #[test]
    fn dispatchable_tickets_unlock_one_topological_level_at_a_time() {
        let graph = diamond();
        let pending = TicketStatus::Pending;
        let succeeded = TicketStatus::Succeeded;

        assert_eq!(
            graph.dispatchable(&statuses(&[
                ("T1", pending),
                ("T2", pending),
                ("T3", pending),
                ("T4", pending),
            ])),
            vec!["T1".to_string()],
            "only the root is dispatchable before anything lands"
        );
        assert_eq!(
            graph.dispatchable(&statuses(&[
                ("T1", succeeded),
                ("T2", pending),
                ("T3", pending),
                ("T4", pending),
            ])),
            vec!["T2".to_string(), "T3".to_string()],
            "both arms of the diamond unlock together"
        );
        assert_eq!(
            graph.dispatchable(&statuses(&[
                ("T1", succeeded),
                ("T2", succeeded),
                ("T3", pending),
                ("T4", pending),
            ])),
            vec!["T3".to_string()],
            "the sink still waits for the second arm"
        );
        assert_eq!(
            graph.dispatchable(&statuses(&[
                ("T1", succeeded),
                ("T2", succeeded),
                ("T3", succeeded),
                ("T4", pending),
            ])),
            vec!["T4".to_string()],
            "both arms landed, so the sink unlocks"
        );
    }

    #[test]
    fn a_ticket_that_is_not_pending_is_never_dispatchable_and_a_failed_dependency_blocks() {
        let graph = diamond();
        let ready = TicketStatus::Ready;
        let succeeded = TicketStatus::Succeeded;
        let failed = TicketStatus::Failed;
        let pending = TicketStatus::Pending;

        assert!(
            !graph
                .dispatchable(&statuses(&[
                    ("T1", succeeded),
                    ("T2", ready),
                    ("T3", pending),
                    ("T4", pending),
                ]))
                .contains(&"T2".to_string()),
            "a ticket that is already dispatched is not dispatchable again"
        );
        assert_eq!(
            graph.dispatchable(&statuses(&[
                ("T1", failed),
                ("T2", pending),
                ("T3", pending),
                ("T4", pending),
            ])),
            Vec::<String>::new(),
            "a failed dependency never unlocks its dependents"
        );
    }

    #[test]
    fn an_empty_graph_has_no_tickets_and_unlocks_nothing() {
        let graph = TicketGraph::from_dependencies(Vec::<(String, Vec<String>)>::new());

        assert!(graph.is_empty());
        assert_eq!(graph.len(), 0);
        assert_eq!(graph.dispatchable(&BTreeMap::new()), Vec::<String>::new());
    }
}
