//! The Stage 1 → Stage 2 workflow engine: brief freezing, the blind dual-proposal round, the
//! `FailedDegraded` recovery path, and `round + 1` re-exploration.
//!
//! See `docs/specs/stage2-dual-proposal.md` §1 (the end-to-end state machine) and
//! `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" → `workflow_engine`.
//!
//! # One writer per transition
//!
//! `panel_protocol::state::Stage2SubState::can_transition_to` is the only transition matrix this
//! module consults; a transition the matrix does not enumerate is rejected with
//! [`HubError::Stage2`] before any row is touched. Every write is then a compare-and-set on
//! `(stage2_substate, active_round)` ([`crate::db::Db::transition_brief_stage2`]), because a Stage 2
//! round has three independent drivers — a Worker event, the `solution-mcp` poller, and a Commander
//! decision card. The first driver wins; every later one is a no-op, so a re-delivered event or a
//! duplicated poll can never advance a round twice.
//!
//! # The round at a glance
//!
//! ```text
//! freeze_brief         Discuss -> Specify,        WorkerExploring  (round 1) + DispatchExplore
//! explore completed    WorkerExploring -> McpSolving (fast_track = false)
//!                        -> BlindMcpClient::submit_blind_solution(&brief, &repo_facts)
//! mcp succeeded        McpSolving -> WorkerComparing                        + DispatchCompare
//! mcp failed/timed out McpSolving -> FailedDegraded  + DegradedRecovery card
//! report validated     WorkerComparing -> WaitDecision + Stage2SpecGate card
//! Reject & Re-Explore  WaitDecision -> WorkerExploring (round + 1) + DispatchExplore, card Superseded
//! Refine MCP Solution  WaitDecision -> McpSolving      (round + 1) + refine_solution, card Superseded
//! Retry MCP            FailedDegraded -> McpSolving                     + a fresh external job
//! Degrade to DAG       FailedDegraded -> WorkerComparing                + DispatchCompare (no mcp)
//! ```
//!
//! # Who drives the external job
//!
//! A `solution-mcp` job can take minutes, so no Worker upload waits for one. The engine reports
//! what it left pending in a [`Stage2Step`], and the Hub runtime hands that step to
//! [`WorkflowEngine::spawn_driver`], which awaits the job in the background and applies the result
//! through the same [`WorkflowEngine::finish_blind_solution`] a test calls synchronously.
//!
//! # Blindness
//!
//! The engine hands `solution-mcp` exactly the two artifacts Stage 2.2 allows — the
//! `RequirementBrief` and the `SanitizedRepoFacts` — by calling
//! [`BlindMcpClient::submit_blind_solution`], whose signature has no other input. The Worker's own
//! proposal is persisted for Stage 2.3 and never crosses that boundary.
//!
//! # Where the SQL lives
//!
//! Not here. Every statement is a typed method on [`crate::db::Db`] (`insert_brief`,
//! `transition_brief_stage2`, `record_stage2_explore`, `insert_attention_card`, …), so this module
//! owns the state machine and `db` keeps its role as the only module that speaks SQL.

use std::sync::Arc;

use panel_protocol::domain::{
    AttentionCard, AttentionKind, AttentionOption, AttentionPriorityFactors, AttentionResolution,
    AttentionStatus, AttentionTier, ComparisonReport, ProposalBody, RepoBaselineFacts,
    RequirementBrief,
};
use panel_protocol::state::{Stage2SubState, WorkflowStage};
use panel_protocol::wire::{
    DispatchCompareCommand, DispatchExploreCommand, HubCommand, HubCommandEnvelope,
    Stage2CompareCompletedEvent, Stage2ExploreCompletedEvent, WorkerEvent,
};

use crate::db::{BriefRow, Db, Stage2RoundRow};
use crate::mcp_client::{BlindMcpClient, McpJobTicket};
use crate::worker_gateway::WorkerGateway;
use crate::{now_ms, random_hex, HubError};

/// Card option: approve the decision package and freeze the spec (owned by `M2-T4`).
pub const CARD_OPTION_APPROVE_AND_FREEZE: &str = "approve_and_freeze";
/// Card option: send the round back for a fresh exploration (`round + 1`).
pub const CARD_OPTION_REJECT_AND_RE_EXPLORE: &str = "reject_and_re_explore";
/// Card option: keep the Worker's proposal and refresh only the blind external one (`round + 1`).
pub const CARD_OPTION_REFINE_MCP_SOLUTION: &str = "refine_mcp_solution";
/// Card option: retry `McpSolving`, keeping the round.
pub const CARD_OPTION_RETRY_MCP: &str = "retry_mcp";
/// Card option: drop the blind proposal and let the Worker synthesize from its own proposal.
pub const CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL: &str = "degrade_to_single_proposal";

/// The Stage 2 decisions this engine accepts from an `AttentionCard` resolution.
///
/// `Approve & Freeze Spec` is deliberately absent: freezing the spec instantiates the Stage 3
/// ticket graph and belongs to the Stage 3 scheduler (`M2-T4`), so this engine reports it as
/// [`HubError::DecisionNotOwned`] rather than half-implementing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage2Decision {
    /// `round + 1` with a fresh read-only exploration.
    RejectAndReExplore,
    /// `round + 1` that re-runs only the blind external proposal.
    RefineMcpSolution,
    /// Re-submit the same round to `solution-mcp`.
    RetryMcp,
    /// Abandon the blind proposal; compare with the Worker's proposal alone.
    DegradeToSingleProposal,
}

impl Stage2Decision {
    /// The card `option_id` that triggers this decision.
    pub const fn option_id(self) -> &'static str {
        match self {
            Stage2Decision::RejectAndReExplore => CARD_OPTION_REJECT_AND_RE_EXPLORE,
            Stage2Decision::RefineMcpSolution => CARD_OPTION_REFINE_MCP_SOLUTION,
            Stage2Decision::RetryMcp => CARD_OPTION_RETRY_MCP,
            Stage2Decision::DegradeToSingleProposal => CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
        }
    }

    /// The decision `option_id` names, if this engine owns it.
    pub fn from_option_id(option_id: &str) -> Option<Self> {
        match option_id {
            CARD_OPTION_REJECT_AND_RE_EXPLORE => Some(Stage2Decision::RejectAndReExplore),
            CARD_OPTION_REFINE_MCP_SOLUTION => Some(Stage2Decision::RefineMcpSolution),
            CARD_OPTION_RETRY_MCP => Some(Stage2Decision::RetryMcp),
            CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL => Some(Stage2Decision::DegradeToSingleProposal),
            _ => None,
        }
    }
}

/// What an engine step leaves pending for the runtime to drive.
///
/// Only Stage 2.2 is asynchronous: everything else has already happened when the step is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2Step {
    /// Nothing is left in flight.
    Idle,
    /// A `solution-mcp` job is queued; hand it to [`WorkflowEngine::spawn_driver`] (or await
    /// [`WorkflowEngine::finish_blind_solution`] directly) to finish the round.
    AwaitingBlindSolution {
        /// The requirement being solved.
        brief_id: String,
        /// The 1-based round the job belongs to.
        proposal_round: u32,
        /// The queued job.
        ticket: McpJobTicket,
    },
}

impl Stage2Step {
    /// Whether the step owes work to a `solution-mcp` job.
    pub fn is_idle(&self) -> bool {
        matches!(self, Stage2Step::Idle)
    }
}

/// The outcome of one engine step: what it decided, the card it opened, and the work it left
/// pending.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage2Reply {
    /// The Stage 2 decision the step applied, when a card resolution caused it.
    pub decision: Option<Stage2Decision>,
    /// The `AttentionCard` this step opened, when it opened one — a `Stage2SpecGate` after a
    /// validated report, or a `DegradedRecovery` card when the external call degraded.
    pub card: Option<AttentionCard>,
    /// The external job still in flight.
    pub step: Stage2Step,
}

impl Stage2Reply {
    /// A step that opened no card and left nothing pending.
    pub fn idle() -> Self {
        Self {
            decision: None,
            card: None,
            step: Stage2Step::Idle,
        }
    }

    /// A step that opened `card` and left nothing pending.
    pub fn with_card(card: AttentionCard) -> Self {
        Self {
            decision: None,
            card: Some(card),
            step: Stage2Step::Idle,
        }
    }

    /// A step that left an external job in flight.
    pub fn awaiting(step: Stage2Step) -> Self {
        Self {
            decision: None,
            card: None,
            step,
        }
    }
}

