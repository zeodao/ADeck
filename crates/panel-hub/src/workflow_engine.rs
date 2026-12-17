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
//! `(stage2_substate, active_round)` inside one of the transactional seams in [`crate::db`], because
//! a Stage 2 round has three independent drivers — a Worker event, the `solution-mcp` poller, and a
//! Commander decision card. The first driver wins; every later one is a no-op, so a re-delivered
//! event or a duplicated poll can never advance a round twice.
//!
//! # One transaction per step
//!
//! `docs/specs/m2-panel-hub.md` §Implementation Decisions requires `db` to encapsulate "atomic
//! transactions for event ingestion + state transition + outbox command insertion", and every Stage 2 step
//! here honours it: the report write, the sub-state change and the `Stage2SpecGate` card are
//! one transaction ([`Db::complete_stage2_comparison`](crate::db::Db::complete_stage2_comparison)),
//! so is `FailedDegraded` plus its recovery card
//! ([`Db::begin_stage2_degradation`](crate::db::Db::begin_stage2_degradation)), so is a decision
//! plus the card it closes ([`Db::resolve_stage2_decision`](crate::db::Db::resolve_stage2_decision)),
//! and so is a `round + 1` increment with the new round row and the superseded cards
//! ([`Db::advance_stage2_round`](crate::db::Db::advance_stage2_round)).
//!
//! A directive is enqueued *before* the transaction that records the state it announces. When the
//! enqueue is what fails, the Commander's card is still `Open` and re-deciding re-dispatches; when
//! the transaction is what fails, a Worker does one redundant round step, which the round id in the
//! directive bounds. The reverse order would leave a round recorded with no Worker ever told about
//! it — a dead end no later event can reopen.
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
//! Refine MCP Solution  WaitDecision -> McpSolving      (round + 1) + DecisionReply + refine_solution,
//!                                                      card Superseded
//! Retry MCP            FailedDegraded -> McpSolving                     + a fresh external job
//! Degrade to DAG       FailedDegraded -> WorkerComparing                + DispatchCompare (no mcp)
//! Stage2Failed         McpSolving -> FailedDegraded                     + DegradedRecovery card
//! Stage2Failed         WorkerExploring/WorkerComparing                  + DegradedRecovery card,
//!                                                      sub-state kept (no legal degradation edge)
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
    AttentionStatus, AttentionTier, ComparisonReport, OpenQuestion, ProposalBody, RealityVerdict,
    RepoBaselineFacts, RequirementBrief, Stage2ChatRole, Stage2ChatTurn, Stage2GrillLedger,
    Stage2GrillQaEntry, Stage2SpecSnapshot,
};
use panel_protocol::state::{Stage2SubState, WorkflowStage};
use panel_protocol::wire::{
    ActiveSessionReport, DispatchCompareCommand, DispatchExploreCommand,
    DispatchStage2GrillCommand, HubCommand, HubCommandEnvelope, SessionScope,
    Stage2CompareCompletedEvent, Stage2ExploreCompletedEvent, Stage2FailedEvent,
    Stage2GrillDispatchMode, Stage2GrillTurnCompletedEvent, Stage2WrapUpCompletedEvent,
    WorkerEvent,
};
pub use panel_protocol::{
    CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_CONTINUE_GRILL,
    CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL, CARD_OPTION_FINISH_GRILL,
    CARD_OPTION_REFINE_MCP_SOLUTION, CARD_OPTION_REJECT_AND_RE_EXPLORE, CARD_OPTION_REPLY_GRILL,
    CARD_OPTION_RETRY_MCP, CARD_OPTION_RETRY_STAGE2_SESSION, CARD_OPTION_RETURN_TO_GRILL,
    CARD_OPTION_WRAP_UP_GRILL,
};

use crate::db::{
    BriefRow, CarriedStage2Explore, Db, ExploreClaim, Stage2ExploreClaim, Stage2RoundAdvance,
    Stage2RoundRow,
};
use crate::mcp_client::{BlindMcpClient, McpJobTicket};
use crate::web_api::{EventBus, HubEvent};
use crate::worker_gateway::WorkerGateway;
use crate::{now_ms, random_hex, HubError};

/// The Stage 2 decisions this engine accepts from an `AttentionCard` resolution.
///
/// `Approve & Freeze Spec` is deliberately absent: freezing the spec instantiates the Stage 3
/// ticket graph and belongs to the Stage 3 scheduler (`M2-T4`), so this engine reports it as
/// [`HubError::DecisionNotOwned`] rather than half-implementing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage2Decision {
    /// Submit answers to the current `/grill-with-docs` round and keep exploring (`grill_round + 1`).
    ContinueGrill,
    /// Finalize the grill Q&A ledger and proceed to blind MCP / comparison.
    FinishGrill,
    /// `round + 1` with a fresh read-only exploration.
    RejectAndReExplore,
    /// `round + 1` that re-runs only the blind external proposal.
    RefineMcpSolution,
    /// Re-submit the same round to `solution-mcp`.
    RetryMcp,
    /// Abandon the blind proposal; compare with the Worker's proposal alone.
    DegradeToSingleProposal,
    /// Stage 2 conversational grill (`ADR-0020`): send a non-empty reply and continue exploring.
    ReplyGrill,
    /// Stage 2 conversational grill (`ADR-0020`): finalize spec, tickets, and domain docs.
    WrapUpGrill,
    /// Stage 2 spec gate (`ADR-0020`): return the snapshot to the persistent grill session.
    ReturnToGrill,
    /// Re-run the round's Stage 2.1/2.3 step after a Worker session was lost.
    ///
    /// A failed 2.1/2.3 session has no legal edge to `FailedDegraded` — the matrix only admits
    /// `McpSolving → FailedDegraded` — so its recovery card re-dispatches the lost step rather
    /// than degrading a round that never reached the external call.
    RetryStage2Session,
}