/// The Stage 1 → Stage 2 orchestration engine.
///
/// Holds the database, the Worker gateway (so a directive reaches a suspended long poll in
/// milliseconds) and the [`BlindMcpClient`]. It is cheap to clone — one `Arc` per dependency — so
/// the background `solution-mcp` driver can own its own handle.
#[derive(Debug, Clone)]
pub struct WorkflowEngine {
    db: Db,
    gateway: Arc<WorkerGateway>,
    mcp: Arc<BlindMcpClient>,
}

impl WorkflowEngine {
    /// Build an engine over `db`, delivering directives through `gateway` and solving blind
    /// proposals through `mcp`.
    pub fn new(db: Db, gateway: Arc<WorkerGateway>, mcp: BlindMcpClient) -> Self {
        Self {
            db,
            gateway,
            mcp: Arc::new(mcp),
        }
    }

    /// The storage handle, for callers that need to read Stage 2 rows directly.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Bind a repository to a Worker and return its generated `project_id`.
    ///
    /// A project is created when the Worker reports the repository as bound, before any
    /// `RequirementBrief` exists; the Stage 1 baseline arrives later through
    /// [`Self::record_repo_baseline`].
    pub async fn register_project(&self, name: &str, worker_id: &str) -> Result<String, HubError> {
        Ok(self.db.insert_project(name, worker_id).await?)
    }

    /// Store a `RepoBaselineFacts` upload against the project's `baseline_commit_sha`.
    ///
    /// # Errors
    ///
    /// [`HubError::UnknownProject`] when no project is bound under `facts.project_id`: a baseline
    /// scan for an unknown repository is a Worker bug, not a reason to invent a project.
    pub async fn record_repo_baseline(&self, facts: &RepoBaselineFacts) -> Result<(), HubError> {
        if self
            .db
            .record_project_baseline(&facts.project_id, facts)
            .await?
        {
            return Ok(());
        }
        Err(HubError::UnknownProject(facts.project_id.clone()))
    }

    /// Freeze a Stage 1 `RequirementBrief` and open Stage 2 at `active_round = 1`.
    ///
    /// The brief goes straight to [`Stage2SubState::WorkerExploring`] — the matrix's entry state —
    /// the project advances `Discuss → Specify` (decision D1: one step at a time), and
    /// `HubCommand::DispatchExplore` is appended to the project Worker's `outbox_commands`.
    ///
    /// # Errors
    ///
    /// [`HubError::UnboundProject`] when the project has no Worker to dispatch to,
    /// [`HubError::UnknownProject`] when the project does not exist, and [`HubError::Stage2`] when
    /// the project's stage cannot legally advance to `Specify`.
    pub async fn freeze_brief(
        &self,
        brief: &RequirementBrief,
        head_commit_sha: &str,
    ) -> Result<HubCommandEnvelope, HubError> {
        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        let worker_id = project
            .worker_id
            .clone()
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;

        // `Discuss -> Specify` is the only edge decision D1 allows out of Stage 1. A project that
        // already reached `Specify` is running another brief; freezing a second one must not
        // rewind or replay the macro stage, so only the initial advance is recorded.
        if project.current_stage == WorkflowStage::Discuss {
            project
                .current_stage
                .can_transition_to(WorkflowStage::Specify)?;
            self.db
                .set_project_stage(&brief.project_id, WorkflowStage::Specify)
                .await?;
        }

        self.db
            .insert_brief(brief, &Stage2SubState::WorkerExploring, 1)
            .await?;
        self.db
            .start_stage2_round(&brief.brief_id, 1, head_commit_sha)
            .await?;

        Ok(self
            .gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchExplore(DispatchExploreCommand {
                    brief: brief.clone(),
                    proposal_round: 1,
                    head_commit_sha: head_commit_sha.to_string(),
                }),
            )
            .await?)
    }

    /// Apply the Stage 2 side effects of one ingested Worker event.
    ///
    /// `worker_gateway` owns delivery and idempotency; this method owns *what the event means*.
    /// Events belonging to Stage 3/4 (`TicketSucceeded`, `AcceptanceBundleReady`, …) are handled by
    /// `M2-T4` and are ignored here rather than rejected, so the gateway can route one stream
    /// through both engines.
    ///
    /// # Errors
    ///
    /// [`HubError::UnknownBrief`] for an event naming no known brief, and
    /// [`HubError::Report`] / [`HubError::Stage2`] when a report violates the Stage 2 invariants or
    /// arrives in a sub-state the matrix does not allow.
    pub async fn apply_event(&self, event: &WorkerEvent) -> Result<Stage2Reply, HubError> {
        match event {
            WorkerEvent::BaselineScanned(event) => {
                self.record_repo_baseline(&event.facts).await?;
                Ok(Stage2Reply::idle())
            }
            WorkerEvent::Stage2ExploreCompleted(event) => {
                self.on_stage2_explore_completed(event).await
            }
            WorkerEvent::Stage2CompareCompleted(event) => {
                match self.on_stage2_compare_completed(event).await? {
                    Some(card) => Ok(Stage2Reply::with_card(card)),
                    // A re-delivered report opens no second gate.
                    None => Ok(Stage2Reply::idle()),
                }
            }
            _ => Ok(Stage2Reply::idle()),
        }
    }

    /// Stage 2.1 finished: record the facts and the Worker's proposal, then start (or skip) 2.2.
    ///
    /// In standard mode the brief moves `WorkerExploring → McpSolving` and
    /// [`BlindMcpClient::submit_blind_solution`] is called with the brief and the sanitized facts
    /// only. In `fast_track` mode the Worker synthesizes from its own proposal, so the engine
    /// dispatches `DispatchCompare` with no `mcp_proposal`; the brief stays in `WorkerExploring`
    /// until the report arrives, because the matrix deliberately has no
    /// `WorkerExploring → WorkerComparing` edge.
    pub async fn on_stage2_explore_completed(
        &self,
        event: &Stage2ExploreCompletedEvent,
    ) -> Result<Stage2Reply, HubError> {
        let Some(brief) = self
            .active_brief(&event.brief_id, event.proposal_round)
            .await?
        else {
            return Ok(Stage2Reply::idle());
        };
        if brief.stage2_substate != Stage2SubState::WorkerExploring {
            // A re-delivered event, or a round that already moved on.
            return Ok(Stage2Reply::idle());
        }

        self.db
            .record_stage2_explore(
                &brief.brief_id,
                event.proposal_round,
                None,
                &event.repo_facts,
                &event.worker_proposal,
            )
            .await?;

        if brief.fast_track {
            self.dispatch_compare(&brief, event.proposal_round, None)
                .await?;
            return Ok(Stage2Reply::idle());
        }

        if !self.advance(&brief, Stage2SubState::McpSolving).await? {
            return Ok(Stage2Reply::idle());
        }

        match self
            .mcp
            .submit_blind_solution(&brief.requirement, &event.repo_facts)
            .await
        {
            Ok(ticket) => {
                self.db
                    .record_mcp_task(&brief.brief_id, event.proposal_round, &ticket.task_id)
                    .await?;
                Ok(Stage2Reply::awaiting(Stage2Step::AwaitingBlindSolution {
                    brief_id: brief.brief_id,
                    proposal_round: event.proposal_round,
                    ticket,
                }))
            }
            Err(error) => {
                self.degrade(&brief.brief_id, event.proposal_round, &error)
                    .await
            }
        }
    }

    /// Wait for `ticket`'s `McpProposal` and finish Stage 2.2 for `(brief_id, round)`.
    ///
    /// Success moves the round `McpSolving → WorkerComparing` and enqueues
    /// `HubCommand::DispatchCompare` carrying both proposals; a timeout, a `failed` job, or an
    /// unreachable `solution-mcp` moves it `McpSolving → FailedDegraded` and opens the
    /// `DegradedRecovery` card.
    ///
    /// [`Self::spawn_driver`] runs exactly this call in the background for the Hub; tests await it
    /// directly. Both are safe: the compare-and-set makes the round advance exactly once.
    pub async fn finish_blind_solution(
        &self,
        brief_id: &str,
        round: u32,
        ticket: &McpJobTicket,
    ) -> Result<Stage2Reply, HubError> {
        let Some(brief) = self.db.brief(brief_id).await? else {
            return Ok(Stage2Reply::idle());
        };
        if brief.active_round != round || brief.stage2_substate != Stage2SubState::McpSolving {
            return Ok(Stage2Reply::idle());
        }

        let outcome = self.mcp.await_blind_solution(ticket).await;

        // The wait can be minutes long, so the round may have been superseded meanwhile.
        let Some(brief) = self.db.brief(brief_id).await? else {
            return Ok(Stage2Reply::idle());
        };
        if brief.active_round != round || brief.stage2_substate != Stage2SubState::McpSolving {
            return Ok(Stage2Reply::idle());
        }

        match outcome {
            Ok(mcp_proposal) => {
                self.db
                    .record_mcp_proposal(brief_id, round, &mcp_proposal)
                    .await?;
                if !self
                    .advance(&brief, Stage2SubState::WorkerComparing)
                    .await?
                {
                    return Ok(Stage2Reply::idle());
                }
                self.dispatch_compare(&brief, round, Some(mcp_proposal))
                    .await?;
                Ok(Stage2Reply::idle())
            }
            Err(error) => self.degrade(brief_id, round, &error).await,
        }
    }

    /// Drive a pending [`Stage2Step`] in the background, the way the Hub runtime does.
    ///
    /// The task's failure needs no log line: whatever went wrong is recorded on the brief as
    /// [`Stage2SubState::FailedDegraded`] plus the recovery card the Commander acts on.
    pub fn spawn_driver(&self, step: Stage2Step) {
        let Stage2Step::AwaitingBlindSolution {
            brief_id,
            proposal_round,
            ticket,
        } = step
        else {
            return;
        };
        let engine = self.clone();
        tokio::spawn(async move {
            let _ = engine
                .finish_blind_solution(&brief_id, proposal_round, &ticket)
                .await;
        });
    }

    /// Stage 2.3 finished: validate the decision package and open the `Stage2SpecGate` card.
    ///
    /// The `ComparisonReport` must pass `ComparisonReport::validate()` — schema version, an
    /// executable `TicketDAGDraft`, and (in standard mode) at least one steelman strength, at least
    /// one reality check, and a `<REPO_ROOT>/path:line` citation behind every rejection. The card's
    /// `downstream_blocked_count` is the number of tickets the decision unblocks, i.e.
    /// `execution_plan.tickets.len()`.
    pub async fn on_stage2_compare_completed(
        &self,
        event: &Stage2CompareCompletedEvent,
    ) -> Result<Option<AttentionCard>, HubError> {
        let Some(brief) = self
            .active_brief(&event.brief_id, event.proposal_round)
            .await?
        else {
            return Ok(None);
        };
        if brief.stage2_substate == Stage2SubState::WaitDecision {
            // A re-delivered report: the gate is already open.
            return Ok(None);
        }

        let report = &event.report;
        if report.brief_id != brief.brief_id
            || report.proposal_round != event.proposal_round
            || report.fast_track != brief.fast_track
            || report.project_id != brief.project_id
        {
            return Err(HubError::ReportMismatch {
                brief_id: brief.brief_id.clone(),
                round: event.proposal_round,
            });
        }

        // Order matters: the state machine decides first, then the bias invariants, then the
        // write. A rejected report therefore leaves no trace in `stage2_rounds`.
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WaitDecision, brief.fast_track)?;
        report.validate()?;

        self.db
            .record_comparison_report(&brief.brief_id, event.proposal_round, report)
            .await?;
        if !self.advance(&brief, Stage2SubState::WaitDecision).await? {
            return Ok(None);
        }

        let card = stage2_spec_gate_card(&brief, event.proposal_round, report);
        self.db.insert_attention_card(&card).await?;
        Ok(Some(card))
    }

    /// Resolve an `AttentionCard` this engine owns.
    ///
    /// Handles `Reject & Re-Explore`, `Refine MCP Solution`, `Retry MCP`, and
    /// `Degrade to Single-Proposal DAG`. Any other option — including `Approve & Freeze Spec`,
    /// which belongs to `M2-T4` — is refused with [`HubError::DecisionNotOwned`] instead of being
    /// silently ignored.
    ///
    /// The reply's `step` names the external job the decision queued, if any.
    pub async fn decide(&self, resolution: &AttentionResolution) -> Result<Stage2Reply, HubError> {
        let card = self
            .db
            .attention_card(&resolution.card_id)
            .await?
            .ok_or_else(|| HubError::UnknownCard(resolution.card_id.clone()))?;
        if card.status != AttentionStatus::Open {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(card.status),
            });
        }

        let option_id =
            resolution
                .chosen_option_id
                .clone()
                .ok_or_else(|| HubError::UnknownCardOption {
                    card_id: card.card_id.clone(),
                    option_id: String::new(),
                })?;
        if !card
            .options
            .iter()
            .any(|option| option.option_id == option_id)
        {
            return Err(HubError::UnknownCardOption {
                card_id: card.card_id.clone(),
                option_id,
            });
        }
        let decision = Stage2Decision::from_option_id(&option_id).ok_or_else(|| {
            HubError::DecisionNotOwned {
                card_id: card.card_id.clone(),
                option_id: option_id.clone(),
            }
        })?;

        let reply = match decision {
            Stage2Decision::RejectAndReExplore => self.reject_and_re_explore(&card).await?,
            Stage2Decision::RefineMcpSolution => {
                self.refine_mcp_solution(&card, resolution).await?
            }
            Stage2Decision::RetryMcp => self.retry_mcp(&card, resolution).await?,
            Stage2Decision::DegradeToSingleProposal => {
                self.degrade_to_single_proposal(&card, resolution).await?
            }
        };
        Ok(Stage2Reply {
            decision: Some(decision),
            ..reply
        })
    }

    // -- internals ---------------------------------------------------------

    /// `round + 1` with a fresh exploration: the previous round's card is superseded and
    /// `DispatchExplore` is enqueued for the new round.
    async fn reject_and_re_explore(&self, card: &AttentionCard) -> Result<Stage2Reply, HubError> {
        let (brief, round, previous) = self.round_of(card).await?;
        let next_round = round + 1;

        if !self
            .advance_to_round(&brief, Stage2SubState::WorkerExploring, next_round)
            .await?
        {
            return Err(self.stale(&brief, round));
        }
        let head_commit_sha = previous.head_commit_sha.clone().unwrap_or_default();
        self.db
            .start_stage2_round(&brief.brief_id, next_round, &head_commit_sha)
            .await?;
        self.db
            .supersede_attention_cards(&brief.brief_id, round, now_ms())
            .await?;

        let worker_id = self.project_worker(&brief.project_id).await?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchExplore(DispatchExploreCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: next_round,
                    head_commit_sha,
                }),
            )
            .await?;
        Ok(Stage2Reply::idle())
    }

    /// `round + 1` that re-runs only the blind external proposal, steered by the Commander's
    /// feedback. The Worker's own proposal and the sanitized facts carry over.
    async fn refine_mcp_solution(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, previous) = self.round_of(card).await?;
        let next_round = round + 1;

        let previous_task_id =
            previous
                .mcp_task_id
                .clone()
                .ok_or_else(|| HubError::MissingRoundArtifact {
                    brief_id: brief.brief_id.clone(),
                    round,
                    missing: "mcp_task_id",
                })?;
        let repo_facts =
            previous
                .repo_facts
                .clone()
                .ok_or_else(|| HubError::MissingRoundArtifact {
                    brief_id: brief.brief_id.clone(),
                    round,
                    missing: "repo_facts",
                })?;
        let worker_proposal =
            previous
                .worker_proposal
                .clone()
                .ok_or_else(|| HubError::MissingRoundArtifact {
                    brief_id: brief.brief_id.clone(),
                    round,
                    missing: "worker_proposal",
                })?;

        if !self
            .advance_to_round(&brief, Stage2SubState::McpSolving, next_round)
            .await?
        {
            return Err(self.stale(&brief, round));
        }
        let head_commit_sha = previous.head_commit_sha.clone().unwrap_or_default();
        self.db
            .start_stage2_round(&brief.brief_id, next_round, &head_commit_sha)
            .await?;
        self.db
            .record_stage2_explore(
                &brief.brief_id,
                next_round,
                None,
                &repo_facts,
                &worker_proposal,
            )
            .await?;
        self.db
            .supersede_attention_cards(&brief.brief_id, round, now_ms())
            .await?;

        // The refinement re-uses the previous job on the `solution-mcp` side, so the only things
        // that cross the boundary are an existing task id, the feedback, and the constraints the
        // Worker established in Stage 2.3.
        let feedback = resolution.note.clone();
        let conflict_constraints: Vec<String> = resolution
            .open_question_answers
            .iter()
            .map(|answer| answer.answer.clone())
            .collect();

        match self
            .mcp
            .refine_blind_solution(
                &McpJobTicket::new(previous_task_id),
                &feedback,
                &conflict_constraints,
            )
            .await
        {
            Ok(ticket) => {
                self.db
                    .record_mcp_task(&brief.brief_id, next_round, &ticket.task_id)
                    .await?;
                Ok(Stage2Reply::awaiting(Stage2Step::AwaitingBlindSolution {
                    brief_id: brief.brief_id,
                    proposal_round: next_round,
                    ticket,
                }))
            }
            Err(error) => self.degrade(&brief.brief_id, next_round, &error).await,
        }
    }

    /// Retry `McpSolving` for the same round after a degraded external call.
    async fn retry_mcp(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, previous) = self.round_of(card).await?;
        let repo_facts =
            previous
                .repo_facts
                .clone()
                .ok_or_else(|| HubError::MissingRoundArtifact {
                    brief_id: brief.brief_id.clone(),
                    round,
                    missing: "repo_facts",
                })?;

        if !self.advance(&brief, Stage2SubState::McpSolving).await? {
            return Err(self.stale(&brief, round));
        }

        match self
            .mcp
            .submit_blind_solution(&brief.requirement, &repo_facts)
            .await
        {
            Ok(ticket) => {
                self.db
                    .record_mcp_task(&brief.brief_id, round, &ticket.task_id)
                    .await?;
                self.db
                    .resolve_attention_card(&card.card_id, resolution, now_ms())
                    .await?;
                Ok(Stage2Reply::awaiting(Stage2Step::AwaitingBlindSolution {
                    brief_id: brief.brief_id,
                    proposal_round: round,
                    ticket,
                }))
            }
            // The retry itself degraded: the Commander's card stays open for another decision,
            // and the reply names the fresh recovery card the failure opened.
            Err(error) => self.degrade(&brief.brief_id, round, &error).await,
        }
    }

    /// Abandon the blind proposal and compare with the Worker's own proposal alone.
    async fn degrade_to_single_proposal(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, _) = self.round_of(card).await?;

        if !self
            .advance(&brief, Stage2SubState::WorkerComparing)
            .await?
        {
            return Err(self.stale(&brief, round));
        }
        self.dispatch_compare(&brief, round, None).await?;
        self.db
            .resolve_attention_card(&card.card_id, resolution, now_ms())
            .await?;
        Ok(Stage2Reply::idle())
    }

    /// The brief, round and round artifacts a round-scoped card belongs to.
    async fn round_of(
        &self,
        card: &AttentionCard,
    ) -> Result<(BriefRow, u32, Stage2RoundRow), HubError> {
        let round = card
            .proposal_round
            .ok_or_else(|| HubError::MissingRoundArtifact {
                brief_id: card.brief_id.clone(),
                round: 0,
                missing: "proposal_round",
            })?;
        let brief = self
            .db
            .brief(&card.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(card.brief_id.clone()))?;
        let previous = self
            .db
            .stage2_round(&brief.brief_id, round)
            .await?
            .unwrap_or_else(|| Stage2RoundRow {
                brief_id: brief.brief_id.clone(),
                round,
                ..Stage2RoundRow::default()
            });
        Ok((brief, round, previous))
    }

    /// The brief of `(brief_id, round)`, or `None` when that round is no longer the active one.
    async fn active_brief(&self, brief_id: &str, round: u32) -> Result<Option<BriefRow>, HubError> {
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        Ok((brief.active_round == round).then_some(brief))
    }

    /// Enqueue `DispatchCompare` for `round`, carrying the round's Worker proposal.
    async fn dispatch_compare(
        &self,
        brief: &BriefRow,
        round: u32,
        mcp_proposal: Option<ProposalBody>,
    ) -> Result<(), HubError> {
        let row = self
            .db
            .stage2_round(&brief.brief_id, round)
            .await?
            .ok_or_else(|| HubError::MissingRoundArtifact {
                brief_id: brief.brief_id.clone(),
                round,
                missing: "stage2_rounds row",
            })?;
        let worker_proposal =
            row.worker_proposal
                .clone()
                .ok_or_else(|| HubError::MissingRoundArtifact {
                    brief_id: brief.brief_id.clone(),
                    round,
                    missing: "worker_proposal",
                })?;

        let worker_id = self.project_worker(&brief.project_id).await?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchCompare(DispatchCompareCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: round,
                    head_commit_sha: row.head_commit_sha.clone().unwrap_or_default(),
                    worker_proposal,
                    mcp_proposal,
                }),
            )
            .await?;
        Ok(())
    }

    /// `FailedDegraded` plus the `DegradedRecovery` card that offers retry or degrade.
    ///
    /// A no-op when the round already left `McpSolving`: the failure of a stale job must not
    /// reopen a round the Commander has since moved on from.
    async fn degrade(
        &self,
        brief_id: &str,
        round: u32,
        error: &HubError,
    ) -> Result<Stage2Reply, HubError> {
        let Some(brief) = self.db.brief(brief_id).await? else {
            return Ok(Stage2Reply::idle());
        };
        if brief.active_round != round || brief.stage2_substate != Stage2SubState::McpSolving {
            return Ok(Stage2Reply::idle());
        }
        if !self.advance(&brief, Stage2SubState::FailedDegraded).await? {
            return Ok(Stage2Reply::idle());
        }

        let card = degraded_recovery_card(&brief, round, &error.to_string());
        self.db.insert_attention_card(&card).await?;
        Ok(Stage2Reply::with_card(card))
    }

    /// Advance `brief` to `next` in the same round; `Ok(false)` when another driver won.
    async fn advance(&self, brief: &BriefRow, next: Stage2SubState) -> Result<bool, HubError> {
        brief
            .stage2_substate
            .can_transition_to(next, brief.fast_track)?;
        Ok(self
            .db
            .transition_brief_stage2(
                &brief.brief_id,
                brief.stage2_substate,
                brief.active_round,
                next,
                brief.active_round,
            )
            .await?)
    }

    /// Advance `brief` to `next` at `next_round`; `Ok(false)` when another driver won.
    async fn advance_to_round(
        &self,
        brief: &BriefRow,
        next: Stage2SubState,
        next_round: u32,
    ) -> Result<bool, HubError> {
        brief
            .stage2_substate
            .can_transition_to(next, brief.fast_track)?;
        Ok(self
            .db
            .transition_brief_stage2(
                &brief.brief_id,
                brief.stage2_substate,
                brief.active_round,
                next,
                next_round,
            )
            .await?)
    }

    /// The Worker that owns `project_id`.
    async fn project_worker(&self, project_id: &str) -> Result<String, HubError> {
        let project = self
            .db
            .project(project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.to_string()))?;
        project
            .worker_id
            .clone()
            .ok_or_else(|| HubError::UnboundProject(project_id.to_string()))
    }

    /// The error for a decision whose card belongs to a round the brief already left.
    fn stale(&self, brief: &BriefRow, round: u32) -> HubError {
        HubError::StaleRound {
            brief_id: brief.brief_id.clone(),
            round,
            active_round: brief.active_round,
        }
    }
}