impl Stage2Decision {
    /// The card `option_id` that triggers this decision.
    pub const fn option_id(self) -> &'static str {
        match self {
            Stage2Decision::ContinueGrill => CARD_OPTION_CONTINUE_GRILL,
            Stage2Decision::FinishGrill => CARD_OPTION_FINISH_GRILL,
            Stage2Decision::RejectAndReExplore => CARD_OPTION_REJECT_AND_RE_EXPLORE,
            Stage2Decision::RefineMcpSolution => CARD_OPTION_REFINE_MCP_SOLUTION,
            Stage2Decision::RetryMcp => CARD_OPTION_RETRY_MCP,
            Stage2Decision::DegradeToSingleProposal => CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
            Stage2Decision::ReplyGrill => CARD_OPTION_REPLY_GRILL,
            Stage2Decision::WrapUpGrill => CARD_OPTION_WRAP_UP_GRILL,
            Stage2Decision::ReturnToGrill => CARD_OPTION_RETURN_TO_GRILL,
            Stage2Decision::RetryStage2Session => CARD_OPTION_RETRY_STAGE2_SESSION,
        }
    }

    /// The decision `option_id` names, if this engine owns it.
    pub fn from_option_id(option_id: &str) -> Option<Self> {
        match option_id {
            CARD_OPTION_CONTINUE_GRILL => Some(Stage2Decision::ContinueGrill),
            CARD_OPTION_FINISH_GRILL => Some(Stage2Decision::FinishGrill),
            CARD_OPTION_REJECT_AND_RE_EXPLORE => Some(Stage2Decision::RejectAndReExplore),
            CARD_OPTION_REFINE_MCP_SOLUTION => Some(Stage2Decision::RefineMcpSolution),
            CARD_OPTION_RETRY_MCP => Some(Stage2Decision::RetryMcp),
            CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL => Some(Stage2Decision::DegradeToSingleProposal),
            CARD_OPTION_REPLY_GRILL => Some(Stage2Decision::ReplyGrill),
            CARD_OPTION_WRAP_UP_GRILL => Some(Stage2Decision::WrapUpGrill),
            CARD_OPTION_RETURN_TO_GRILL => Some(Stage2Decision::ReturnToGrill),
            CARD_OPTION_RETRY_STAGE2_SESSION => Some(Stage2Decision::RetryStage2Session),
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
    mcp: Option<Arc<BlindMcpClient>>,
    events: Option<Arc<EventBus>>,
}

impl WorkflowEngine {
    /// Build an engine over `db`, delivering directives through `gateway` and solving blind
    /// proposals through `mcp`.
    pub fn new(db: Db, gateway: Arc<WorkerGateway>, mcp: BlindMcpClient) -> Self {
        Self {
            db,
            gateway,
            mcp: Some(Arc::new(mcp)),
            events: None,
        }
    }

    /// Build an engine with no `solution-mcp` client attached.
    ///
    /// Stage 1 (`BaselineScanned`), `fast_track = true` briefs, and non-MCP Stage 2 steps
    /// (`RejectAndReExplore`, `DegradeToSingleProposal`, `RetryStage2Session`, `Stage2Failed`)
    /// all run without an external client; only steps that actually call `solution-mcp` answer
    /// [`HubError::Stage2EngineUnavailable`].
    pub fn without_mcp(db: Db, gateway: Arc<WorkerGateway>) -> Self {
        Self {
            db,
            gateway,
            mcp: None,
            events: None,
        }
    }

    /// Attach the SSE [`EventBus`] so background Stage 2.2 polling publishes
    /// `Stage2SubstateChanged` / `AttentionCardCreated` when `solution-mcp` completes or degrades.
    pub fn with_events(mut self, events: Arc<EventBus>) -> Self {
        self.events = Some(events);
        self
    }

    /// Whether a `solution-mcp` client is attached to this engine.
    pub fn has_mcp(&self) -> bool {
        self.mcp.is_some()
    }

    fn require_mcp(&self) -> Result<&BlindMcpClient, HubError> {
        self.mcp.as_deref().ok_or(HubError::Stage2EngineUnavailable)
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
        if brief.brief_id.trim().is_empty() {
            return Err(HubError::InvalidRequest(
                "a brief needs a non-empty brief_id".to_string(),
            ));
        }
        if head_commit_sha.trim().is_empty() {
            return Err(HubError::InvalidRequest(
                "a brief needs a non-empty head_commit_sha".to_string(),
            ));
        }
        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        let worker_id = project
            .worker_id
            .clone()
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;
        if self.db.brief(&brief.brief_id).await?.is_some() {
            return Err(HubError::DuplicateBrief(brief.brief_id.clone()));
        }

        // `briefs.stage` starts at `Specify` inside `insert_brief` (ADR-0011). `projects.current_stage`
        // is a derived overview field, so we advance it out of `Discuss` on the first brief and
        // never block a second concurrent brief when the project is already in `Specify`,
        // `Implement`, or `Accept`.
        if project.current_stage == WorkflowStage::Discuss {
            project
                .current_stage
                .can_transition_to(WorkflowStage::Specify)?;
            self.db
                .set_project_stage(&brief.project_id, WorkflowStage::Specify)
                .await?;
        }

        self.db
            .insert_brief(brief, &Stage2SubState::WorkerExploring, head_commit_sha)
            .await?;

        Ok(self
            .gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
                    brief: brief.clone(),
                    proposal_round: 1,
                    target_branch: project.default_target_branch,
                    mode: Stage2GrillDispatchMode::Initial,
                    chat_history: Vec::new(),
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
            WorkerEvent::Stage2GrillTurnCompleted(event) => {
                self.on_stage2_grill_turn_completed(event).await
            }
            WorkerEvent::Stage2WrapUpCompleted(event) => {
                self.on_stage2_wrap_up_completed(event).await
            }
            WorkerEvent::Stage2CompareCompleted(event) => {
                match self.on_stage2_compare_completed(event).await? {
                    Some(card) => Ok(Stage2Reply::with_card(card)),
                    // A re-delivered report opens no second gate.
                    None => Ok(Stage2Reply::idle()),
                }
            }
            WorkerEvent::Stage2Failed(event) => self.on_stage2_failed(event).await,
            _ => Ok(Stage2Reply::idle()),
        }
    }

    /// Stage 2.1 finished: claim the round, then start (or skip) Stage 2.2.
    ///
    /// In standard mode the claim moves the brief `WorkerExploring → McpSolving` and
    /// [`BlindMcpClient::submit_blind_solution`] is called with the brief and the sanitized facts
    /// only. In `fast_track` mode the Worker synthesizes from its own proposal, so the engine
    /// dispatches `DispatchCompare` with no `mcp_proposal`; the brief stays in `WorkerExploring`
    /// until the report arrives, because the matrix deliberately has no
    /// `WorkerExploring → WorkerComparing` edge.
    ///
    /// The claim is the conditional write of the round's own artifacts
    /// ([`crate::db::Db::claim_stage2_explore`]), not the sub-state: in `fast_track` the sub-state
    /// does not change, so a re-delivered upload would otherwise be indistinguishable from a first
    /// one and would dispatch a second `DispatchCompare`.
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
            // The round already left exploration, so this delivery carries nothing new.
            return Ok(Stage2Reply::idle());
        }
        let existing_round = self
            .db
            .stage2_round(&brief.brief_id, event.proposal_round)
            .await?;
        let grill_round = existing_round.as_ref().map_or(1, |row| row.grill_round);
        let ledger = merge_grill_ledger(existing_round.and_then(|row| row.grill_ledger), event);

        if !brief.fast_track || !event.grill_questions.is_empty() {
            let card = stage2_grill_card(
                &brief,
                event.proposal_round,
                grill_round,
                &event.grill_questions,
                &ledger,
            );
            let recorded = self
                .db
                .record_stage2_grill_round(
                    &brief.brief_id,
                    event.proposal_round,
                    &event.repo_facts,
                    &event.worker_proposal,
                    &event.grill_questions,
                    &ledger,
                    event.domain_doc_draft.as_ref(),
                    &card,
                )
                .await?;
            return Ok(if recorded {
                Stage2Reply::with_card(card)
            } else {
                Stage2Reply::idle()
            });
        }

        let mcp = if brief.fast_track {
            None
        } else {
            Some(self.require_mcp()?)
        };

        let ledger_opt = (!ledger.exposed_files.is_empty()
            || !ledger.qa_history.is_empty()
            || !ledger.commander_notes.is_empty())
        .then_some(&ledger);

        let claim = self
            .db
            .claim_stage2_explore(Stage2ExploreClaim {
                brief_id: &brief.brief_id,
                round: event.proposal_round,
                fast_track: brief.fast_track,
                repo_facts: &event.repo_facts,
                worker_proposal: &event.worker_proposal,
                grill_ledger: ledger_opt,
                domain_doc_draft: event.domain_doc_draft.as_ref(),
            })
            .await?;
        match claim {
            ExploreClaim::Claimed => {}
            // A re-delivery, or another driver that reached the round first.
            ExploreClaim::Replayed | ExploreClaim::LostRace => return Ok(Stage2Reply::idle()),
        }

        if brief.fast_track {
            self.dispatch_compare(&brief, event.proposal_round, None)
                .await?;
            return Ok(Stage2Reply::idle());
        }

        match mcp
            .expect("standard mode verified solution-mcp availability above")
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
        let (reply, _) = self
            .finish_blind_solution_inner(brief_id, round, ticket)
            .await?;
        Ok(reply)
    }

    async fn finish_blind_solution_inner(
        &self,
        brief_id: &str,
        round: u32,
        ticket: &McpJobTicket,
    ) -> Result<(Stage2Reply, Option<(String, Stage2SubState)>), HubError> {
        let mcp = self.require_mcp()?;
        let Some(brief) = self.db.brief(brief_id).await? else {
            return Ok((Stage2Reply::idle(), None));
        };
        if brief.active_round != round || brief.stage2_substate != Stage2SubState::McpSolving {
            return Ok((Stage2Reply::idle(), None));
        }

        let outcome = mcp.await_blind_solution(ticket).await;

        // The wait can be minutes long, so the round may have been superseded meanwhile.
        let Some(brief) = self.db.brief(brief_id).await? else {
            return Ok((Stage2Reply::idle(), None));
        };
        if brief.active_round != round || brief.stage2_substate != Stage2SubState::McpSolving {
            return Ok((Stage2Reply::idle(), None));
        }

        match outcome {
            Ok(mcp_proposal) => {
                // Directive first, state second (see `reject_and_re_explore`): a comparison session
                // that arrives twice is bounded to the round it names, while a round stuck in
                // `WorkerComparing` with no session behind it has no recovery path at all.
                self.dispatch_compare(&brief, round, Some(mcp_proposal.clone()))
                    .await?;
                if !self
                    .db
                    .begin_stage2_comparison(brief_id, round, &mcp_proposal)
                    .await?
                {
                    return Ok((Stage2Reply::idle(), None));
                }
                Ok((
                    Stage2Reply::idle(),
                    Some((brief.project_id, Stage2SubState::WorkerComparing)),
                ))
            }
            Err(error) => {
                let project_id = brief.project_id.clone();
                let reply = self.degrade(brief_id, round, &error).await?;
                let transitioned = reply
                    .card
                    .as_ref()
                    .map(|_| (project_id, Stage2SubState::FailedDegraded));
                Ok((reply, transitioned))
            }
        }
    }

    /// Degrade a brief left in `McpSolving` on Hub startup when `solution-mcp` is unavailable or
    /// the job id was never recorded.
    pub(crate) async fn degrade_on_boot(
        &self,
        brief_id: &str,
        round: u32,
        detail: &str,
    ) -> Result<Option<AttentionCard>, HubError> {
        let reply = self.degrade_with_detail(brief_id, round, detail).await?;
        Ok(reply.card)
    }

    /// Drive a pending [`Stage2Step`] in the background, the way the Hub runtime does.
    ///
    /// When an [`EventBus`] is attached via [`Self::with_events`], completing or degrading the
    /// external job publishes `Stage2SubstateChanged` and (on degradation) `AttentionCardCreated`
    /// so `panel-web` advances without a page reload.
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
            match engine
                .finish_blind_solution_inner(&brief_id, proposal_round, &ticket)
                .await
            {
                Ok((reply, transitioned)) => {
                    if let Some(events) = &engine.events {
                        if let Some(card) = reply.card {
                            let scored = crate::attention_ranker::AttentionRanker::default()
                                .score_card(card, &std::collections::BTreeMap::new(), now_ms());
                            events.publish(HubEvent::AttentionCardCreated { card: scored });
                        }
                        if let Some((project_id, to)) = transitioned {
                            events.publish(HubEvent::Stage2SubstateChanged {
                                brief_id,
                                project_id,
                                proposal_round,
                                from: Stage2SubState::McpSolving,
                                to,
                            });
                        }
                    }
                }
                Err(error) => {
                    eprintln!(
                        "panel-hub: background Stage 2.2 driver failed for `{brief_id}` round {proposal_round}: {error}"
                    );
                }
            }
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
        // A round that actually received a blind `McpProposal` cannot claim single-proposal
        // degradation to skip steelman/reality checks.
        if report.degraded_single_proposal {
            let has_mcp = self
                .db
                .stage2_round(&brief.brief_id, event.proposal_round)
                .await?
                .and_then(|row| row.mcp_proposal)
                .is_some();
            if has_mcp {
                return Err(HubError::ReportMismatch {
                    brief_id: brief.brief_id.clone(),
                    round: event.proposal_round,
                });
            }
        }

        // Order matters: the state machine decides first, then the bias invariants, then the
        // write. A rejected report therefore leaves no trace in `stage2_rounds`.
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WaitDecision, brief.fast_track)?;
        report.validate()?;

        // Carry forward Stage 2.1's `domain_doc_draft` when Stage 2.3 leaves it unset.
        let mut stored_report = report.clone();
        if stored_report.domain_doc_draft.is_none() {
            if let Some(existing) = self
                .db
                .stage2_round(&brief.brief_id, event.proposal_round)
                .await?
                .and_then(|row| row.domain_doc_draft)
            {
                stored_report.domain_doc_draft = Some(existing);
            }
        }

        // The report, the transition and the gate card are one transaction: a report recorded
        // without its card would sit in `WaitDecision` forever, because every later delivery of it
        // is a replay.
        let card = stage2_spec_gate_card(&brief, event.proposal_round, &stored_report);
        if !self
            .db
            .complete_stage2_comparison(
                &brief.brief_id,
                event.proposal_round,
                brief.stage2_substate,
                &stored_report,
                &card,
            )
            .await?
        {
            return Ok(None);
        }
        Ok(Some(card))
    }

    /// Resolve an `AttentionCard` this engine owns.
    ///
    /// Handles `Reject & Re-Explore`, `Refine MCP Solution`, `Retry MCP`,
    /// `Degrade to Single-Proposal DAG`, and `Retry Stage 2 Session`. Any other option — including
    /// `Approve & Freeze Spec`, which belongs to `M2-T4` — is refused with
    /// [`HubError::DecisionNotOwned`] instead of being silently ignored.
    ///
    /// `Refine MCP Solution` and `Reject & Re-Explore` both start round `+ 1` and both supersede the
    /// previous round's cards; a rejection re-explores (`DispatchExplore`), a refinement only
    /// re-runs the blind external proposal, which has no directive of its own and therefore reaches
    /// the Worker as a `DecisionReply` plus the later `DispatchCompare` for the new round.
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
            Stage2Decision::ContinueGrill => self.continue_grill(&card, resolution).await?,
            Stage2Decision::FinishGrill => self.finish_grill(&card, resolution).await?,
            Stage2Decision::RejectAndReExplore => {
                self.reject_and_re_explore(&card, resolution).await?
            }
            Stage2Decision::RefineMcpSolution => {
                self.refine_mcp_solution(&card, resolution).await?
            }
            Stage2Decision::RetryMcp => self.retry_mcp(&card, resolution).await?,
            Stage2Decision::DegradeToSingleProposal => {
                self.degrade_to_single_proposal(&card, resolution).await?
            }
            Stage2Decision::ReplyGrill => self.reply_grill(&card, resolution).await?,
            Stage2Decision::WrapUpGrill => self.wrap_up_grill(&card, resolution).await?,
            Stage2Decision::ReturnToGrill => self.return_to_grill(&card, resolution).await?,
            Stage2Decision::RetryStage2Session => {
                self.retry_stage2_session(&card, resolution).await?
            }
        };
        Ok(Stage2Reply {
            decision: Some(decision),
            ..reply
        })
    }

    /// A Stage 2 session failed and the Commander has to be told.
    ///
    /// Two shapes, because the M1 matrix only admits `McpSolving → FailedDegraded`:
    ///
    /// * a failure while `solution-mcp` is solving degrades the round exactly like a failed job
    ///   (atomic transition plus `DegradedRecovery` card);
    /// * a failure while the Worker was exploring or comparing cannot legally reach
    ///   `FailedDegraded`, so the sub-state is left alone and the card offers `Retry Stage 2
    ///   Session` (re-dispatch the lost step) or `Reject & Re-Explore` (`round + 1`).
    ///
    /// Either way the failure is never silent: `wire.rs` documents `Stage2Failed` as "needs a
    /// Commander decision", and a brief parked without a card would wait forever.
    pub async fn on_stage2_failed(
        &self,
        event: &Stage2FailedEvent,
    ) -> Result<Stage2Reply, HubError> {
        let Some(brief) = self
            .active_brief(&event.brief_id, event.proposal_round)
            .await?
        else {
            return Ok(Stage2Reply::idle());
        };

        if brief.stage2_substate == Stage2SubState::McpSolving {
            return self
                .degrade_with_detail(&brief.brief_id, event.proposal_round, &event.error)
                .await;
        }

        let card = stage2_session_failure_card(&brief, event.proposal_round, event);
        self.db.insert_attention_card(&card).await?;
        Ok(Stage2Reply::with_card(card))
    }

    // -- internals ---------------------------------------------------------

    /// Submit Commander answers for the current `/grill-with-docs` round and dispatch another
    /// exploration round (`WaitGrillAnswer -> WorkerExploring`) carrying the accumulated ledger.
    async fn continue_grill(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, previous) = self.round_of(card).await?;
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WorkerExploring, brief.fast_track)?;
        let row = round_artifact(&brief, round, previous, "stage2_rounds row")?;
        let head_commit_sha = head_commit_sha(&brief, round, Some(&row))?;
        let mut ledger = row.grill_ledger.unwrap_or_default();
        append_grill_answers(
            &mut ledger,
            row.grill_round,
            &row.grill_questions,
            resolution,
        );
        let next_grill_round = row.grill_round.saturating_add(1);

        let worker_id = self.project_worker(&brief.project_id).await?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchExplore(DispatchExploreCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: round,
                    head_commit_sha,
                    grill_round: next_grill_round,
                    grill_ledger: Some(ledger.clone()),
                }),
            )
            .await?;

        let continued = self
            .db
            .continue_stage2_grill(
                &brief.brief_id,
                round,
                next_grill_round,
                &ledger,
                resolution,
                now_ms(),
            )
            .await?;
        if !continued {
            return Err(self.stale(&brief, round));
        }
        Ok(Stage2Reply::idle())
    }

    /// Stage 2 (`ADR-0020`): one conversational `/grill-with-docs` turn finished.
    pub async fn on_stage2_grill_turn_completed(
        &self,
        event: &Stage2GrillTurnCompletedEvent,
    ) -> Result<Stage2Reply, HubError> {
        let Some(brief) = self
            .active_brief(&event.brief_id, event.proposal_round)
            .await?
        else {
            return Ok(Stage2Reply::idle());
        };
        if brief.stage2_substate == Stage2SubState::WaitGrillAnswer {
            return Ok(Stage2Reply::idle());
        }
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WaitGrillAnswer, brief.fast_track)?;

        let turn = Stage2ChatTurn {
            turn_index: event.turn_index,
            role: Stage2ChatRole::Assistant,
            content: event.assistant_message.clone(),
            created_at_ms: now_ms(),
            rolled_back_paths: event.rolled_back_paths.clone(),
        };
        let Some(_turns) = self
            .db
            .record_stage2_grill_turn(&event.brief_id, event.proposal_round, turn)
            .await?
        else {
            return Ok(Stage2Reply::idle());
        };

        self.db
            .supersede_brief_stage2_cards(&event.brief_id)
            .await?;
        let card = stage2_conversational_grill_card(
            &brief,
            event.proposal_round,
            event.turn_index,
            &event.assistant_message,
        );
        self.db.insert_attention_card(&card).await?;
        Ok(Stage2Reply::with_card(card))
    }

    /// Stage 2 (`ADR-0020`): wrap-up finished and produced a read-only `Stage2SpecSnapshot`.
    pub async fn on_stage2_wrap_up_completed(
        &self,
        event: &Stage2WrapUpCompletedEvent,
    ) -> Result<Stage2Reply, HubError> {
        let Some(brief) = self
            .active_brief(&event.brief_id, event.proposal_round)
            .await?
        else {
            return Ok(Stage2Reply::idle());
        };
        if brief.stage2_substate == Stage2SubState::WaitDecision {
            return Ok(Stage2Reply::idle());
        }
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WaitDecision, brief.fast_track)?;

        let advanced = self
            .db
            .record_stage2_wrap_up_snapshot(&event.brief_id, event.proposal_round, &event.snapshot)
            .await?;
        if !advanced {
            return Ok(Stage2Reply::idle());
        }

        self.db
            .supersede_brief_stage2_cards(&event.brief_id)
            .await?;
        let card = stage2_snapshot_gate_card(&brief, event.proposal_round, &event.snapshot);
        self.db.insert_attention_card(&card).await?;
        Ok(Stage2Reply::with_card(card))
    }

    async fn reply_grill(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let message = resolution.note.trim();
        if message.is_empty() {
            return Err(HubError::MissingDecisionNote {
                card_id: card.card_id.clone(),
                option_id: CARD_OPTION_REPLY_GRILL,
            });
        }
        let (brief, round, _) = self.round_of(card).await?;
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WorkerExploring, brief.fast_track)?;
        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        let worker_id = project
            .worker_id
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;

        let Some(turns) = self
            .db
            .reply_stage2_grill_turn(
                &brief.brief_id,
                round,
                message,
                now_ms(),
                resolution,
                now_ms(),
            )
            .await?
        else {
            return Err(self.stale(&brief, round));
        };

        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: round,
                    target_branch: project.default_target_branch,
                    mode: Stage2GrillDispatchMode::CommanderReply {
                        message: message.to_string(),
                    },
                    chat_history: turns,
                }),
            )
            .await?;
        Ok(Stage2Reply::idle())
    }

    async fn wrap_up_grill(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, _) = self.round_of(card).await?;
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WrappingUp, brief.fast_track)?;
        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        let worker_id = project
            .worker_id
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;

        let note = {
            let trimmed = resolution.note.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let Some(turns) = self
            .db
            .start_stage2_wrap_up(
                &brief.brief_id,
                round,
                note.as_deref(),
                now_ms(),
                resolution,
                now_ms(),
            )
            .await?
        else {
            return Err(self.stale(&brief, round));
        };

        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: round,
                    target_branch: project.default_target_branch,
                    mode: Stage2GrillDispatchMode::WrapUp { note },
                    chat_history: turns,
                }),
            )
            .await?;
        Ok(Stage2Reply::idle())
    }

    async fn return_to_grill(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let feedback = resolution.note.trim();
        if feedback.is_empty() {
            return Err(HubError::MissingDecisionNote {
                card_id: card.card_id.clone(),
                option_id: CARD_OPTION_RETURN_TO_GRILL,
            });
        }
        let (brief, round, _) = self.round_of(card).await?;
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WorkerExploring, brief.fast_track)?;
        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        let worker_id = project
            .worker_id
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;

        let Some(turns) = self
            .db
            .return_stage2_snapshot_to_grill(
                &brief.brief_id,
                round,
                feedback,
                now_ms(),
                resolution,
                now_ms(),
            )
            .await?
        else {
            return Err(self.stale(&brief, round));
        };

        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: round,
                    target_branch: project.default_target_branch,
                    mode: Stage2GrillDispatchMode::ReviseFromDecision {
                        feedback: feedback.to_string(),
                    },
                    chat_history: turns,
                }),
            )
            .await?;
        Ok(Stage2Reply::idle())
    }

    /// Re-dispatch `DispatchStage2Grill` on Worker reconnect when a brief is in
    /// `WorkerExploring` or `WrappingUp` and its `stage2-grill-...` session is absent.
    pub async fn recover_lost_stage2_grill_sessions(
        &self,
        worker_id: &str,
        active_sessions: &[ActiveSessionReport],
        already_reenqueued: &[HubCommandEnvelope],
    ) -> Result<Vec<HubCommandEnvelope>, HubError> {
        let candidates = self
            .db
            .active_stage2_grill_briefs_for_worker(worker_id)
            .await?;
        let mut recovered = Vec::new();
        for (brief, target_branch) in candidates {
            let round = brief.active_round;
            let expected_sid = format!("stage2-grill-{}-r{}", brief.brief_id, round);
            let is_active = active_sessions.iter().any(|s| {
                s.session_id == expected_sid
                    || (s.scope == SessionScope::ManagedStage2
                        && s.brief_id.as_deref() == Some(brief.brief_id.as_str())
                        && s.proposal_round == Some(round))
            });
            if is_active {
                continue;
            }
            let already_queued = already_reenqueued.iter().any(|env| {
                matches!(
                    &env.command,
                    HubCommand::DispatchStage2Grill(cmd)
                        if cmd.brief.brief_id == brief.brief_id && cmd.proposal_round == round
                )
            });
            if already_queued {
                continue;
            }
            let chat_history = self
                .db
                .stage2_round(&brief.brief_id, round)
                .await?
                .map(|r| r.chat_turns)
                .unwrap_or_default();
            let mode = if brief.stage2_substate == Stage2SubState::WrappingUp {
                Stage2GrillDispatchMode::WrapUp { note: None }
            } else if let Some(last_commander) = chat_history
                .iter()
                .rev()
                .find(|t| t.role == Stage2ChatRole::Commander)
            {
                Stage2GrillDispatchMode::CommanderReply {
                    message: last_commander.content.clone(),
                }
            } else {
                Stage2GrillDispatchMode::Initial
            };
            let env = self
                .gateway
                .enqueue_command(
                    worker_id,
                    Some(&brief.project_id),
                    HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
                        brief: brief.requirement,
                        proposal_round: round,
                        target_branch,
                        mode,
                        chat_history,
                    }),
                )
                .await?;
            recovered.push(env);
        }
        Ok(recovered)
    }

    /// Finalize the `/grill-with-docs` Q&A ledger and proceed to blind MCP (`McpSolving`) or
    /// fast-track comparison (`WorkerComparing`).
    async fn finish_grill(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, previous) = self.round_of(card).await?;
        let next = if brief.fast_track {
            Stage2SubState::WorkerComparing
        } else {
            Stage2SubState::McpSolving
        };
        brief
            .stage2_substate
            .can_transition_to(next, brief.fast_track)?;
        let row = round_artifact(&brief, round, previous, "stage2_rounds row")?;
        let repo_facts = round_artifact(&brief, round, row.repo_facts.clone(), "repo_facts")?;
        let mut ledger = row.grill_ledger.unwrap_or_default();
        append_grill_answers(
            &mut ledger,
            row.grill_round,
            &row.grill_questions,
            resolution,
        );

        let mcp = if brief.fast_track {
            None
        } else {
            Some(self.require_mcp()?)
        };

        let finished = self
            .db
            .finish_stage2_grill(&brief.brief_id, round, next, &ledger, resolution, now_ms())
            .await?;
        if !finished {
            return Err(self.stale(&brief, round));
        }

        if brief.fast_track {
            self.dispatch_compare(&brief, round, None).await?;
            return Ok(Stage2Reply::idle());
        }

        let clarified_constraints = format_clarified_constraints(&ledger);
        match mcp
            .expect("standard mode verified solution-mcp availability above")
            .submit_blind_solution_with_constraints(
                &brief.requirement,
                &repo_facts,
                &clarified_constraints,
            )
            .await
        {
            Ok(ticket) => {
                self.db
                    .record_mcp_task(&brief.brief_id, round, &ticket.task_id)
                    .await?;
                Ok(Stage2Reply::awaiting(Stage2Step::AwaitingBlindSolution {
                    brief_id: brief.brief_id,
                    proposal_round: round,
                    ticket,
                }))
            }
            Err(error) => self.degrade(&brief.brief_id, round, &error).await,
        }
    }

    /// `round + 1` with a fresh exploration: the previous round's card is superseded and
    /// `DispatchExplore` is enqueued for the new round.
    async fn reject_and_re_explore(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, previous) = self.round_of(card).await?;
        let next_round = round + 1;
        let head_commit_sha = head_commit_sha(&brief, round, previous.as_ref())?;

        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WorkerExploring, brief.fast_track)?;

        // Directive first, then the round advance in one transaction. If the transaction fails the
        // Commander's card is still `Open`, so re-deciding re-dispatches; the reverse order would
        // leave round `+ 1` recorded with no Worker ever told to explore it, and re-deciding would
        // die at `HubError::CardNotOpen`.
        let worker_id = self.project_worker(&brief.project_id).await?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchExplore(DispatchExploreCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: next_round,
                    head_commit_sha: head_commit_sha.clone(),
                    grill_round: 1,
                    grill_ledger: previous.as_ref().and_then(|row| row.grill_ledger.clone()),
                }),
            )
            .await?;

        let advanced = self
            .db
            .advance_stage2_round(Stage2RoundAdvance {
                brief_id: &brief.brief_id,
                from_round: round,
                expected: brief.stage2_substate,
                next: Stage2SubState::WorkerExploring,
                next_round,
                head_commit_sha: &head_commit_sha,
                carried: None,
                resolution: Some(resolution),
                resolved_at_ms: now_ms(),
            })
            .await?;
        if !advanced {
            return Err(self.stale(&brief, round));
        }
        Ok(Stage2Reply::idle())
    }

    /// `round + 1` that re-runs only the blind external proposal, steered by the Commander's
    /// feedback and Stage 2.3's code-backed constraints. The Worker's own proposal and the
    /// sanitized facts carry over.
    ///
    /// No `DecisionReply` is enqueued: Stage 2.3 has already completed and no Worker waiter is
    /// parked on this gate. The Worker learns of round `+ 1` when Stage 2.2 finishes and enqueues
    /// `DispatchCompare(proposal_round = round + 1)`.
    async fn refine_mcp_solution(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let mcp = self.require_mcp()?;
        let (brief, round, previous) = self.round_of(card).await?;
        let next_round = round + 1;

        let previous = previous.as_ref();
        let previous_task_id = round_artifact(
            &brief,
            round,
            previous.and_then(|previous| previous.mcp_task_id.clone()),
            "mcp_task_id",
        )?;
        let repo_facts = round_artifact(
            &brief,
            round,
            previous.and_then(|previous| previous.repo_facts.clone()),
            "repo_facts",
        )?;
        let worker_proposal = round_artifact(
            &brief,
            round,
            previous.and_then(|previous| previous.worker_proposal.clone()),
            "worker_proposal",
        )?;
        let head_commit_sha = head_commit_sha(&brief, round, previous)?;

        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::McpSolving, brief.fast_track)?;

        let carried_grill = previous.and_then(|previous| previous.grill_ledger.as_ref());
        let carried_draft = previous.and_then(|previous| previous.domain_doc_draft.as_ref());

        // One transaction: `active_round = round + 1`, the new round row with the Worker's side
        // carried over, and the previous round's open cards superseded.
        let advanced = self
            .db
            .advance_stage2_round(Stage2RoundAdvance {
                brief_id: &brief.brief_id,
                from_round: round,
                expected: brief.stage2_substate,
                next: Stage2SubState::McpSolving,
                next_round,
                head_commit_sha: &head_commit_sha,
                carried: Some(CarriedStage2Explore {
                    repo_facts: &repo_facts,
                    worker_proposal: &worker_proposal,
                    grill_ledger: carried_grill,
                    domain_doc_draft: carried_draft,
                }),
                resolution: Some(resolution),
                resolved_at_ms: now_ms(),
            })
            .await?;
        if !advanced {
            return Err(self.stale(&brief, round));
        }

        // The refinement re-uses the previous job on the `solution-mcp` side, so the only things
        // that cross the boundary are an existing task id, the feedback, and the constraints the
        // Worker established in Stage 2.3 (`reality_checks` / `rejected_from_mcp`).
        let feedback = resolution.note.clone();
        let conflict_constraints = previous
            .and_then(|previous| previous.comparison_report.as_ref())
            .map(extract_conflict_constraints)
            .unwrap_or_default();

        match mcp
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
        let mcp = self.require_mcp()?;
        let (brief, round, previous) = self.round_of(card).await?;
        let repo_facts = round_artifact(
            &brief,
            round,
            previous
                .as_ref()
                .and_then(|previous| previous.repo_facts.clone()),
            "repo_facts",
        )?;

        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::McpSolving, brief.fast_track)?;

        // The Commander's card is closed in the same transaction that re-enters `McpSolving`, so a
        // retry that degrades again opens exactly one recovery card instead of leaving two open.
        if !self
            .db
            .resolve_stage2_decision(
                &brief.brief_id,
                round,
                brief.stage2_substate,
                Stage2SubState::McpSolving,
                resolution,
                now_ms(),
            )
            .await?
        {
            return Err(self.stale(&brief, round));
        }

        let clarified_constraints = previous
            .as_ref()
            .and_then(|row| row.grill_ledger.as_ref())
            .map(format_clarified_constraints)
            .unwrap_or_default();
        match mcp
            .submit_blind_solution_with_constraints(
                &brief.requirement,
                &repo_facts,
                &clarified_constraints,
            )
            .await
        {
            Ok(ticket) => {
                self.db
                    .record_mcp_task(&brief.brief_id, round, &ticket.task_id)
                    .await?;
                Ok(Stage2Reply::awaiting(Stage2Step::AwaitingBlindSolution {
                    brief_id: brief.brief_id,
                    proposal_round: round,
                    ticket,
                }))
            }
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

        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::WorkerComparing, brief.fast_track)?;

        // Directive first, then the transition and the card resolution in one transaction.
        self.dispatch_compare(&brief, round, None).await?;
        if !self
            .db
            .resolve_stage2_decision(
                &brief.brief_id,
                round,
                brief.stage2_substate,
                Stage2SubState::WorkerComparing,
                resolution,
                now_ms(),
            )
            .await?
        {
            return Err(self.stale(&brief, round));
        }
        Ok(Stage2Reply::idle())
    }

    /// Re-dispatch the round's current Stage 2 directive, for the `Retry Stage 2 Session` option.
    ///
    /// A failed 2.1/2.3 session has no legal edge to `FailedDegraded` (the matrix only allows
    /// `McpSolving → FailedDegraded`), so its recovery card re-runs the step the Worker lost
    /// instead of pretending the round can be degraded.
    async fn retry_stage2_session(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Stage2Reply, HubError> {
        let (brief, round, _) = self.round_of(card).await?;
        // Only a session-failure card offers this option, so the check is defensive: it fires when
        // the round moved on between the card being read and the decision being applied, instead of
        // re-dispatching a step the round has already left.
        match brief.stage2_substate {
            Stage2SubState::WorkerExploring
            | Stage2SubState::WrappingUp
            | Stage2SubState::WorkerComparing => {}
            other => {
                return Err(HubError::Stage2SessionNotRetryable {
                    brief_id: brief.brief_id.clone(),
                    substate: other.as_str(),
                })
            }
        }

        // The round's directive is rebuilt from the artifacts the round already holds, so a retry
        // re-runs the same step rather than starting a new round.
        if brief.stage2_substate == Stage2SubState::WrappingUp {
            let row = self.db.stage2_round(&brief.brief_id, round).await?;
            let chat_history = row.map(|r| r.chat_turns).unwrap_or_default();
            let project = self
                .db
                .project(&brief.project_id)
                .await?
                .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
            let worker_id = project
                .worker_id
                .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;
            self.gateway
                .enqueue_command(
                    &worker_id,
                    Some(&brief.project_id),
                    HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
                        brief: brief.requirement.clone(),
                        proposal_round: round,
                        target_branch: project.default_target_branch,
                        mode: Stage2GrillDispatchMode::WrapUp { note: None },
                        chat_history,
                    }),
                )
                .await?;
        } else if brief.stage2_substate == Stage2SubState::WorkerExploring {
            let row = self.db.stage2_round(&brief.brief_id, round).await?;
            let row = round_artifact(&brief, round, row, "stage2_rounds row")?;
            if row.worker_proposal.is_none() && row.head_commit_sha.is_some() {
                let project = self
                    .db
                    .project(&brief.project_id)
                    .await?
                    .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
                let worker_id = project
                    .worker_id
                    .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;
                let mode = if let Some(last) = row
                    .chat_turns
                    .iter()
                    .rev()
                    .find(|t| t.role == Stage2ChatRole::Commander)
                {
                    Stage2GrillDispatchMode::CommanderReply {
                        message: last.content.clone(),
                    }
                } else {
                    Stage2GrillDispatchMode::Initial
                };
                self.gateway
                    .enqueue_command(
                        &worker_id,
                        Some(&brief.project_id),
                        HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
                            brief: brief.requirement.clone(),
                            proposal_round: round,
                            target_branch: project.default_target_branch,
                            mode,
                            chat_history: row.chat_turns,
                        }),
                    )
                    .await?;
            } else {
                // Legacy Stage 2.1 retry.
                let head_commit_sha = head_commit_sha(&brief, round, Some(&row))?;
                self.db.clear_stage2_explore(&brief.brief_id, round).await?;
                let worker_id = self.project_worker(&brief.project_id).await?;
                self.gateway
                    .enqueue_command(
                        &worker_id,
                        Some(&brief.project_id),
                        HubCommand::DispatchExplore(DispatchExploreCommand {
                            brief: brief.requirement.clone(),
                            proposal_round: round,
                            head_commit_sha,
                            grill_round: row.grill_round,
                            grill_ledger: row.grill_ledger,
                        }),
                    )
                    .await?;
            }
        } else {
            // A lost comparison session is re-run with the package it already had.
            let mcp_proposal = self
                .db
                .stage2_round(&brief.brief_id, round)
                .await?
                .and_then(|row| row.mcp_proposal);
            self.dispatch_compare(&brief, round, mcp_proposal).await?;
        }

        self.db.resolve_attention_card(resolution, now_ms()).await?;
        Ok(Stage2Reply::idle())
    }

    /// The brief and round a round-scoped card belongs to, plus the round's row when it exists.
    ///
    /// The row is returned as `None` rather than as an empty default: a step that needs an artifact
    /// must name it (`HubError::MissingRoundArtifact`) instead of shipping an empty
    /// `head_commit_sha` to the Worker.
    async fn round_of(
        &self,
        card: &AttentionCard,
    ) -> Result<(BriefRow, u32, Option<Stage2RoundRow>), HubError> {
        let brief_id = card
            .brief_id
            .as_deref()
            .ok_or_else(|| HubError::UnknownBrief(String::new()))?;
        let round = card
            .proposal_round
            .ok_or_else(|| HubError::MissingRoundArtifact {
                brief_id: brief_id.to_string(),
                round: 0,
                missing: "proposal_round",
            })?;
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let row = self.db.stage2_round(&brief.brief_id, round).await?;
        Ok((brief, round, row))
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
        let row = self.db.stage2_round(&brief.brief_id, round).await?;
        let row = round_artifact(brief, round, row, "stage2_rounds row")?;
        let worker_proposal =
            round_artifact(brief, round, row.worker_proposal.clone(), "worker_proposal")?;

        let head_commit_sha = head_commit_sha(brief, round, Some(&row))?;
        let worker_id = self.project_worker(&brief.project_id).await?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchCompare(DispatchCompareCommand {
                    brief: brief.requirement.clone(),
                    proposal_round: round,
                    head_commit_sha,
                    worker_proposal,
                    mcp_proposal,
                    grill_ledger: row.grill_ledger,
                    domain_doc_draft: row.domain_doc_draft,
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
        self.degrade_with_detail(brief_id, round, &error.to_string())
            .await
    }

    /// [`Self::degrade`] for a failure that has no `HubError` of its own (a lost Worker session).
    async fn degrade_with_detail(
        &self,
        brief_id: &str,
        round: u32,
        detail: &str,
    ) -> Result<Stage2Reply, HubError> {
        let Some(brief) = self.db.brief(brief_id).await? else {
            return Ok(Stage2Reply::idle());
        };
        if brief.active_round != round || brief.stage2_substate != Stage2SubState::McpSolving {
            return Ok(Stage2Reply::idle());
        }
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::FailedDegraded, brief.fast_track)?;

        // `McpSolving -> FailedDegraded` and the recovery card are one transaction: a degraded
        // round without its card is a round nothing can recover, because `degrade` only fires from
        // `McpSolving`.
        let card = degraded_recovery_card(&brief, round, detail);
        if !self
            .db
            .begin_stage2_degradation(&brief.brief_id, round, &card)
            .await?
        {
            return Ok(Stage2Reply::idle());
        }
        Ok(Stage2Reply::with_card(card))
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

/// `value`, or [`HubError::MissingRoundArtifact`] naming the piece `(brief_id, round)` lacks.
///
/// A round accumulates its artifacts across several steps, so every step that reads one has the
/// same shape: either the artifact is there, or the round is not ready for this step and the error
/// must say which piece is missing.
fn round_artifact<T>(
    brief: &BriefRow,
    round: u32,
    value: Option<T>,
    missing: &'static str,
) -> Result<T, HubError> {
    value.ok_or_else(|| HubError::MissingRoundArtifact {
        brief_id: brief.brief_id.clone(),
        round,
        missing,
    })
}

/// The commit a round's read-only snapshot worktree detaches at.
///
/// A round without one cannot be dispatched: `DispatchExploreCommand` and
/// `DispatchCompareCommand` carry a non-optional `head_commit_sha`, and shipping `""` would send
/// the Worker to detach at nothing.
fn head_commit_sha(
    brief: &BriefRow,
    round: u32,
    row: Option<&Stage2RoundRow>,
) -> Result<String, HubError> {
    round_artifact(
        brief,
        round,
        row.and_then(|row| row.head_commit_sha.clone()),
        "head_commit_sha",
    )
}

/// The wire name of an attention status, for error messages.
fn status_name(status: AttentionStatus) -> &'static str {
    match status {
        AttentionStatus::Open => "open",
        AttentionStatus::Resolved => "resolved",
        AttentionStatus::Superseded => "superseded",
    }
}

/// Extract code-backed conflict constraints from a Stage 2.3 `ComparisonReport` for
/// `refine_solution`: non-verified `reality_checks` and all `rejected_from_mcp` entries.
fn extract_conflict_constraints(report: &ComparisonReport) -> Vec<String> {
    let mut constraints = Vec::new();
    for check in &report.reality_checks {
        if check.verdict != RealityVerdict::Verified {
            let entry = if check.note.trim().is_empty() {
                format!("{} ({})", check.assumption, check.code_reference)
            } else {
                format!(
                    "{} ({}): {}",
                    check.assumption, check.code_reference, check.note
                )
            };
            constraints.push(entry);
        }
    }
    for rejected in &report.rejected_from_mcp {
        constraints.push(format!(
            "Rejected `{}` ({}): {}",
            rejected.idea, rejected.code_reference, rejected.reason
        ));
    }
    constraints
}

/// The Stage 2 decision package card.
///
/// `downstream_blocked_count` is the ticket count the decision unblocks, which is exactly what the
/// ROI ranker (`M2-T4`) weighs; `priority_score` stays `0.0` here because the ranker owns it.
/// `Refine MCP Solution` is omitted on `fast_track` or degraded single-proposal rounds because no
/// external `solution-mcp` proposal exists to refine.
fn stage2_spec_gate_card(brief: &BriefRow, round: u32, report: &ComparisonReport) -> AttentionCard {
    let ticket_count = report.execution_plan.tickets.len() as u32;
    let open_questions = report
        .open_questions
        .iter()
        .filter(|question| question.mandatory && question.answer.is_none())
        .count();
    let can_refine_mcp =
        !brief.fast_track && !report.degraded_single_proposal && report.mcp_proposal.is_some();

    let mut options = vec![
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
    ];
    if can_refine_mcp {
        options.push(AttentionOption {
            option_id: CARD_OPTION_REFINE_MCP_SOLUTION.to_string(),
            label: "Refine MCP Solution".to_string(),
            description: format!(
                "Re-run only the blind external proposal for round {} with targeted feedback.",
                round + 1
            ),
        });
    }

    let question = if can_refine_mcp {
        format!(
            "Approve the {ticket_count}-ticket DAG ({open_questions} mandatory open question(s) \
             unanswered), send round {round} back for a fresh exploration, or refine the blind \
             external proposal?"
        )
    } else {
        format!(
            "Approve the {ticket_count}-ticket DAG ({open_questions} mandatory open question(s) \
             unanswered), or send round {round} back for a fresh exploration?"
        )
    };

    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: Some(round),
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::Stage2SpecGate,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!("Stage 2 spec gate: {}", brief.requirement.title),
        question,
        options,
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

fn merge_grill_ledger(
    existing: Option<Stage2GrillLedger>,
    event: &Stage2ExploreCompletedEvent,
) -> Stage2GrillLedger {
    let mut ledger = existing.unwrap_or_default();
    for path in event
        .exposed_files
        .iter()
        .chain(event.repo_facts.public_contracts.iter().map(|c| &c.path))
    {
        if !path.trim().is_empty() && !ledger.exposed_files.iter().any(|seen| seen == path) {
            ledger.exposed_files.push(path.clone());
        }
    }
    ledger
}

fn append_grill_answers(
    ledger: &mut Stage2GrillLedger,
    grill_round: u32,
    questions: &[OpenQuestion],
    resolution: &AttentionResolution,
) {
    for question in questions {
        let answer = resolution
            .open_question_answers
            .iter()
            .find(|entry| entry.question_id == question.question_id)
            .map(|entry| entry.answer.clone());
        ledger.qa_history.push(Stage2GrillQaEntry {
            grill_round,
            question_id: question.question_id.clone(),
            question: question.question.clone(),
            options: question.options.clone(),
            answer,
        });
    }
    let note = resolution.note.trim();
    if !note.is_empty() {
        ledger.commander_notes.push(note.to_string());
    }
}

/// Format sanitized `/grill-with-docs` Q&A conclusions and Commander notes for `solution-mcp`,
/// keeping `worker_proposal` strictly excluded.
fn format_clarified_constraints(ledger: &Stage2GrillLedger) -> Vec<String> {
    let mut constraints = Vec::new();
    for entry in &ledger.qa_history {
        let answer = entry
            .answer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(unanswered)");
        constraints.push(format!(
            "[Round {}] Q ({}): {} -> A: {}",
            entry.grill_round, entry.question_id, entry.question, answer
        ));
    }
    for note in &ledger.commander_notes {
        let trimmed = note.trim();
        if !trimmed.is_empty() {
            constraints.push(format!("Commander note: {trimmed}"));
        }
    }
    constraints
}

fn stage2_grill_card(
    brief: &BriefRow,
    round: u32,
    grill_round: u32,
    questions: &[OpenQuestion],
    ledger: &Stage2GrillLedger,
) -> AttentionCard {
    let mandatory_count = questions.iter().filter(|q| q.mandatory).count();
    let exposed_count = ledger.exposed_files.len();
    let next_step = if brief.fast_track {
        "Fast-Track comparison"
    } else {
        "blind MCP solving"
    };
    let question_summary = if questions.is_empty() {
        format!(
            "Exploration round {round}.{grill_round} exposed {exposed_count} file(s) with no open \
             questions. Review the understanding and exposed files, add notes for another grill \
             round, or finalize to proceed to {next_step}."
        )
    } else {
        format!(
            "{} grill question(s) ({mandatory_count} required) across {exposed_count} exposed file(s). \
             Answer and dig deeper, or finalize to proceed to {next_step}.",
            questions.len()
        )
    };
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: Some(round),
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::Stage2Grill,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!(
            "Stage 2 grill (round {round}.{grill_round}): {}",
            brief.requirement.title
        ),
        question: question_summary,
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_CONTINUE_GRILL.to_string(),
                label: "Answer & Continue Grill".to_string(),
                description:
                    "Send answers + exposed files back to Worker for another exploration round."
                        .to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_FINISH_GRILL.to_string(),
                label: "Finalize Grill & Proceed".to_string(),
                description: format!("Lock in the Q&A ledger and advance to {next_step}."),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 1,
            stage_weight: 2.0,
            quick_win_speed: 0.7,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: now_ms(),
        resolved_at_ms: None,
    }
}

/// The card a lost Stage 2.1/2.3 session opens.
///
/// `DegradedRecovery` is the only Stage 2 recovery kind the M1 contract offers, so the card names
/// the failing step in its question and offers only the moves legal from the current sub-state:
/// `WorkerExploring` permits both re-dispatching and starting `round + 1`, whereas
/// `WorkerComparing` has no legal edge to `WorkerExploring` so it only offers
/// `Retry Stage 2 Session`.
fn stage2_session_failure_card(
    brief: &BriefRow,
    round: u32,
    event: &Stage2FailedEvent,
) -> AttentionCard {
    let can_re_explore = brief.stage2_substate == Stage2SubState::WorkerExploring;
    let mut options = vec![AttentionOption {
        option_id: CARD_OPTION_RETRY_STAGE2_SESSION.to_string(),
        label: "Retry Stage 2 Session".to_string(),
        description: "Re-dispatch this round's exploration or comparison session.".to_string(),
    }];
    if can_re_explore {
        options.push(AttentionOption {
            option_id: CARD_OPTION_REJECT_AND_RE_EXPLORE.to_string(),
            label: "Reject & Re-Explore".to_string(),
            description: format!("Re-explore the requirement in round {}.", round + 1),
        });
    }
    let question = if can_re_explore {
        format!(
            "The Stage 2 session for `{}` failed while `{}`: {}. Re-run that step, or re-explore \
             the requirement in round {} with the Commander's constraints?",
            brief.requirement.title,
            event.substate.as_str(),
            event.error,
            round + 1
        )
    } else {
        format!(
            "The Stage 2 session for `{}` failed while `{}`: {}. Re-run the comparison session?",
            brief.requirement.title,
            event.substate.as_str(),
            event.error,
        )
    };
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: Some(round),
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::DegradedRecovery,
        tier: if options.len() >= 2 {
            AttentionTier::TierOne
        } else {
            AttentionTier::TierTwo
        },
        status: AttentionStatus::Open,
        title: format!(
            "Stage 2 `{}` session failed on round {round}",
            event.substate.as_str()
        ),
        question,
        options,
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

/// The `FailedDegraded` recovery card: retry the external proposal, or go single-proposal.
fn degraded_recovery_card(brief: &BriefRow, round: u32, detail: &str) -> AttentionCard {
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: Some(round),
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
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

fn stage2_conversational_grill_card(
    brief: &BriefRow,
    round: u32,
    turn_index: u32,
    assistant_message: &str,
) -> AttentionCard {
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: Some(round),
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::Stage2Grill,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!(
            "Stage 2 `/grill-with-docs`（第 {turn_index} 轮）：{}",
            brief.requirement.title
        ),
        question: assistant_message.to_string(),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_REPLY_GRILL.to_string(),
                label: "发送回复（继续讨论）".to_string(),
                description: "向持久 Stage 2 会话发送自然语言回复并继续探索。".to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_WRAP_UP_GRILL.to_string(),
                label: "确认收尾（生成 Spec 与工票）".to_string(),
                description: "定稿领域文档并生成 `.scratch/<brief_id>/spec.md` 与 `issues/*.md`。"
                    .to_string(),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 1,
            stage_weight: 2.0,
            quick_win_speed: 0.7,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: now_ms(),
        resolved_at_ms: None,
    }
}

fn stage2_snapshot_gate_card(
    brief: &BriefRow,
    round: u32,
    snapshot: &Stage2SpecSnapshot,
) -> AttentionCard {
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: Some(round),
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::Stage2SpecGate,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!(
            "Stage 2 Spec 审阅冻结（共 {} 张工票）：{}",
            snapshot.tickets.len(),
            brief.requirement.title
        ),
        question: format!(
            "已落盘 `{}` 与 {} 张工票（分支 `{}`）。请审阅 Spec 全文、工票列表及领域文档变更后决定是否冻结启动 Stage 3。",
            snapshot.spec_path,
            snapshot.tickets.len(),
            snapshot.integration_branch
        ),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_APPROVE_AND_FREEZE.to_string(),
                label: "确认冻结，启动 Stage 3 实现".to_string(),
                description: "冻结 Spec 与工票并在 IntegrationWorktree 原地启动 Stage 3。".to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_RETURN_TO_GRILL.to_string(),
                label: "退回智能体修改".to_string(),
                description: "携带修改意见退回持久 Grill 会话修订 spec.md、工票或领域文档。".to_string(),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: snapshot.tickets.len() as u32,
            stage_weight: 3.0,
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
#[cfg(test)]
mod tests {
    //! Stage 2 workflow tests, one per acceptance criterion of ticket 06.
    //!
    //! Every test drives the engine through its public surface and then reads the Hub's own rows —
    //! `briefs.stage2_substate`, `briefs.active_round`, `stage2_rounds.*`, `attention_cards`, and
    //! `outbox_commands` — because those are exactly what the Worker long poll and the Web console
    //! observe. `solution-mcp` is a real loopback HTTP double, so the blind-isolation assertions
    //! read the bytes that actually left the process.
    //!
    //! # Where these tests sit relative to the HTTP seam
    //!
    //! `docs/specs/m2-panel-hub.md` §Testing Decisions routes Hub tests through the Axum router, and
    //! the *flows* do run there: `web_api::tests` freezes briefs through
    //! `POST /api/v1/projects/{project_id}/briefs`, reports events through
    //! `POST /api/v1/worker/events`, polls `GET /api/v1/worker/poll` and reads the inbox and the
    //! brief over HTTP (see `the_stage1_surface_binds_a_project_freezes_a_brief_and_reads_it_back`,
    //! `an_acked_event_whose_effect_failed_is_replayed_until_it_lands` and
    //! `the_worker_reports_the_diamond_awake_one_level_at_a_time`).
    //!
    //! What stays in-process here is this module's *decision algebra*: which sub-state edge a
    //! resolution takes, which artifact a re-delivery claims, what `Stage2Failed` degrades to. Those
    //! assertions read `briefs`, `stage2_rounds`, `attention_cards` and `outbox_commands` directly
    //! because the alternative — driving every one of them through a router just to inspect a row —
    //! is a test-only refactor of a 2.4k-line green suite with no behavioural risk riding on it.
    //! Migrating the rest is deferred deliberately, not forgotten.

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

        async fn open_cards(&self, round: u32) -> Vec<AttentionCard> {
            self.cards(round)
                .await
                .into_iter()
                .filter(|card| card.status == AttentionStatus::Open)
                .collect()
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
                grill_questions: vec![],
                exposed_files: vec![],
                domain_doc_draft: None,
            }
        }

        /// Stage 2.1 finished and the Commander finalized the default grill gate.
        async fn publish_explore(&self) {
            let _ = self.publish_step().await;
        }

        /// Stage 2.1 finished (landing on `WaitGrillAnswer` in standard mode), without
        /// finalizing grill yet.
        async fn publish_explore_only(&self) -> Stage2Reply {
            self.engine
                .apply_event(&WorkerEvent::Stage2ExploreCompleted(
                    self.explore_event(1).await,
                ))
                .await
                .expect("apply the explore event")
        }

        /// Stage 2.1 finished (plus finalizing the default grill gate when standard mode opens
        /// `Stage2Grill`), reporting what the runtime has to drive next.
        async fn publish_step(&self) -> Stage2Reply {
            let reply = self.publish_explore_only().await;
            if let Some(card) = reply.card.as_ref() {
                if card.kind == AttentionKind::Stage2Grill {
                    return self
                        .engine
                        .decide(&self.resolve(card, CARD_OPTION_FINISH_GRILL, ""))
                        .await
                        .expect("finalize default grill");
                }
            }
            reply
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
                answer_to: None,
                tier2_approval: None,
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
            HubCommand::DispatchStage2Grill(command) => {
                assert_eq!(command.proposal_round, 1);
                assert_eq!(command.brief.brief_id, h.brief.brief_id);
            }
            other => panic!("expected DispatchStage2Grill, got {other:?}"),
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

        let grill_reply = h.publish_explore_only().await;
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WaitGrillAnswer,
            "standard mode defaults to WaitGrillAnswer even when grill_questions is empty"
        );
        let grill_card = grill_reply.card.expect("Stage2Grill card");
        assert_eq!(grill_card.kind, AttentionKind::Stage2Grill);

        let reply = h
            .engine
            .decide(&h.resolve(&grill_card, CARD_OPTION_FINISH_GRILL, ""))
            .await
            .expect("finalize grill");

        let brief = h.brief_row().await;
        assert_eq!(
            brief.stage2_substate,
            Stage2SubState::McpSolving,
            "finalizing grill advances standard mode to McpSolving"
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
        let cards = h.open_cards(1).await;
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(card.kind, AttentionKind::DegradedRecovery);
        assert_eq!(card.status, AttentionStatus::Open);
        assert_eq!(card.proposal_round, Some(1));
        assert_eq!(
            card.priority.quick_win_speed, 1.0,
            "the documented recovery constant (docs/adr/0005-…): retry or degrade, nothing to read"
        );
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
        assert_eq!(
            h.open_cards(1).await.len(),
            1,
            "the recovery card is created"
        );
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
        assert_eq!(
            h.open_cards(1).await[0].kind,
            AttentionKind::DegradedRecovery
        );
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
        let card = h.open_cards(1).await.remove(0);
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
        let card = h.open_cards(1).await.remove(0);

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
            card.priority.quick_win_speed, 0.5,
            "the documented Stage 2 gate constant (docs/adr/0005-…)"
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

        let stored = h.open_cards(1).await;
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
        assert!(h.open_cards(1).await.is_empty(), "and opens no gate");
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
    async fn a_stage2_session_failure_while_solving_degrades_the_round() {
        let h = harness(Script::NeverCompletes).await;
        h.freeze().await;
        h.publish_explore().await;
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::McpSolving
        );

        let reply = h
            .engine
            .apply_event(&WorkerEvent::Stage2Failed(Stage2FailedEvent {
                brief_id: h.brief.brief_id.clone(),
                proposal_round: 1,
                substate: Stage2SubState::McpSolving,
                error: "the solving session died".to_string(),
            }))
            .await
            .expect("a failed Stage 2 session is a Stage 2 concern");

        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::FailedDegraded,
            "the matrix's only degradation edge is `McpSolving -> FailedDegraded`"
        );
        let card = reply.card.expect("the failure opens a recovery card");
        assert_eq!(card.kind, AttentionKind::DegradedRecovery);
        assert!(card.question.contains("the solving session died"));
    }

    #[tokio::test]
    async fn a_lost_exploration_session_opens_a_card_and_can_be_retried() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.freeze().await;

        let reply = h
            .engine
            .apply_event(&WorkerEvent::Stage2Failed(Stage2FailedEvent {
                brief_id: h.brief.brief_id.clone(),
                proposal_round: 1,
                substate: Stage2SubState::WorkerExploring,
                error: "the read-only worktree vanished".to_string(),
            }))
            .await
            .expect("a lost exploration session is reported, not dropped");

        let card = reply.card.expect("the failure opens a card");
        assert_eq!(card.kind, AttentionKind::DegradedRecovery);
        assert_eq!(
            card.priority.quick_win_speed, 1.0,
            "the documented recovery constant (docs/adr/0005-…)"
        );
        assert!(
            card.question.contains("the read-only worktree vanished"),
            "the Commander sees the failure: {}",
            card.question
        );
        assert_eq!(
            card.options
                .iter()
                .map(|option| option.option_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                CARD_OPTION_RETRY_STAGE2_SESSION,
                CARD_OPTION_REJECT_AND_RE_EXPLORE
            ],
            "a 2.1 failure has no legal edge to FailedDegraded, so the card offers a re-dispatch"
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerExploring,
            "and the round stays where it is"
        );

        let decision = h
            .engine
            .decide(&h.resolve(&card, CARD_OPTION_RETRY_STAGE2_SESSION, "try again"))
            .await
            .expect("retry the lost exploration");
        assert_eq!(decision.decision, Some(Stage2Decision::RetryStage2Session));
        assert_eq!(
            h.db.attention_card(&card.card_id)
                .await
                .expect("load")
                .expect("exists")
                .status,
            AttentionStatus::Resolved
        );
        let explores = h
            .outbox()
            .await
            .into_iter()
            .filter(|command| {
                matches!(
                    command,
                    HubCommand::DispatchExplore(_) | HubCommand::DispatchStage2Grill(_)
                )
            })
            .count();
        assert_eq!(
            explores, 2,
            "the frozen round's exploration plus the re-dispatched one"
        );

        // The re-dispatched exploration is not mistaken for a replay of the failed attempt.
        let replayed = h.publish_step().await;
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::McpSolving,
            "the retried upload is accepted"
        );
        assert!(
            matches!(replayed.step, Stage2Step::AwaitingBlindSolution { .. }),
            "and starts the blind proposal"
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
    async fn the_spec_gate_counts_the_mandatory_questions_it_blocks_on() {
        let unanswered = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        unanswered.reach_comparison().await;
        let card = unanswered.publish_report(unanswered.report(false, 1)).await;
        assert!(
            card.question
                .contains("1 mandatory open question(s) unanswered"),
            "an unanswered mandatory question is why approval is blocked: {}",
            card.question
        );
        assert_eq!(
            card.priority.downstream_blocked_count as usize,
            sample_dag().tickets.len(),
            "and the ticket count is unaffected by the questions"
        );

        // The same round with the question answered reports no remaining block.
        let answered = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        answered.reach_comparison().await;
        let mut report = answered.report(false, 1);
        report.open_questions[0].answer = Some("no".to_string());
        let card = answered.publish_report(report).await;
        assert!(
            card.question
                .contains("0 mandatory open question(s) unanswered"),
            "an answered question no longer blocks the gate: {}",
            card.question
        );
    }

    // ---------- fast_track replay ----------

    #[tokio::test]
    async fn a_replayed_fast_track_upload_does_not_dispatch_a_second_comparison() {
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

        // The Worker re-sends the same batch: the fast-track round never left `WorkerExploring`,
        // so only the Stage 2.1 claim can tell this delivery from the first one.
        h.publish_explore().await;

        let compares = h
            .outbox()
            .await
            .into_iter()
            .filter(|command| matches!(command, HubCommand::DispatchCompare(_)))
            .count();
        assert_eq!(
            compares, 1,
            "a re-delivered upload must not dispatch a second comparison session"
        );
    }

    // ---------- a retry that degrades again ----------

    #[tokio::test]
    async fn a_retry_that_degrades_again_leaves_exactly_one_open_card() {
        let h = harness(Script::JobFails("backend exploded".to_string())).await;
        h.freeze().await;
        h.publish_explore().await;
        h.finish_round(1).await;
        let first = h.open_cards(1).await.remove(0);

        let reply = h
            .engine
            .decide(&h.resolve(&first, CARD_OPTION_RETRY_MCP, "the backend is back"))
            .await
            .expect("the retry is submitted");
        assert!(
            matches!(reply.step, Stage2Step::AwaitingBlindSolution { .. }),
            "the retry queues a fresh external job"
        );

        // The retried job fails too, so the round degrades again.
        h.finish_round(1).await;

        let open: Vec<AttentionCard> = h
            .open_cards(1)
            .await
            .into_iter()
            .filter(|card| card.status == AttentionStatus::Open)
            .collect();
        assert_eq!(
            open.len(),
            1,
            "the Commander decides one card at a time, not a pile of duplicates"
        );
        assert_ne!(
            open[0].card_id, first.card_id,
            "the surviving card is the fresh one, carrying the new failure"
        );
        assert_eq!(
            h.db.attention_card(&first.card_id)
                .await
                .expect("load")
                .expect("the decided card exists")
                .status,
            AttentionStatus::Resolved,
            "the Commander's own card is closed by the decision that re-degraded"
        );
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::FailedDegraded
        );
    }

    // ---------- Refine uses Stage 2.3 constraints and sends no spurious DecisionReply ----------

    #[tokio::test]
    async fn refining_sends_stage2_3_conflict_constraints_and_no_spurious_decision_reply() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.reach_comparison().await;
        let mut report = h.report(false, 1);
        report.reality_checks = vec![panel_protocol::domain::RealityCheckItem {
            assumption: "outbox lives in workflow_engine".to_string(),
            verdict: RealityVerdict::Conflict,
            code_reference: "<REPO_ROOT>/crates/panel-hub/src/worker_gateway.rs:1".to_string(),
            note: "WorkerGateway owns the outbox".to_string(),
        }];
        let card = h.publish_report(report).await;
        let mut resolution = h.resolve(
            &card,
            CARD_OPTION_REFINE_MCP_SOLUTION,
            "keep the gateway seam",
        );
        resolution.open_question_answers = vec![panel_protocol::domain::QuestionAnswer {
            question_id: "q1".to_string(),
            answer: "UNRELATED-OPEN-QUESTION-ANSWER".to_string(),
        }];

        h.engine.decide(&resolution).await.expect("refine");

        let replies: Vec<Vec<AttentionResolution>> = h
            .outbox()
            .await
            .into_iter()
            .filter_map(|command| match command {
                HubCommand::DecisionReply(command) => Some(command.resolutions),
                _ => None,
            })
            .collect();
        assert!(
            replies.is_empty(),
            "refine_mcp_solution must not enqueue a spurious DecisionReply: {replies:?}"
        );

        let refine_req = h
            .server
            .requests()
            .into_iter()
            .find(|req| req.body.contains("\"refine_solution\""))
            .expect("refine_solution call recorded");
        let parsed: serde_json::Value = serde_json::from_str(&refine_req.body).expect("json");
        let constraints = parsed["params"]["arguments"]["conflict_constraints"]
            .as_array()
            .expect("conflict_constraints array");
        let joined: String = constraints
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("outbox lives in workflow_engine")
                && joined.contains("<REPO_ROOT>/crates/panel-hub/src/worker_gateway.rs:1"),
            "reality_checks conflicts must populate conflict_constraints: {joined}"
        );
        assert!(
            joined.contains("move the outbox into the engine"),
            "rejected_from_mcp must populate conflict_constraints: {joined}"
        );
        assert!(
            !joined.contains("UNRELATED-OPEN-QUESTION-ANSWER"),
            "open_question_answers must not be misrouted into conflict_constraints: {joined}"
        );
    }

    #[tokio::test]
    async fn degrade_to_single_proposal_completes_cleanly_and_omits_refine_mcp_option() {
        let h = harness(Script::JobFails("backend unavailable".to_string())).await;
        h.freeze().await;
        h.publish_explore().await;
        h.finish_round(1).await;
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::FailedDegraded
        );
        let recovery_card = h.open_cards(1).await.remove(0);

        h.engine
            .decide(&h.resolve(
                &recovery_card,
                CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
                "proceed without mcp",
            ))
            .await
            .expect("degrade to single proposal");
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerComparing
        );

        // Worker returns a degraded single-proposal report on this standard (fast_track = false) brief.
        let mut degraded_report = h.report(false, 1);
        degraded_report.degraded_single_proposal = true;
        degraded_report.mcp_proposal = None;
        degraded_report.reality_checks.clear();
        degraded_report.mcp_steelman_strengths.clear();
        degraded_report.rejected_from_mcp.clear();

        let gate_card = h.publish_report(degraded_report).await;
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WaitDecision
        );
        assert_eq!(gate_card.kind, AttentionKind::Stage2SpecGate);
        let option_ids: Vec<&str> = gate_card
            .options
            .iter()
            .map(|o| o.option_id.as_str())
            .collect();
        assert_eq!(
            option_ids,
            vec![
                CARD_OPTION_APPROVE_AND_FREEZE,
                CARD_OPTION_REJECT_AND_RE_EXPLORE,
            ],
            "degraded single-proposal spec gate must omit Refine MCP Solution: {option_ids:?}"
        );
    }

    #[tokio::test]
    async fn fast_track_spec_gate_omits_refine_mcp_solution_option() {
        let h = harness_for(Script::NeverCompletes, true).await;
        h.freeze().await;
        h.publish_explore().await;

        let card = h.publish_report(h.report(true, 1)).await;
        let option_ids: Vec<&str> = card.options.iter().map(|o| o.option_id.as_str()).collect();
        assert_eq!(
            option_ids,
            vec![
                CARD_OPTION_APPROVE_AND_FREEZE,
                CARD_OPTION_REJECT_AND_RE_EXPLORE,
            ],
            "fast_track spec gate must omit Refine MCP Solution: {option_ids:?}"
        );
    }

    #[tokio::test]
    async fn worker_comparing_failure_card_omits_illegal_reject_and_re_explore_option() {
        let h = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        h.reach_comparison().await;

        let reply = h
            .engine
            .apply_event(&WorkerEvent::Stage2Failed(Stage2FailedEvent {
                brief_id: h.brief.brief_id.clone(),
                proposal_round: 1,
                substate: Stage2SubState::WorkerComparing,
                error: "comparison agent timed out".to_string(),
            }))
            .await
            .expect("stage2 failure handled");
        let card = reply.card.expect("recovery card opened");
        let option_ids: Vec<&str> = card.options.iter().map(|o| o.option_id.as_str()).collect();
        assert_eq!(
            option_ids,
            vec![CARD_OPTION_RETRY_STAGE2_SESSION],
            "WorkerComparing failure card must not offer illegal Reject & Re-Explore: {option_ids:?}"
        );
    }

    #[tokio::test]
    async fn spawn_driver_publishes_sse_frames_on_completion_and_degradation() {
        // Success path -> Stage2SubstateChanged(McpSolving -> WorkerComparing)
        let h_ok = harness(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 1,
        })
        .await;
        let bus = Arc::new(EventBus::new());
        let mut rx = bus.subscribe();
        let engine = h_ok.engine.clone().with_events(Arc::clone(&bus));
        h_ok.freeze().await;
        let grill_reply = engine
            .apply_event(&WorkerEvent::Stage2ExploreCompleted(
                h_ok.explore_event(1).await,
            ))
            .await
            .expect("explore");
        let grill_card = grill_reply.card.expect("grill card");
        let reply = engine
            .decide(&h_ok.resolve(&grill_card, CARD_OPTION_FINISH_GRILL, ""))
            .await
            .expect("finish grill");
        engine.spawn_driver(reply.step);

        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("frame arrives")
            .expect("bus open");
        assert!(
            matches!(
                frame,
                HubEvent::Stage2SubstateChanged {
                    from: Stage2SubState::McpSolving,
                    to: Stage2SubState::WorkerComparing,
                    ..
                }
            ),
            "expected McpSolving -> WorkerComparing frame, got {frame:?}"
        );

        // Degradation path -> AttentionCardCreated + Stage2SubstateChanged(McpSolving -> FailedDegraded)
        let h_fail = harness(Script::JobFails("upstream error".to_string())).await;
        let bus = Arc::new(EventBus::new());
        let mut rx = bus.subscribe();
        let engine = h_fail.engine.clone().with_events(Arc::clone(&bus));
        h_fail.freeze().await;
        let grill_reply = engine
            .apply_event(&WorkerEvent::Stage2ExploreCompleted(
                h_fail.explore_event(1).await,
            ))
            .await
            .expect("explore");
        let grill_card = grill_reply.card.expect("grill card");
        let reply = engine
            .decide(&h_fail.resolve(&grill_card, CARD_OPTION_FINISH_GRILL, ""))
            .await
            .expect("finish grill");
        engine.spawn_driver(reply.step);

        let mut saw_card = false;
        let mut saw_degraded = false;
        for _ in 0..2 {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("frame arrives")
                .expect("bus open");
            match frame {
                HubEvent::AttentionCardCreated { card }
                    if card.kind == AttentionKind::DegradedRecovery =>
                {
                    saw_card = true;
                }
                HubEvent::Stage2SubstateChanged {
                    from: Stage2SubState::McpSolving,
                    to: Stage2SubState::FailedDegraded,
                    ..
                } => {
                    saw_degraded = true;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        assert!(saw_card && saw_degraded);
    }

    #[tokio::test]
    async fn multi_round_grill_accumulates_exposed_files_and_qa_before_mcp() {
        let h = harness_for(
            Script::Succeeds {
                proposal: Box::new(sample_mcp_proposal()),
                running_polls: 0,
            },
            false,
        )
        .await;
        h.freeze().await;

        // Grill round 1: Worker surfaces a question + exposed file.
        let mut explore1 = h.explore_event(1).await;
        explore1.exposed_files = vec!["<REPO_ROOT>/src/auth.rs".to_string()];
        explore1.grill_questions = vec![OpenQuestion {
            question_id: "g1".to_string(),
            question: "Should sessions expire after 7 days?".to_string(),
            options: vec!["7 days".to_string(), "30 days".to_string()],
            mandatory: true,
            answer: None,
            recommended: None,
            allow_custom_answer: false,
        }];
        let reply1 = h
            .engine
            .apply_event(&WorkerEvent::Stage2ExploreCompleted(explore1))
            .await
            .expect("grill 1");
        let card1 = reply1.card.expect("Stage2Grill card");
        assert_eq!(card1.kind, AttentionKind::Stage2Grill);
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WaitGrillAnswer
        );
        assert_eq!(h.server.requests().len(), 0);

        // Commander answers and continues grilling.
        let mut res1 = h.resolve(
            &card1,
            CARD_OPTION_CONTINUE_GRILL,
            "Check token refresh too",
        );
        res1.open_question_answers = vec![panel_protocol::domain::QuestionAnswer {
            question_id: "g1".to_string(),
            answer: "7 days".to_string(),
        }];
        h.engine.decide(&res1).await.expect("continue grill");
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::WorkerExploring
        );

        let cmds = h.outbox().await;
        let HubCommand::DispatchExplore(ref cmd) = cmds.last().expect("DispatchExplore") else {
            panic!("expected DispatchExplore");
        };
        assert_eq!(cmd.grill_round, 2);
        let ledger = cmd.grill_ledger.as_ref().expect("carried grill ledger");
        assert!(ledger
            .exposed_files
            .contains(&"<REPO_ROOT>/src/auth.rs".to_string()));
        assert_eq!(ledger.qa_history.len(), 1);
        assert_eq!(ledger.qa_history[0].answer.as_deref(), Some("7 days"));
        assert_eq!(ledger.commander_notes, vec!["Check token refresh too"]);

        // Grill round 2: Worker surfaces another file and question.
        let mut explore2 = h.explore_event(1).await;
        explore2.exposed_files = vec!["<REPO_ROOT>/src/refresh.rs".to_string()];
        explore2.grill_questions = vec![OpenQuestion {
            question_id: "g2".to_string(),
            question: "Rotate refresh tokens on use?".to_string(),
            options: vec!["Yes".to_string(), "No".to_string()],
            mandatory: true,
            answer: None,
            recommended: None,
            allow_custom_answer: false,
        }];
        let reply2 = h
            .engine
            .apply_event(&WorkerEvent::Stage2ExploreCompleted(explore2))
            .await
            .expect("grill 2");
        let card2 = reply2.card.expect("Stage2Grill card 2");

        // Commander finalizes grill and proceeds to blind MCP solving.
        let mut res2 = h.resolve(&card2, CARD_OPTION_FINISH_GRILL, "");
        res2.open_question_answers = vec![panel_protocol::domain::QuestionAnswer {
            question_id: "g2".to_string(),
            answer: "Yes".to_string(),
        }];
        let finish_reply = h.engine.decide(&res2).await.expect("finish grill");
        assert_eq!(
            h.brief_row().await.stage2_substate,
            Stage2SubState::McpSolving
        );
        assert!(matches!(
            finish_reply.step,
            Stage2Step::AwaitingBlindSolution { .. }
        ));
        assert_eq!(h.server.requests().len(), 1);

        let round_row = h.round_row(1).await.unwrap();
        let final_ledger = round_row.grill_ledger.unwrap();
        assert!(final_ledger
            .exposed_files
            .contains(&"<REPO_ROOT>/src/auth.rs".to_string()));
        assert!(final_ledger
            .exposed_files
            .contains(&"<REPO_ROOT>/src/refresh.rs".to_string()));
        assert_eq!(final_ledger.qa_history.len(), 2);

        // Verify clarified_constraints reached solution-mcp without worker_proposal.
        let mcp_req: serde_json::Value =
            serde_json::from_str(&h.server.requests()[0].body).expect("JSON-RPC body");
        let args = &mcp_req["params"]["arguments"];
        assert!(args.get("worker_proposal").is_none());
        let constraints = args["clarified_constraints"]
            .as_array()
            .expect("clarified_constraints array");
        assert!(constraints
            .iter()
            .any(|c| c.as_str().is_some_and(|s| s.contains("7 days"))));
        assert!(constraints.iter().any(|c| c
            .as_str()
            .is_some_and(|s| s.contains("Check token refresh too"))));
        assert!(constraints
            .iter()
            .any(|c| c.as_str().is_some_and(|s| s.contains("Yes"))));
    }

    #[tokio::test]
    async fn finish_grill_and_compare_carry_ledger_and_stage21_domain_doc_draft() {
        let h = harness_for(
            Script::Succeeds {
                proposal: Box::new(sample_proposal("mcp")),
                running_polls: 0,
            },
            true,
        )
        .await;
        h.freeze().await;

        let mut explore = h.explore_event(1).await;
        explore.grill_questions = vec![OpenQuestion {
            question_id: "g1".to_string(),
            question: "Target branch?".to_string(),
            options: vec!["develop".to_string()],
            mandatory: true,
            answer: None,
            recommended: Some("develop".to_string()),
            allow_custom_answer: false,
        }];
        explore.domain_doc_draft = Some(panel_protocol::domain::DomainDocDraft {
            glossary_updates: vec![panel_protocol::domain::GlossaryEntryDraft {
                term: "IntegrationWorktree".to_string(),
                section: Some("Stage 3".to_string()),
                definition: "Isolated Stage 3 worktree".to_string(),
            }],
            adr_drafts: vec![],
        });
        let reply = h
            .engine
            .apply_event(&WorkerEvent::Stage2ExploreCompleted(explore))
            .await
            .expect("grill");
        let card = reply.card.expect("Stage2Grill card");

        let mut res = h.resolve(&card, CARD_OPTION_FINISH_GRILL, "Keep repo_root clean");
        res.open_question_answers = vec![panel_protocol::domain::QuestionAnswer {
            question_id: "g1".to_string(),
            answer: "develop".to_string(),
        }];
        h.engine.decide(&res).await.expect("finish grill");

        let cmds = h.outbox().await;
        let HubCommand::DispatchCompare(ref compare_cmd) = cmds.last().expect("DispatchCompare")
        else {
            panic!("expected DispatchCompare");
        };
        let carried_ledger = compare_cmd.grill_ledger.as_ref().expect("grill_ledger");
        assert_eq!(carried_ledger.qa_history.len(), 1);
        assert_eq!(carried_ledger.commander_notes, vec!["Keep repo_root clean"]);
        let carried_draft = compare_cmd
            .domain_doc_draft
            .as_ref()
            .expect("domain_doc_draft carried from Stage 2.1");
        assert_eq!(
            carried_draft.glossary_updates[0].term,
            "IntegrationWorktree"
        );

        // Stage 2.3 report omits `domain_doc_draft`; Stage 2.1's draft must survive.
        let mut compare_report = h.report(true, 1);
        compare_report.domain_doc_draft = None;
        let gate = h.publish_report(compare_report).await;
        assert_eq!(gate.kind, AttentionKind::Stage2SpecGate);
        let round_row = h.round_row(1).await.unwrap();
        let stored_draft = round_row
            .comparison_report
            .and_then(|r| r.domain_doc_draft)
            .expect("Stage 2.1 domain_doc_draft preserved on ComparisonReport");
        assert_eq!(stored_draft.glossary_updates[0].term, "IntegrationWorktree");
    }
}