/// The wire name of an attention status, for error messages.
fn status_name(status: AttentionStatus) -> &'static str {
    match status {
        AttentionStatus::Open => "open",
        AttentionStatus::Resolved => "resolved",
        AttentionStatus::Superseded => "superseded",
    }
}

/// The Stage 2 decision package card.
///
/// `downstream_blocked_count` is the ticket count the decision unblocks, which is exactly what the
/// ROI ranker (`M2-T4`) weighs; `priority_score` stays `0.0` here because the ranker owns it.
fn stage2_spec_gate_card(brief: &BriefRow, round: u32, report: &ComparisonReport) -> AttentionCard {
    let ticket_count = report.execution_plan.tickets.len() as u32;
    let open_questions = report
        .open_questions
        .iter()
        .filter(|question| question.mandatory && question.answer.is_none())
        .count();

    AttentionCard {
        card_id: format!("card_{}", random_hex(8)),
        project_id: brief.project_id.clone(),
        brief_id: brief.brief_id.clone(),
        proposal_round: Some(round),
        ticket_id: None,
        kind: AttentionKind::Stage2SpecGate,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!("Stage 2 spec gate: {}", brief.requirement.title),
        question: format!(
            "Approve the {ticket_count}-ticket DAG ({open_questions} mandatory open question(s) \
             unanswered), send round {round} back for a fresh exploration, or refine the blind \
             external proposal?"
        ),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_APPROVE_AND_FREEZE.to_string(),
                label: "Approve & Freeze Spec".to_string(),
                description: "Freeze the synthesized spec and dispatch the root tickets (M2-T4)."
                    .to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_REJECT_AND_RE_EXPLORE.to_string(),
                label: "Reject & Re-Explore".to_string(),
                description: format!(
                    "Re-explore the requirement in round {} with the Commander's constraints.",
                    round + 1
                ),
            },
            AttentionOption {
                option_id: CARD_OPTION_REFINE_MCP_SOLUTION.to_string(),
                label: "Refine MCP Solution".to_string(),
                description: format!(
                    "Re-run only the blind external proposal for round {} with targeted feedback.",
                    round + 1
                ),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: ticket_count,
            stage_weight: 2.0,
            quick_win_speed: 0.5,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: now_ms(),
        resolved_at_ms: None,
    }
}

/// The `FailedDegraded` recovery card: retry the external proposal, or go single-proposal.
fn degraded_recovery_card(brief: &BriefRow, round: u32, detail: &str) -> AttentionCard {
    AttentionCard {
        card_id: format!("card_{}", random_hex(8)),
        project_id: brief.project_id.clone(),
        brief_id: brief.brief_id.clone(),
        proposal_round: Some(round),
        ticket_id: None,
        kind: AttentionKind::DegradedRecovery,
        // A binary choice, so it is eligible for Quick Batch.
        tier: AttentionTier::TierOne,
        status: AttentionStatus::Open,
        title: format!("solution-mcp degraded on round {round}"),
        question: format!(
            "The blind external proposal for `{}` is unavailable: {detail}. Retry it, or degrade \
             to a single-proposal DAG built from the Worker's own proposal?",
            brief.requirement.title
        ),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_RETRY_MCP.to_string(),
                label: "Retry MCP".to_string(),
                description: "Re-submit this round to solution-mcp and keep waiting.".to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL.to_string(),
                label: "Degrade to Single-Proposal DAG".to_string(),
                description: "Compare and synthesize from the Worker's proposal alone.".to_string(),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 2.0,
            quick_win_speed: 1.0,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: now_ms(),
        resolved_at_ms: None,
    }
}
#[cfg(test)]
mod tests {
    //! Stage 2 workflow tests, one per acceptance criterion of ticket 06.
    //!
    //! Every test drives the engine through its public surface and then reads the Hub's own rows —
    //! `briefs.stage2_substate`, `briefs.active_round`, `stage2_rounds.*`, `attention_cards`, and
    //! `outbox_commands` — because those are exactly what the Worker long poll and the Web console
    //! observe. `solution-mcp` is a real loopback HTTP double, so the blind-isolation assertions
    //! read the bytes that actually left the process.

    use super::*;
    use crate::db::sha256_hex;
    use crate::mcp_client::fixtures::*;
    use crate::mcp_client::mock::{MockSolutionMcp, Script};
    use crate::mcp_client::McpCallPolicy;
    use panel_protocol::domain::{AttentionResolutionKind, AttentionStatus, ComparisonReport};
    use panel_protocol::wire::{
        BaselineScannedEvent, Stage2CompareCompletedEvent, Stage2ExploreCompletedEvent,
        Stage2FailedEvent,
    };

    const HEAD_COMMIT: &str = "b847ef5";

    struct Harness {
        _dir: tempfile::TempDir,
        db: Db,
        engine: WorkflowEngine,
        server: MockSolutionMcp,
        worker_id: String,
        brief: RequirementBrief,
    }

    async fn harness(script: Script) -> Harness {
        harness_for(script, false).await
    }

    async fn harness_for(script: Script, fast_track: bool) -> Harness {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open database");
        db.init().await.expect("init schema");

        let worker_id = db
            .insert_worker("work-wsl-01", &sha256_hex("node_token_for_tests"))
            .await
            .expect("register worker");
        let server = MockSolutionMcp::start(script).await;
        let client = BlindMcpClient::new(server.endpoint(), "mcp_live_test_token")
            .with_policy(McpCallPolicy::with_short_budgets());
        let gateway = Arc::new(WorkerGateway::new(db.clone()));
        let engine = WorkflowEngine::new(db.clone(), gateway, client);
        let project_id = engine
            .register_project("panel", &worker_id)
            .await
            .expect("bind project");

        let mut brief = sample_brief(fast_track);
        brief.project_id = project_id;

        Harness {
            _dir: dir,
            db,
            engine,
            server,
            worker_id,
            brief,
        }
    }

    impl Harness {
        async fn freeze(&self) -> HubCommandEnvelope {
            self.engine
                .freeze_brief(&self.brief, HEAD_COMMIT)
                .await
                .expect("freeze the brief")
        }

        async fn brief_row(&self) -> BriefRow {
            self.db
                .brief(&self.brief.brief_id)
                .await
                .expect("load brief")
                .expect("the brief is frozen")
        }

        /// Every directive still waiting in the Worker's outbox, oldest first.
        async fn outbox(&self) -> Vec<HubCommand> {
            self.db
                .unacked_outbox_commands(&self.worker_id)
                .await
                .expect("read the outbox")
                .iter()
                .map(|row| {
                    serde_json::from_str::<HubCommand>(&row.payload_json).expect("stored directive")
                })
                .collect()
        }

        async fn cards(&self, round: u32) -> Vec<AttentionCard> {
            self.db
                .attention_cards(&self.brief.brief_id, round)
                .await
                .expect("read the cards")
        }

        async fn round_row(&self, round: u32) -> Option<Stage2RoundRow> {
            self.db
                .stage2_round(&self.brief.brief_id, round)
                .await
                .expect("read the round")
        }

        /// The `solution-mcp` task id the engine persisted for `round`.
        async fn mcp_task_id(&self, round: u32) -> String {
            self.round_row(round)
                .await
                .expect("the round exists")
                .mcp_task_id
                .expect("the round submitted an mcp job")
        }

        async fn explore_event(&self, round: u32) -> Stage2ExploreCompletedEvent {
            Stage2ExploreCompletedEvent {
                brief_id: self.brief.brief_id.clone(),
                proposal_round: round,
                repo_facts: sample_repo_facts(),
                worker_proposal: sample_worker_proposal(),
            }
        }

        /// Stage 2.1 finished.
        async fn publish_explore(&self) {
            let _ = self.publish_step().await;
        }

        /// Stage 2.1 finished, reporting what the runtime has to drive next.
        async fn publish_step(&self) -> Stage2Reply {
            self.engine
                .apply_event(&WorkerEvent::Stage2ExploreCompleted(
                    self.explore_event(1).await,
                ))
                .await
                .expect("apply the explore event")
        }

        /// Drive Stage 2.2 to its conclusion with the persisted task id.
        async fn finish_round(&self, round: u32) {
            let ticket = McpJobTicket::new(self.mcp_task_id(round).await);
            self.engine
                .finish_blind_solution(&self.brief.brief_id, round, &ticket)
                .await
                .expect("finish the blind solution");
        }

        /// Stage 2.3 finished with `report`, asserted to open a card.
        async fn publish_report(&self, report: ComparisonReport) -> AttentionCard {
            self.try_publish_report(report)
                .await
                .expect("apply the compare event")
                .expect("the validated report opens a spec gate")
        }

        /// Stage 2.3 finished with `report`, errors and gate-less outcomes included.
        async fn try_publish_report(
            &self,
            report: ComparisonReport,
        ) -> Result<Option<AttentionCard>, HubError> {
            let reply = self
                .engine
                .apply_event(&WorkerEvent::Stage2CompareCompleted(
                    Stage2CompareCompletedEvent {
                        brief_id: report.brief_id.clone(),
                        proposal_round: report.proposal_round,
                        report,
                    },
                ))
                .await?;
            assert!(
                reply.step.is_idle(),
                "a report never leaves an external job in flight"
            );
            Ok(reply.card)
        }

        /// Freeze, explore and blind-solve up to `WorkerComparing`.
        async fn reach_comparison(&self) {
            self.freeze().await;
            self.publish_explore().await;
            self.finish_round(1).await;
        }

        /// Freeze, explore, blind-solve and report up to an open `Stage2SpecGate` card.
        async fn reach_spec_gate(&self) -> AttentionCard {
            self.reach_comparison().await;
            self.publish_report(self.report(self.brief.fast_track, 1))
                .await
        }

        /// A `ComparisonReport` for this harness's project and brief.
        fn report(&self, fast_track: bool, round: u32) -> ComparisonReport {
            let mut report = sample_report(fast_track, round);
            report.project_id = self.brief.project_id.clone();
            report.brief_id = self.brief.brief_id.clone();
            report
        }

        fn resolve(
            &self,
            card: &AttentionCard,
            option_id: &str,
            note: &str,
        ) -> AttentionResolution {
            AttentionResolution {
                card_id: card.card_id.clone(),
                resolution_kind: AttentionResolutionKind::Resolved,
                chosen_option_id: Some(option_id.to_string()),
                open_question_answers: Vec::new(),
                note: note.to_string(),
                resolved_by: "commander".to_string(),
                resolved_at_ms: 1_732_000_100_000,
            }
        }
    }

    // -- criterion 1: freezing a brief -------------------------------------

    #[tokio::test]
    async fn freezing_a_brief_opens_round_one_and_dispatches_exploration() {
        let h = harness(Script::NeverCompletes).await;

        let envelope = h.freeze().await;

        let brief = h.brief_row().await;
        assert_eq!(
            brief.stage2_substate,
            Stage2SubState::WorkerExploring,
            "the matrix's entry state"
        );
        assert_eq!(brief.active_round, 1, "Stage 2 starts at round 1");

        let project =
            h.db.project(&h.brief.project_id)
                .await
                .expect("load project")
                .expect("the project is bound");
        assert_eq!(
            project.current_stage,
            WorkflowStage::Specify,
            "freezing advances Discuss -> Specify"
        );

        match &envelope.command {
            HubCommand::DispatchExplore(command) => {
                assert_eq!(command.proposal_round, 1);
                assert_eq!(command.head_commit_sha, HEAD_COMMIT);
                assert_eq!(command.brief.brief_id, h.brief.brief_id);
            }
            other => panic!("expected DispatchExplore, got {other:?}"),
        }

        let stored =
            h.db.unacked_outbox_commands(&h.worker_id)
                .await
                .expect("outbox");
        assert_eq!(
            stored.len(),
            1,
            "one directive, persisted not just returned"
        );
        assert_eq!(
            serde_json::from_str::<HubCommand>(&stored[0].payload_json).expect("stored directive"),
            envelope.command,
            "outbox_commands.payload_json is the envelope's command"
        );
        assert_eq!(
            stored[0].worker_id, h.worker_id,
            "addressed to the project's worker"
        );
    }

    #[tokio::test]
    async fn a_baseline_upload_is_stored_on_the_project() {
        let h = harness(Script::NeverCompletes).await;
        let facts = sample_baseline_facts(&h.brief.project_id);

        h.engine
            .apply_event(&WorkerEvent::BaselineScanned(BaselineScannedEvent {
                facts: facts.clone(),
            }))
            .await
            .expect("store the baseline");

        let project =
            h.db.project(&h.brief.project_id)
                .await
                .expect("load project")
                .expect("the project is bound");
        assert_eq!(project.baseline_facts, Some(facts.clone()));
        assert_eq!(project.baseline_commit_sha.as_deref(), Some(HEAD_COMMIT));

        let mut orphan = facts.clone();
        orphan.project_id = "project_unknown".to_string();
        assert!(matches!(
            h.engine.record_repo_baseline(&orphan).await,
            Err(HubError::UnknownProject(_))
        ));
    }

    // -- criterion 2: standard mode calls the blind client ----------------

    #[tokio::test]
    async fn a_standard_round_hands_the_blind_inputs_to_solution_mcp() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.freeze().await;

        let reply = h.publish_step().await;

        let brief = h.brief_row().await;
        assert_eq!(
            brief.stage2_substate,
            Stage2SubState::McpSolving,
            "McpSolving is the only legal successor of WorkerExploring without fast_track"
        );
        assert!(
            h.mcp_task_id(1).await.starts_with("task_"),
            "the submitted job is persisted on the round"
        );

        match &reply.step {
            Stage2Step::AwaitingBlindSolution {
                brief_id,
                proposal_round,
                ticket,
            } => {
                assert_eq!(brief_id, &h.brief.brief_id);
                assert_eq!(*proposal_round, 1);
                assert_eq!(ticket.task_id, "task_1", "the queued job is named back");
            }
            Stage2Step::Idle => panic!("a standard round owes the runtime an external job"),
        }

        let round = h.round_row(1).await.expect("the round exists");
        assert_eq!(
            round.worker_proposal,
            Some(sample_worker_proposal()),
            "the Worker's proposal is persisted for Stage 2.3"
        );
        assert_eq!(round.repo_facts, Some(sample_repo_facts()));

        // Criterion 3, at the workflow seam: the request that left the Hub carries the brief and
        // the facts and not one byte of the Worker's proposal.
        let wire = h.server.raw_request_bodies();
        assert!(wire.contains(BRIEF_MARKER), "{wire}");
        assert!(wire.contains(REPO_FACT_MARKER), "{wire}");
        assert!(
            !wire.contains(WORKER_PROPOSAL_MARKER),
            "the engine must not leak the WorkerProposal to solution-mcp: {wire}"
        );
    }

    #[tokio::test]
    async fn the_background_driver_finishes_the_round_it_was_handed() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 1,
        })
        .await;
        h.freeze().await;

        let reply = h.publish_step().await;
        h.engine.spawn_driver(reply.step);
        h.engine.spawn_driver(Stage2Step::Idle);

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if h.brief_row().await.stage2_substate == Stage2SubState::WorkerComparing {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the background driver advances the round");

        let compares = h
            .outbox()
            .await
            .into_iter()
            .filter(|command| matches!(command, HubCommand::DispatchCompare(_)))
            .count();
        assert_eq!(
            compares, 1,
            "the background driver dispatches one comparison"
        );
    }

    #[tokio::test]
    async fn a_replayed_explore_event_does_not_submit_a_second_job() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.freeze().await;
        h.publish_explore().await;

        h.publish_explore().await;

        let submissions = h
            .server
            .requests()
            .into_iter()
            .filter(|request| request.body.contains("submit_solution"))
            .count();
        assert_eq!(
            submissions, 1,
            "a duplicate event must not re-solve the round"
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::McpSolving
        );
    }

    #[tokio::test]
    async fn a_stale_round_event_is_ignored() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let card = h.reach_spec_gate().await;
        h.engine
            .decide(&h.resolve(
                &card,
                CARD_OPTION_REJECT_AND_RE_EXPLORE,
                "round 1 missed it",
            ))
            .await
            .expect("start round 2");

        // A late Stage 2.1 upload from round 1 arrives after round 2 started.
        h.engine
            .apply_event(&WorkerEvent::Stage2ExploreCompleted(
                h.explore_event(1).await,
            ))
            .await
            .expect("a stale event is not an error");

        let brief = h.brief_row().await;
        assert_eq!(brief.active_round, 2);
        assert_eq!(brief.stage2_substate, Stage2SubState::WorkerExploring);
    }

    // -- criterion 4: McpProposal -> WorkerComparing + DispatchCompare -----

    #[tokio::test]
    async fn an_mcp_proposal_moves_the_round_to_comparison() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 1,
        })
        .await;
        h.freeze().await;
        h.publish_explore().await;

        h.finish_round(1).await;

        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerComparing
        );
        assert_eq!(
            h.round_row(1).await.expect("round").mcp_proposal,
            Some(sample_mcp_proposal()),
            "the blind proposal is persisted on the round"
        );

        let commands = h.outbox().await;
        let compare = commands
            .iter()
            .find_map(|command| match command {
                HubCommand::DispatchCompare(command) => Some(command),
                _ => None,
            })
            .expect("DispatchCompare is enqueued");
        assert!(
            compare.mcp_proposal.is_some(),
            "the strict dual-proposal compare"
        );
        assert_eq!(compare.worker_proposal, sample_worker_proposal());
        assert_eq!(compare.brief.brief_id, h.brief.brief_id);
        assert_eq!(compare.proposal_round, 1);
        assert_eq!(compare.head_commit_sha, HEAD_COMMIT);
    }

    // -- criterion 5: failure -> FailedDegraded + recovery card -----------

    #[tokio::test]
    async fn a_failed_external_job_degrades_with_a_recovery_card() {
        let h = harness(Script::JobFails("backend exploded".to_string())).await;
        h.freeze().await;
        h.publish_explore().await;

        h.finish_round(1).await;

        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::FailedDegraded
        );
        let cards = h.cards(1).await;
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(card.kind, AttentionKind::DegradedRecovery);
        assert_eq!(card.status, AttentionStatus::Open);
        assert_eq!(card.proposal_round, Some(1));
        let options: Vec<&str> = card
            .options
            .iter()
            .map(|option| option.option_id.as_str())
            .collect();
        assert_eq!(
            options,
            vec![
                CARD_OPTION_RETRY_MCP,
                CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL
            ],
            "the card offers both recovery paths"
        );
        assert!(
            card.question.contains("backend exploded"),
            "the failure is legible to the Commander: {}",
            card.question
        );
        assert!(
            h.outbox()
                .await
                .iter()
                .all(|command| !matches!(command, HubCommand::DispatchCompare(_))),
            "a degraded round never reaches the comparison session"
        );
    }

    #[tokio::test]
    async fn an_unreachable_external_service_degrades_after_retrying() {
        let h = harness(Script::TransportFailure).await;
        h.freeze().await;

        h.publish_explore().await;

        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::FailedDegraded,
            "a submission that cannot be made degrades the round"
        );
        assert_eq!(
            h.server.requests().len(),
            2,
            "the client's attempt budget bounds how often the Hub dials out"
        );
        assert_eq!(h.cards(1).await.len(), 1, "the recovery card is created");
    }

    #[tokio::test]
    async fn an_external_job_that_never_finishes_degrades_on_the_budget() {
        let h = harness(Script::NeverCompletes).await;
        h.freeze().await;
        h.publish_explore().await;

        h.finish_round(1).await;

        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::FailedDegraded
        );
        assert_eq!(h.cards(1).await[0].kind, AttentionKind::DegradedRecovery);
    }

    // -- criteria 5 + 7: the recovery card's two decisions ----------------

    #[tokio::test]
    async fn retrying_mcp_returns_to_solving_and_resubmits_the_round() {
        let h = harness(Script::FailsThenSucceeds {
            proposal: Box::new(sample_mcp_proposal()),
            failures: 1,
        })
        .await;
        h.freeze().await;
        h.publish_explore().await;
        h.finish_round(1).await;
        let card = h.cards(1).await.remove(0);
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::FailedDegraded
        );

        let decision = h
            .engine
            .decide(&h.resolve(&card, CARD_OPTION_RETRY_MCP, "the backend is back"))
            .await
            .expect("retry the blind proposal");

        assert_eq!(decision.decision, Some(Stage2Decision::RetryMcp));
        assert!(
            matches!(decision.step, Stage2Step::AwaitingBlindSolution { .. }),
            "the retry queues a fresh external job for the runtime to drive"
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::McpSolving,
            "FailedDegraded -> McpSolving is the retry edge"
        );
        assert_eq!(
            h.mcp_task_id(1).await,
            "task_2",
            "the retry is a fresh external job on the same round"
        );
        assert_eq!(
            h.db.attention_card(&card.card_id)
                .await
                .expect("load card")
                .expect("the card exists")
                .status,
            AttentionStatus::Resolved
        );

        // The transient outage is over: the retried job succeeds and the compare is dispatched.
        h.finish_round(1).await;
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerComparing
        );
        assert!(h
            .outbox()
            .await
            .iter()
            .any(|command| matches!(command, HubCommand::DispatchCompare(_))));
    }

    #[tokio::test]
    async fn degrading_to_a_single_proposal_dispatches_a_blind_free_compare() {
        let h = harness(Script::JobFails("backend exploded".to_string())).await;
        h.freeze().await;
        h.publish_explore().await;
        h.finish_round(1).await;
        let card = h.cards(1).await.remove(0);

        let decision = h
            .engine
            .decide(&h.resolve(
                &card,
                CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
                "ship with the Worker's proposal",
            ))
            .await
            .expect("degrade");

        assert_eq!(
            decision.decision,
            Some(Stage2Decision::DegradeToSingleProposal)
        );
        assert!(decision.step.is_idle(), "no external job is left in flight");
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerComparing,
            "FailedDegraded -> WorkerComparing is the degradation edge"
        );
        let compare = h
            .outbox()
            .await
            .into_iter()
            .find_map(|command| match command {
                HubCommand::DispatchCompare(command) => Some(command),
                _ => None,
            })
            .expect("the Worker must still synthesize a DAG");
        assert_eq!(
            compare.mcp_proposal, None,
            "the degraded compare carries no external proposal"
        );
        assert_eq!(compare.worker_proposal, sample_worker_proposal());
        assert_eq!(
            h.db.attention_card(&card.card_id)
                .await
                .expect("load card")
                .expect("the card exists")
                .status,
            AttentionStatus::Resolved
        );
    }

    // -- criterion 6: a validated report opens the spec gate --------------

    #[tokio::test]
    async fn a_validated_report_opens_the_spec_gate_with_the_ticket_count() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.reach_comparison().await;

        let report = h.report(false, 1);
        let card = h.publish_report(report.clone()).await;

        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WaitDecision
        );
        assert_eq!(card.kind, AttentionKind::Stage2SpecGate);
        assert_eq!(card.status, AttentionStatus::Open);
        assert_eq!(card.proposal_round, Some(1));
        assert_eq!(
            card.priority.downstream_blocked_count as usize,
            report.execution_plan.tickets.len(),
            "the gate blocks exactly the tickets the DAG declares"
        );
        assert_eq!(
            card.options
                .iter()
                .map(|option| option.option_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                CARD_OPTION_APPROVE_AND_FREEZE,
                CARD_OPTION_REJECT_AND_RE_EXPLORE,
                CARD_OPTION_REFINE_MCP_SOLUTION
            ]
        );

        let stored = h.cards(1).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].card_id, card.card_id);
        assert_eq!(
            h.round_row(1).await.expect("round").comparison_report,
            Some(report),
            "the validated package is persisted for the Web console"
        );
    }

    #[tokio::test]
    async fn a_biased_report_is_rejected_without_moving_the_round() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.reach_comparison().await;

        let mut report = h.report(false, 1);
        report.mcp_steelman_strengths.clear();
        let error = h
            .try_publish_report(report)
            .await
            .expect_err("a report with no steelman strengths is biased");

        assert!(
            matches!(
                error,
                HubError::Report(
                    panel_protocol::validation::ReportValidationError::MissingSteelmanStrengths
                )
            ),
            "expected the steelman invariant, got {error:?}"
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerComparing,
            "a rejected report leaves the round where it was"
        );
        assert!(h.cards(1).await.is_empty(), "and opens no gate");
        assert_eq!(
            h.round_row(1).await.expect("round").comparison_report,
            None,
            "and leaves no trace in stage2_rounds"
        );
    }

    #[tokio::test]
    async fn a_report_for_a_round_the_brief_has_not_started_is_ignored() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.reach_comparison().await;

        let outcome = h
            .try_publish_report(h.report(false, 2))
            .await
            .expect("a report for a round that is not active is not an error");

        assert!(
            outcome.is_none(),
            "no gate is opened for a round the brief has not reached"
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerComparing,
            "and the active round does not move"
        );
    }

    #[tokio::test]
    async fn approving_the_spec_gate_is_not_this_tickets_decision() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let card = h.reach_spec_gate().await;

        let error = h
            .engine
            .decide(&h.resolve(&card, CARD_OPTION_APPROVE_AND_FREEZE, "ship it"))
            .await
            .expect_err("Stage 3 freezing belongs to M2-T4");

        assert!(
            matches!(error, HubError::DecisionNotOwned { .. }),
            "expected DecisionNotOwned, got {error:?}"
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WaitDecision,
            "an unowned decision changes nothing"
        );
    }

    // -- criterion 7: round + 1 and Superseded cleanup --------------------

    #[tokio::test]
    async fn rejecting_a_report_starts_round_two_and_supersedes_the_card() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let card = h.reach_spec_gate().await;

        let decision = h
            .engine
            .decide(&h.resolve(
                &card,
                CARD_OPTION_REJECT_AND_RE_EXPLORE,
                "the DAG misses the db seam",
            ))
            .await
            .expect("re-explore");

        assert_eq!(decision.decision, Some(Stage2Decision::RejectAndReExplore));
        assert!(
            decision.step.is_idle(),
            "a re-exploration is driven by the Worker"
        );
        let brief = h.brief_row().await;
        assert_eq!(brief.active_round, 2, "round + 1 is the new active round");
        assert_eq!(
            brief.stage2_substate,
            Stage2SubState::WorkerExploring,
            "a rejection re-explores from scratch"
        );
        assert_eq!(
            h.db.attention_card(&card.card_id)
                .await
                .expect("load card")
                .expect("the card exists")
                .status,
            AttentionStatus::Superseded,
            "the obsolete gate leaves the Attention Inbox"
        );
        assert_eq!(
            h.round_row(2)
                .await
                .expect("round 2 is persisted")
                .head_commit_sha,
            Some(HEAD_COMMIT.to_string())
        );

        let commands = h.outbox().await;
        let explore = commands
            .iter()
            .rev()
            .find_map(|command| match command {
                HubCommand::DispatchExplore(command) => Some(command),
                _ => None,
            })
            .expect("round 2 dispatches a fresh exploration");
        assert_eq!(explore.proposal_round, 2);
    }

    #[tokio::test]
    async fn refining_the_mcp_solution_starts_round_two_and_refines_blindly() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let card = h.reach_spec_gate().await;

        let decision = h
            .engine
            .decide(&h.resolve(
                &card,
                CARD_OPTION_REFINE_MCP_SOLUTION,
                "keep the gateway seam and drop the extra crate",
            ))
            .await
            .expect("refine the external proposal");

        assert_eq!(decision.decision, Some(Stage2Decision::RefineMcpSolution));
        assert!(
            matches!(decision.step, Stage2Step::AwaitingBlindSolution { .. }),
            "the refinement queues its own external job"
        );
        let brief = h.brief_row().await;
        assert_eq!(brief.active_round, 2);
        assert_eq!(
            brief.stage2_substate,
            Stage2SubState::McpSolving,
            "only the external proposal is regenerated"
        );
        assert_eq!(
            h.db.attention_card(&card.card_id)
                .await
                .expect("load card")
                .expect("the card exists")
                .status,
            AttentionStatus::Superseded
        );

        // The Worker's own proposal and the facts carry into round 2; the blind call is a
        // refinement of the existing job, not a new submission.
        let round = h.round_row(2).await.expect("round 2 is persisted");
        assert_eq!(round.worker_proposal, Some(sample_worker_proposal()));
        assert_eq!(round.repo_facts, Some(sample_repo_facts()));

        let wire = h.server.raw_request_bodies();
        assert!(wire.contains("\"refine_solution\""), "{wire}");
        assert!(wire.contains("keep the gateway seam"), "{wire}");
        assert!(
            !wire.contains(WORKER_PROPOSAL_MARKER),
            "a refinement round is blind too: {wire}"
        );

        h.finish_round(2).await;
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerComparing
        );
        let outbox = h.outbox().await;
        assert_eq!(
            h.round_row(2).await.expect("round 2").mcp_task_id,
            Some("task_2".to_string()),
            "the refinement queues its own job"
        );
        let compare = outbox
            .into_iter()
            .rev()
            .find_map(|command| match command {
                HubCommand::DispatchCompare(command) => Some(command),
                _ => None,
            })
            .expect("round 2 dispatches the comparison");
        assert_eq!(compare.proposal_round, 2);
        assert_eq!(compare.mcp_proposal, Some(sample_mcp_proposal()));
    }

    #[tokio::test]
    async fn a_decided_card_cannot_be_decided_twice() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let card = h.reach_spec_gate().await;
        let resolution = h.resolve(&card, CARD_OPTION_REJECT_AND_RE_EXPLORE, "again");
        h.engine.decide(&resolution).await.expect("first decision");

        let error = h
            .engine
            .decide(&h.resolve(&card, CARD_OPTION_REJECT_AND_RE_EXPLORE, "again"))
            .await
            .expect_err("the card is superseded");

        assert!(
            matches!(error, HubError::CardNotOpen { .. }),
            "expected CardNotOpen, got {error:?}"
        );
        assert_eq!(
            h.brief_row().await.active_round,
            2,
            "and starts no third round"
        );
    }

    #[tokio::test]
    async fn an_unknown_option_on_a_card_is_refused() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let card = h.reach_spec_gate().await;

        let error = h
            .engine
            .decide(&h.resolve(&card, "teleport", "nope"))
            .await
            .expect_err("the card offers no such option");

        assert!(
            matches!(error, HubError::UnknownCardOption { .. }),
            "expected UnknownCardOption, got {error:?}"
        );
    }

    // -- fast_track -------------------------------------------------------

    #[tokio::test]
    async fn fast_track_never_calls_solution_mcp() {
        let h = harness_for(
            Script::Succeeds {
                proposal: Box::new(sample_mcp_proposal()),
                running_polls: 0,
            },
            true,
        )
        .await;
        h.freeze().await;

        h.publish_explore().await;

        assert!(
            h.server.requests().is_empty(),
            "fast_track skips Stage 2.2 entirely: {:?}",
            h.server.requests()
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerExploring,
            "the matrix has no WorkerExploring -> WorkerComparing edge"
        );

        let compare = h
            .outbox()
            .await
            .into_iter()
            .find_map(|command| match command {
                HubCommand::DispatchCompare(command) => Some(command),
                _ => None,
            })
            .expect("the Worker synthesizes from its own proposal");
        assert_eq!(compare.mcp_proposal, None);
        assert_eq!(compare.proposal_round, 1);

        let card = h.publish_report(h.report(true, 1)).await;
        assert_eq!(card.kind, AttentionKind::Stage2SpecGate);
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WaitDecision
        );
    }

    #[tokio::test]
    async fn a_fast_track_brief_cannot_be_handed_a_standard_report() {
        let h = harness_for(
            Script::Succeeds {
                proposal: Box::new(sample_mcp_proposal()),
                running_polls: 0,
            },
            true,
        )
        .await;
        h.freeze().await;
        h.publish_explore().await;

        let error = h
            .try_publish_report(sample_report(false, 1))
            .await
            .expect_err("the report's mode must match the frozen brief");

        assert!(
            matches!(error, HubError::ReportMismatch { .. }),
            "expected ReportMismatch, got {error:?}"
        );
    }

    #[tokio::test]
    async fn a_stage2_failure_event_from_another_stage_is_not_claimed() {
        let h = harness(Script::NeverCompletes).await;
        h.freeze().await;

        let outcome = h
            .engine
            .apply_event(&WorkerEvent::Stage2Failed(Stage2FailedEvent {
                brief_id: h.brief.brief_id.clone(),
                proposal_round: 1,
                substate: Stage2SubState::WorkerExploring,
                error: "the read-only worktree vanished".to_string(),
            }))
            .await
            .expect("an event this engine does not own is ignored");

        assert!(outcome.card.is_none() && outcome.step.is_idle());
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerExploring
        );
    }

    #[tokio::test]
    async fn a_card_resolution_with_no_option_names_nothing() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let card = h.reach_spec_gate().await;
        let mut resolution = h.resolve(&card, CARD_OPTION_REJECT_AND_RE_EXPLORE, "x");
        resolution.chosen_option_id = None;

        let error = h
            .engine
            .decide(&resolution)
            .await
            .expect_err("a resolution must name its option");

        assert!(
            matches!(error, HubError::UnknownCardOption { .. }),
            "expected UnknownCardOption, got {error:?}"
        );
    }

    #[tokio::test]
    async fn the_spec_gate_counts_only_mandatory_questions_as_blocking() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.reach_comparison().await;

        let card = h.publish_report(h.report(false, 1)).await;

        assert!(
            card.question
                .contains("1 mandatory open question(s) unanswered"),
            "the Commander sees why approval is blocked: {}",
            card.question
        );
        assert_eq!(
            card.priority.downstream_blocked_count as usize,
            sample_dag().tickets.len()
        );

        // The card is what blocks approval; answering the question is the Commander's move, and it
        // is recorded on the report rather than on the card.
        let mut answered = h.report(false, 1);
        answered.open_questions[0].answer = Some("no".to_string());
        assert_eq!(answered.open_questions[0].question_id, "q1");
    }
}
