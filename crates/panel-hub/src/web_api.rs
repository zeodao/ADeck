//! The Stage 3 ticket scheduler, the Stage 4 sign-off, and the REST/SSE surface `panel-web` reads.
//!
//! See `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" →
//! `attention_ranker` & `web_api`, `GLOSSARY.md` §4 (Stage 3/Stage 4) and §5 (Attention Inbox).
//!
//! | Route | What it answers |
//! | :--- | :--- |
//! | `GET /api/v1/attention-inbox` | the open `AttentionCard`s, ranked by ROI, plus their Quick Batches |
//! | `POST /api/v1/attention-inbox/{card_id}/resolve` | one Commander decision |
//! | `POST /api/v1/attention-inbox/batch-resolve` | one Quick Batch decision |
//! | `GET /api/v1/events/stream` | the SSE frames that keep `panel-web` live |
//!
//! # Where the Stage 3 scheduler starts
//!
//! Approving a `Stage2SpecGate` card is the Stage 2 → Stage 3 boundary, and
//! [`TicketScheduler::freeze_spec`] is the whole of it: the accepted (optionally Commander-adjusted)
//! `TicketDAGDraft` is validated with the M1 [`panel_protocol::dag`] invariants, instantiated into
//! `TicketSpec`s, and — in one transaction — the brief reaches `SpecFrozen`, the project reaches
//! [`WorkflowStage::Implement`], every ticket exists, and the Commander's card closes. Roots
//! (`depends_on == []`) are `Ready`; everything else waits for its dependencies.
//!
//! # Topological unlocking
//!
//! After that, the graph is the scheduler. Every `TicketSucceeded` re-reads `tickets`, asks
//! [`TicketGraph::dispatchable`] which `Pending` tickets now have only `Succeeded` dependencies,
//! enqueues `HubCommand::DispatchTicket` for each of them, and flips them `Pending → Ready`. The
//! `Pending → Ready` write is a compare-and-set, so two arms of a diamond that land at the same
//! instant cannot dispatch the sink twice.
//!
//! # Stage 4
//!
//! When the last ticket succeeds and the Worker uploads its `AcceptanceBundle`,
//! [`TicketScheduler::apply_event`] advances the project `Implement → Accept`, stores the bundle and
//! opens the `Stage4SignOff` card in one transaction. Resolving that card enqueues
//! `HubCommand::FinalizeAcceptance`, the directive that lands the integration branch locally.
//!
//! # One writer per decision
//!
//! A card's option decides *who* applies it, and there is exactly one owner per option:
//!
//! * `approve_and_freeze` on a `Stage2SpecGate` → [`TicketScheduler::freeze_spec`] (this module);
//! * the Stage 2 decisions (`reject_and_re_explore`, `refine_mcp_solution`, `retry_mcp`,
//!   `degrade_to_single_proposal`, `retry_stage2_session`) → [`WorkflowEngine::decide`];
//! * the Stage 4 options (`accept_and_merge`, `accept_and_tag`) →
//!   [`TicketScheduler::finalize_acceptance`];
//! * everything else (Tier 2 approvals, Stage 3 blocked questions) → the Hub records the answer and
//!   hands it to the Worker as `HubCommand::DecisionReply`.
//!
//! [`WebRuntime::resolve_card`] is that router. It never half-applies a decision: the owning
//! service performs it, and the runtime publishes the resulting [`HubEvent`]s.
//!
//! # SSE
//!
//! [`EventBus`] is a `tokio::sync::broadcast` channel on [`AppState`](crate::AppState), so any
//! component that writes Hub state can publish without holding the router. A slow client is dropped
//! from the channel (`RecvError::Lagged`) rather than stalling the writer: the console re-reads the
//! inbox on reconnect, which is why losing frames is safe and blocking the Hub is not.
//!
//! # Where the SQL lives
//!
//! Not here. Every statement is a typed method on [`crate::db::Db`] — `freeze_stage2_spec`,
//! `tickets`, `transition_ticket`, `mark_tickets_ready`, `enter_accept_stage`,
//! `open_attention_cards`, `record_attention_ranking`, `resolve_attention_cards` — so this module
//! owns the DAG, the decisions and the wire shapes while `db` keeps its role as the only module that
//! speaks SQL.
//!
//! # Wiring the Worker event stream
//!
//! `POST /api/v1/worker/events` belongs to [`crate::worker_gateway`]; [`WebRuntime::apply_event`]
//! is the method that route should hand each freshly ingested event to, exactly as it hands the
//! Stage 2 events to [`WorkflowEngine::apply_event`]. The runtime is on
//! [`AppState`](crate::AppState) for that reason, and every test below drives it there.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use panel_protocol::domain::{
    AcceptanceBundle, AttentionCard, AttentionKind, AttentionOption, AttentionPriorityFactors,
    AttentionResolution, AttentionResolutionKind, AttentionStatus, AttentionTier, QuestionAnswer,
    TicketDAGDraft, TicketSpec,
};
use panel_protocol::state::{Stage2SubState, TicketStatus, WorkflowStage};
use panel_protocol::wire::{
    AgentHeartbeatEvent, DecisionReplyCommand, DispatchTicketCommand, FinalizeAcceptanceCommand,
    FinalizeAcceptanceMode, HubCommand, HumanDecisionRequestedEvent, SessionEndedEvent,
    TicketFailedEvent, TicketStatusChangedEvent, TicketSucceededEvent, Tier2ApprovalRequestedEvent,
    WorkerEvent,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use crate::attention_ranker::{
    AttentionInbox, AttentionRanker, QuickBatch, RankerWeights, TicketGraph,
};
use crate::auth::WebSession;
use crate::db::{
    AttentionRanking, Db, EnterAcceptStage, Stage2Freeze, TicketRow, TicketTransition,
};
use crate::worker_gateway::WorkerGateway;
use crate::workflow_engine::{Stage2Decision, WorkflowEngine, CARD_OPTION_APPROVE_AND_FREEZE};
use crate::{now_ms, random_hex, AppState, HubError};

/// Card option: accept the bundle and merge the integration branch locally.
pub const CARD_OPTION_ACCEPT_AND_MERGE: &str = "accept_and_merge";
/// Card option: accept the bundle and archive the integration commit as a tag instead.
pub const CARD_OPTION_ACCEPT_AND_TAG: &str = "accept_and_tag";
/// Card option: allow the Tier 2 operation the agent asked for.
pub const CARD_OPTION_TIER2_APPROVE: &str = "tier2_approve";
/// Card option: refuse the Tier 2 operation the agent asked for.
pub const CARD_OPTION_TIER2_DENY: &str = "tier2_deny";

/// The branch a `FinalizeAcceptance` lands on when the Commander names none.
///
/// The Hub schema has no project-level target branch yet (`projects` carries the baseline commit,
/// not the branch the developer works on), so this is the runtime default the deployment overrides
/// through [`SchedulerConfig::target_branch`].
pub const DEFAULT_TARGET_BRANCH: &str = "main";

/// Phase A/Phase B self-repair budget a newly frozen ticket starts with.
pub const DEFAULT_MAX_VERIFY_RETRIES: u32 = 3;

/// How many frames one slow SSE client may fall behind before it starts losing them.
pub const EVENT_BUS_CAPACITY: usize = 256;

/// The integration branch a brief's tickets merge into (`GLOSSARY.md` §4).
pub fn integration_branch(brief_id: &str) -> String {
    format!("panel/{brief_id}/integration")
}

// ---------------------------------------------------------------------------
// SSE bus
// ---------------------------------------------------------------------------

/// One Hub state change `panel-web` may want to see without polling.
///
/// Every variant is its own SSE event name ([`HubEvent::kind`]) so a client can subscribe to what it
/// renders — the inbox listens for card events, the ticket board for ticket events, the fleet monitor
/// for telemetry — instead of filtering one undifferentiated stream.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum HubEvent {
    /// A decision request entered the Attention Inbox.
    AttentionCardCreated {
        /// The card that opened.
        card: AttentionCard,
    },
    /// A decision request was answered.
    AttentionCardResolved {
        /// The card the Commander decided.
        card_id: String,
        /// What kind of decision it was, so the console can route the refresh.
        card_kind: AttentionKind,
        /// The answer as recorded.
        resolution: AttentionResolution,
    },
    /// A decision request left the inbox because its round was superseded.
    AttentionCardSuperseded {
        /// The card that was retired.
        card_id: String,
        /// The requirement it belonged to.
        brief_id: String,
        /// The Stage 2 round it belonged to, when stage-scoped.
        proposal_round: Option<u32>,
        /// When it was retired, in Unix milliseconds.
        superseded_at_ms: i64,
    },
    /// A brief moved inside Stage 2.
    Stage2SubstateChanged {
        /// The requirement that moved.
        brief_id: String,
        /// Its project.
        project_id: String,
        /// The round in flight after the change.
        proposal_round: u32,
        /// The sub-state it left.
        from: Stage2SubState,
        /// The sub-state it entered.
        to: Stage2SubState,
    },
    /// A Stage 3 ticket moved between lifecycle states.
    TicketStatusChanged {
        /// The requirement the ticket implements.
        brief_id: String,
        /// The ticket that moved.
        ticket_id: String,
        /// The status it left.
        from: TicketStatus,
        /// The status it entered.
        to: TicketStatus,
    },
    /// A project advanced to another macro stage.
    ProjectStageChanged {
        /// The project that moved.
        project_id: String,
        /// The stage it left.
        from: WorkflowStage,
        /// The stage it entered.
        to: WorkflowStage,
    },
    /// An agent session heartbeat, managed or unmanaged.
    AgentTelemetry {
        /// The heartbeat itself.
        heartbeat: AgentHeartbeatEvent,
    },
    /// An agent session ended, so the fleet monitor can drop it.
    SessionEnded {
        /// The terminal event.
        event: SessionEndedEvent,
    },
}

impl HubEvent {
    /// The SSE event name of this frame, matching the serde tag.
    pub const fn kind(&self) -> &'static str {
        match self {
            HubEvent::AttentionCardCreated { .. } => "attention_card_created",
            HubEvent::AttentionCardResolved { .. } => "attention_card_resolved",
            HubEvent::AttentionCardSuperseded { .. } => "attention_card_superseded",
            HubEvent::Stage2SubstateChanged { .. } => "stage2_substate_changed",
            HubEvent::TicketStatusChanged { .. } => "ticket_status_changed",
            HubEvent::ProjectStageChanged { .. } => "project_stage_changed",
            HubEvent::AgentTelemetry { .. } => "agent_telemetry",
            HubEvent::SessionEnded { .. } => "session_ended",
        }
    }
}

/// The in-process fan-out behind `GET /api/v1/events/stream`.
///
/// `publish` never blocks and never fails: an event with no subscriber is dropped, which is what
/// lets the Hub keep running with no Web console attached.
#[derive(Debug)]
pub struct EventBus {
    sender: broadcast::Sender<HubEvent>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// A bus sized [`EVENT_BUS_CAPACITY`].
    pub fn new() -> Self {
        Self::with_capacity(EVENT_BUS_CAPACITY)
    }

    /// A bus whose per-subscriber backlog is `capacity` frames.
    pub fn with_capacity(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Publish `event` to every current subscriber; returns how many receivers it reached.
    pub fn publish(&self, event: HubEvent) -> usize {
        self.sender.send(event).unwrap_or_default()
    }

    /// A new subscription. Frames published before this call are not delivered.
    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.sender.subscribe()
    }
}

// ---------------------------------------------------------------------------
// Stage 3 / Stage 4 scheduler
// ---------------------------------------------------------------------------

/// Policy the Stage 3 scheduler applies when it instantiates and finishes tickets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// The local branch a `FinalizeAcceptance` merges into when the Commander names none.
    pub target_branch: String,
    /// The Phase A/Phase B self-repair budget every frozen ticket starts with.
    pub max_verify_retries: u32,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            target_branch: DEFAULT_TARGET_BRANCH.to_string(),
            max_verify_retries: DEFAULT_MAX_VERIFY_RETRIES,
        }
    }
}

/// The Stage 3 ticket DAG scheduler and the Stage 4 acceptance pipeline.
///
/// Holds the Hub's [`Db`] and the *same* [`WorkerGateway`] the long poll answers from, so a
/// `DispatchTicket` this scheduler enqueues wakes a suspended Worker long poll exactly like any
/// other directive. Returns [`HubEvent`]s instead of publishing them, so the caller decides what a
/// state change means for the console (see [`WebRuntime::apply_event`]).
#[derive(Debug, Clone)]
pub struct TicketScheduler {
    db: Db,
    gateway: Arc<WorkerGateway>,
    config: SchedulerConfig,
}

impl TicketScheduler {
    /// Build a scheduler over `db`, delivering directives through `gateway`.
    pub fn new(db: Db, gateway: Arc<WorkerGateway>) -> Self {
        Self {
            db,
            gateway,
            config: SchedulerConfig::default(),
        }
    }

    /// Replace the scheduler's policy.
    pub fn with_config(mut self, config: SchedulerConfig) -> Self {
        self.config = config;
        self
    }

    /// The policy in force.
    pub fn config(&self) -> &SchedulerConfig {
        &self.config
    }

    /// Apply the Stage 3/4 side effects of one ingested Worker event.
    ///
    /// Stage 2 events are [`crate::workflow_engine`]'s and are ignored here rather than rejected,
    /// so one stream can be routed through both services.
    pub async fn apply_event(&self, event: &WorkerEvent) -> Result<Vec<HubEvent>, HubError> {
        match event {
            WorkerEvent::TicketStatusChanged(event) => self.on_ticket_status_changed(event).await,
            WorkerEvent::TicketSucceeded(event) => self.on_ticket_succeeded(event).await,
            WorkerEvent::TicketFailed(event) => self.on_ticket_failed(event).await,
            WorkerEvent::HumanDecisionRequested(event) => {
                self.on_human_decision_requested(event).await
            }
            WorkerEvent::Tier2ApprovalRequested(event) => {
                self.on_tier2_approval_requested(event).await
            }
            WorkerEvent::AcceptanceBundleReady(event) => {
                self.on_acceptance_bundle(&event.bundle).await
            }
            _ => Ok(Vec::new()),
        }
    }

    // -- Stage 2 -> Stage 3: freeze the spec ---------------------------------

    /// Freeze an approved spec into its Stage 3 ticket graph and dispatch the roots.
    ///
    /// `draft` is the Commander's inline adjustment of the report's `execution_plan`; `None` accepts
    /// the plan exactly as the Worker proposed it.
    ///
    /// The directives are enqueued *before* the transaction that records the tickets, following the
    /// rule [`crate::workflow_engine`] documents for every step: a lost dispatch leaves the card
    /// `Open`, so re-approving re-dispatches, while a recorded DAG with no directive behind it would
    /// be a Stage 3 that never starts and no event can reopen.
    pub async fn freeze_spec(
        &self,
        card: &AttentionCard,
        draft: Option<TicketDAGDraft>,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&card.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(card.brief_id.clone()))?;
        let round = card
            .proposal_round
            .ok_or_else(|| missing_artifact(&card.brief_id, 0, "proposal_round"))?;
        let stage2_round = self
            .db
            .stage2_round(&card.brief_id, round)
            .await?
            .ok_or_else(|| missing_artifact(&card.brief_id, round, "stage2_rounds row"))?;
        let report = stage2_round
            .comparison_report
            .clone()
            .ok_or_else(|| missing_artifact(&card.brief_id, round, "comparison_report"))?;
        let head_commit_sha = stage2_round
            .head_commit_sha
            .clone()
            .ok_or_else(|| missing_artifact(&card.brief_id, round, "head_commit_sha"))?;

        let draft = draft.unwrap_or_else(|| report.execution_plan.clone());
        if draft.brief_id != brief.brief_id {
            return Err(HubError::ReportMismatch {
                brief_id: brief.brief_id.clone(),
                round,
            });
        }

        // A gate the report itself marks as blocked cannot be approved: the mandatory questions are
        // the ones the Worker said must be answered before the spec is executable.
        let unanswered: Vec<String> = report
            .open_questions
            .iter()
            .filter(|question| question.mandatory)
            .filter(|question| {
                !resolution
                    .open_question_answers
                    .iter()
                    .any(|answer| answer.question_id == question.question_id)
            })
            .map(|question| question.question_id.clone())
            .collect();
        if !unanswered.is_empty() {
            return Err(HubError::UnansweredOpenQuestions {
                card_id: card.card_id.clone(),
                question_ids: unanswered,
            });
        }

        // The M1 DAG invariants decide whether Stage 3 can run this graph at all: acyclic,
        // dependency-complete, and no two concurrently dispatchable tickets owning the same paths.
        draft.validate()?;

        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        project
            .current_stage
            .can_transition_to(WorkflowStage::Implement)
            .map_err(HubError::Transition)?;
        let worker_id = project
            .worker_id
            .clone()
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;

        let integration_branch = integration_branch(&brief.brief_id);
        let tickets: Vec<(TicketSpec, TicketStatus)> = draft
            .tickets
            .iter()
            .map(|item| {
                let status = if item.depends_on.is_empty() {
                    TicketStatus::Ready
                } else {
                    TicketStatus::Pending
                };
                let spec = TicketSpec {
                    brief_id: brief.brief_id.clone(),
                    ticket_id: item.ticket_id.clone(),
                    title: item.title.clone(),
                    objective: item.objective.clone(),
                    depends_on: item.depends_on.clone(),
                    owned_paths: item.owned_paths.clone(),
                    shared_readonly_paths: item.shared_readonly_paths.clone(),
                    verify_cmds: item.verify_cmds.clone(),
                    acceptance_criteria: item.acceptance_criteria.clone(),
                    integration_branch: integration_branch.clone(),
                    max_verify_retries: self.config.max_verify_retries,
                };
                (spec, status)
            })
            .collect();

        let mut dispatched = Vec::new();
        for (spec, status) in &tickets {
            if *status != TicketStatus::Ready {
                continue;
            }
            self.gateway
                .enqueue_command(
                    &worker_id,
                    Some(&brief.project_id),
                    HubCommand::DispatchTicket(DispatchTicketCommand {
                        ticket: spec.clone(),
                        integration_head_sha: head_commit_sha.clone(),
                    }),
                )
                .await?;
            dispatched.push(spec.ticket_id.clone());
        }

        let frozen = self
            .db
            .freeze_stage2_spec(Stage2Freeze {
                brief_id: &brief.brief_id,
                project_id: &brief.project_id,
                round,
                draft: &draft,
                tickets: &tickets,
                resolution,
                resolved_at_ms: resolution.resolved_at_ms,
            })
            .await?;
        if !frozen {
            return Err(HubError::StaleRound {
                brief_id: brief.brief_id.clone(),
                round,
                active_round: brief.active_round,
            });
        }

        let mut events = vec![
            HubEvent::AttentionCardResolved {
                card_id: card.card_id.clone(),
                card_kind: card.kind,
                resolution: resolution.clone(),
            },
            HubEvent::ProjectStageChanged {
                project_id: brief.project_id.clone(),
                from: project.current_stage,
                to: WorkflowStage::Implement,
            },
        ];
        events.extend(
            dispatched
                .into_iter()
                .map(|ticket_id| HubEvent::TicketStatusChanged {
                    brief_id: brief.brief_id.clone(),
                    ticket_id,
                    from: TicketStatus::Pending,
                    to: TicketStatus::Ready,
                }),
        );
        Ok(events)
    }

    // -- Stage 3: the tickets themselves ------------------------------------

    /// A ticket the Worker reports it moved between states.
    async fn on_ticket_status_changed(
        &self,
        event: &TicketStatusChangedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let Some(row) = self
            .rows_of(&event.ticket_id)
            .await?
            .into_iter()
            .find(|row| row.status == event.from)
        else {
            // A re-delivered or stale report, or a ticket this Hub does not know: not an error.
            return Ok(Vec::new());
        };
        row.status
            .can_transition_to(event.to)
            .map_err(HubError::Transition)?;

        let moved = self
            .db
            .transition_ticket(TicketTransition {
                brief_id: &row.brief_id,
                ticket_id: &row.ticket_id,
                expected: event.from,
                next: event.to,
                verify_report: event.verify_report.as_ref(),
                integration_commit_sha: None,
            })
            .await?;
        if !moved {
            return Ok(Vec::new());
        }

        let mut events = vec![HubEvent::TicketStatusChanged {
            brief_id: row.brief_id.clone(),
            ticket_id: row.ticket_id.clone(),
            from: event.from,
            to: event.to,
        }];
        // A coalesced report can name `Succeeded` only through `TicketSucceeded`, but unlocking is
        // idempotent, so it is re-evaluated here too rather than trusting the report order.
        events.extend(self.unlock(&row.brief_id).await?);
        Ok(events)
    }

    /// Phase B is green: the integration branch advanced past this ticket.
    async fn on_ticket_succeeded(
        &self,
        event: &TicketSucceededEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let Some(row) = self.rows_of(&event.ticket_id).await?.into_iter().next() else {
            return Ok(Vec::new());
        };
        if row.status == TicketStatus::Succeeded {
            // The Worker retried its batch: the ticket already landed.
            return Ok(Vec::new());
        }
        row.status
            .can_transition_to(TicketStatus::Succeeded)
            .map_err(HubError::Transition)?;

        let moved = self
            .db
            .transition_ticket(TicketTransition {
                brief_id: &row.brief_id,
                ticket_id: &row.ticket_id,
                expected: row.status,
                next: TicketStatus::Succeeded,
                verify_report: Some(&event.verify_report),
                integration_commit_sha: Some(&event.integration_commit_sha),
            })
            .await?;
        if !moved {
            return Ok(Vec::new());
        }

        let mut events = vec![HubEvent::TicketStatusChanged {
            brief_id: row.brief_id.clone(),
            ticket_id: row.ticket_id.clone(),
            from: row.status,
            to: TicketStatus::Succeeded,
        }];
        events.extend(self.unlock(&row.brief_id).await?);
        Ok(events)
    }

    /// A ticket exhausted its self-repair budget.
    async fn on_ticket_failed(&self, event: &TicketFailedEvent) -> Result<Vec<HubEvent>, HubError> {
        let Some(row) = self.rows_of(&event.ticket_id).await?.into_iter().next() else {
            return Ok(Vec::new());
        };
        if row.status == TicketStatus::Failed {
            return Ok(Vec::new());
        }
        row.status
            .can_transition_to(TicketStatus::Failed)
            .map_err(HubError::Transition)?;

        let moved = self
            .db
            .transition_ticket(TicketTransition {
                brief_id: &row.brief_id,
                ticket_id: &row.ticket_id,
                expected: row.status,
                next: TicketStatus::Failed,
                verify_report: None,
                integration_commit_sha: None,
            })
            .await?;
        if !moved {
            return Ok(Vec::new());
        }
        Ok(vec![HubEvent::TicketStatusChanged {
            brief_id: row.brief_id.clone(),
            ticket_id: row.ticket_id.clone(),
            from: row.status,
            to: TicketStatus::Failed,
        }])
    }

    /// A Stage 3 agent asked the Commander a structured question.
    ///
    /// The ticket moves `Running → Blocked` (its only legal blocking edge) and the question becomes a
    /// `Stage3BlockedQuestion` card whose `downstream_blocked_count` is the number of tickets
    /// transitively waiting on this one — the same leverage number the inbox ranks by.
    async fn on_human_decision_requested(
        &self,
        event: &HumanDecisionRequestedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let Some(row) = self
            .rows_of(&event.ticket_id)
            .await?
            .into_iter()
            .find(|row| row.status == TicketStatus::Running)
        else {
            return Ok(Vec::new());
        };
        let options: Vec<AttentionOption> = event
            .options
            .iter()
            .map(|option| AttentionOption {
                // The agent authored free-text options, so the option id is the text itself: that is
                // what the Worker receives back in the `DecisionReply`.
                option_id: option.clone(),
                label: option.clone(),
                description: format!("Answer `{option}` and let the agent continue."),
            })
            .collect();
        let project_id = self.project_of(&row.brief_id).await?;
        let downstream = self
            .graph(&row.brief_id)
            .await?
            .transitive_downstream(&row.ticket_id);
        let card = stage3_question_card(&row, &project_id, downstream, event, options);
        self.block_ticket_and_open_card(&row, card).await
    }

    /// A Stage 3 agent wants a Tier 2 high-risk operation approved.
    async fn on_tier2_approval_requested(
        &self,
        event: &Tier2ApprovalRequestedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let Some(row) = self
            .rows_of(&event.ticket_id)
            .await?
            .into_iter()
            .find(|row| row.status == TicketStatus::Running)
        else {
            return Ok(Vec::new());
        };
        let project_id = self.project_of(&row.brief_id).await?;
        let downstream = self
            .graph(&row.brief_id)
            .await?
            .transitive_downstream(&row.ticket_id);
        let card = tier2_approval_card(&row, &project_id, downstream, event);
        self.block_ticket_and_open_card(&row, card).await
    }

    /// `Running → Blocked` plus the card, or just the card when the ticket was not `Running`.
    async fn block_ticket_and_open_card(
        &self,
        row: &TicketRow,
        card: AttentionCard,
    ) -> Result<Vec<HubEvent>, HubError> {
        let mut events = Vec::new();
        if row.status == TicketStatus::Running {
            let moved = self
                .db
                .transition_ticket(TicketTransition {
                    brief_id: &row.brief_id,
                    ticket_id: &row.ticket_id,
                    expected: TicketStatus::Running,
                    next: TicketStatus::Blocked,
                    verify_report: None,
                    integration_commit_sha: None,
                })
                .await?;
            if moved {
                events.push(HubEvent::TicketStatusChanged {
                    brief_id: row.brief_id.clone(),
                    ticket_id: row.ticket_id.clone(),
                    from: TicketStatus::Running,
                    to: TicketStatus::Blocked,
                });
            }
        }
        self.db.insert_attention_card(&card).await?;
        events.push(HubEvent::AttentionCardCreated { card });
        Ok(events)
    }

    /// Dispatch every `Pending` ticket whose dependencies have all succeeded.
    async fn unlock(&self, brief_id: &str) -> Result<Vec<HubEvent>, HubError> {
        let tickets = self.db.tickets(brief_id).await?;
        if tickets.is_empty() {
            return Ok(Vec::new());
        }
        let graph = TicketGraph::from_dependencies(
            tickets
                .iter()
                .map(|row| (row.ticket_id.clone(), row.depends_on.clone())),
        );
        let statuses: BTreeMap<String, TicketStatus> = tickets
            .iter()
            .map(|row| (row.ticket_id.clone(), row.status))
            .collect();
        let dispatchable = graph.dispatchable(&statuses);
        if dispatchable.is_empty() {
            return Ok(Vec::new());
        }

        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let worker_id = self.project_worker(&brief.project_id).await?;
        let integration_head_sha = self.integration_head_sha(&brief, &tickets).await?;

        // Directives first, then the compare-and-set that makes them at-most-once: a Worker that
        // receives the same ticket twice is bounded by the ticket id, while a `Ready` ticket with no
        // directive behind it has no recovery path.
        for ticket_id in &dispatchable {
            let spec = tickets
                .iter()
                .find(|row| row.ticket_id == *ticket_id)
                .map(|row| row.spec.clone())
                .ok_or_else(|| HubError::UnknownTicket(ticket_id.clone()))?;
            self.gateway
                .enqueue_command(
                    &worker_id,
                    Some(&brief.project_id),
                    HubCommand::DispatchTicket(DispatchTicketCommand {
                        ticket: spec,
                        integration_head_sha: integration_head_sha.clone(),
                    }),
                )
                .await?;
        }

        let moved = self.db.mark_tickets_ready(brief_id, &dispatchable).await?;
        Ok(moved
            .into_iter()
            .map(|ticket_id| HubEvent::TicketStatusChanged {
                brief_id: brief_id.to_string(),
                ticket_id,
                from: TicketStatus::Pending,
                to: TicketStatus::Ready,
            })
            .collect())
    }

    /// The commit a newly dispatched ticket should start from.
    ///
    /// The last ticket that landed is the integration head; before anything landed it is the commit
    /// the frozen round was explored at. It is a hint for the Worker's worktree, which remains the
    /// authority on its own branch.
    async fn integration_head_sha(
        &self,
        brief: &crate::db::BriefRow,
        tickets: &[TicketRow],
    ) -> Result<String, HubError> {
        if let Some(sha) = tickets
            .iter()
            .rev()
            .find_map(|row| row.integration_commit_sha.clone())
        {
            return Ok(sha);
        }
        let stage2_round = self
            .db
            .stage2_round(&brief.brief_id, brief.active_round)
            .await?;
        stage2_round
            .and_then(|row| row.head_commit_sha)
            .ok_or_else(|| missing_artifact(&brief.brief_id, brief.active_round, "head_commit_sha"))
    }

    // -- Stage 4: acceptance ------------------------------------------------

    /// The Worker uploaded its sanitized `AcceptanceBundle`.
    ///
    /// Every ticket must already be `Succeeded`: acceptance is a sign-off on finished work, and a
    /// bundle that arrives early is a Worker bug worth naming rather than a project that silently
    /// skips a ticket.
    async fn on_acceptance_bundle(
        &self,
        bundle: &AcceptanceBundle,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&bundle.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(bundle.brief_id.clone()))?;
        if brief.project_id != bundle.project_id {
            return Err(HubError::BundleMismatch {
                brief_id: bundle.brief_id.clone(),
                project_id: bundle.project_id.clone(),
            });
        }

        let tickets = self.db.tickets(&bundle.brief_id).await?;
        let pending: Vec<String> = tickets
            .iter()
            .filter(|row| row.status != TicketStatus::Succeeded)
            .map(|row| row.ticket_id.clone())
            .collect();
        if tickets.is_empty() || !pending.is_empty() {
            return Err(HubError::AcceptanceNotReady {
                brief_id: bundle.brief_id.clone(),
                pending_tickets: pending,
            });
        }

        let project = self
            .db
            .project(&bundle.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(bundle.project_id.clone()))?;
        project
            .current_stage
            .can_transition_to(WorkflowStage::Accept)
            .map_err(HubError::Transition)?;

        let card = stage4_sign_off_card(bundle);
        let entered = self
            .db
            .enter_accept_stage(EnterAcceptStage {
                project_id: &bundle.project_id,
                brief_id: &bundle.brief_id,
                expected: project.current_stage,
                next: WorkflowStage::Accept,
                bundle,
                card: &card,
            })
            .await?;
        if !entered {
            // A re-delivered bundle: the project already reached `Accept`.
            return Ok(Vec::new());
        }

        Ok(vec![
            HubEvent::ProjectStageChanged {
                project_id: bundle.project_id.clone(),
                from: project.current_stage,
                to: WorkflowStage::Accept,
            },
            HubEvent::AttentionCardCreated { card },
        ])
    }

    /// The Commander signed off the `Stage4SignOff` card: land the integration branch.
    pub async fn finalize_acceptance(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
        mode: FinalizeAcceptanceMode,
        target_branch: Option<String>,
    ) -> Result<Vec<HubEvent>, HubError> {
        let bundle = self
            .db
            .acceptance_bundle(&card.brief_id)
            .await?
            .ok_or_else(|| HubError::MissingAcceptanceBundle(card.brief_id.clone()))?;
        let worker_id = self.project_worker(&card.project_id).await?;

        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&card.project_id),
                HubCommand::FinalizeAcceptance(FinalizeAcceptanceCommand {
                    project_id: card.project_id.clone(),
                    brief_id: card.brief_id.clone(),
                    integration_branch: bundle.integration_branch.clone(),
                    integration_commit_sha: bundle.head_commit_sha.clone(),
                    target_branch: target_branch
                        .unwrap_or_else(|| self.config.target_branch.clone()),
                    mode,
                }),
            )
            .await?;

        let resolved = self
            .db
            .resolve_attention_card(resolution, resolution.resolved_at_ms)
            .await?;
        if !resolved {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(card.status),
            });
        }
        Ok(vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }])
    }

    // -- internals ---------------------------------------------------------

    /// Every stored ticket a Stage 3 event might be about.
    ///
    /// A Worker event names a ticket but no brief, and `tickets` is keyed by `(brief_id, ticket_id)`,
    /// so two requirements that both declared a `T1` both answer. The caller picks the row whose
    /// status the event describes, which is what disambiguates them.
    async fn rows_of(&self, ticket_id: &str) -> Result<Vec<TicketRow>, HubError> {
        Ok(self.db.tickets_by_id(ticket_id).await?)
    }

    /// The ticket graph of `brief_id`, for the leverage numbers a new card carries.
    async fn graph(&self, brief_id: &str) -> Result<TicketGraph, HubError> {
        let tickets = self.db.tickets(brief_id).await?;
        Ok(TicketGraph::from_dependencies(tickets.iter().map(|row| {
            (row.ticket_id.clone(), row.depends_on.clone())
        })))
    }

    /// The project `brief_id` belongs to.
    async fn project_of(&self, brief_id: &str) -> Result<String, HubError> {
        self.db
            .brief(brief_id)
            .await?
            .map(|brief| brief.project_id)
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))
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
}

/// The `HubError` for a Stage 2 round artifact a step needs but the round does not have.
fn missing_artifact(brief_id: &str, round: u32, missing: &'static str) -> HubError {
    HubError::MissingRoundArtifact {
        brief_id: brief_id.to_string(),
        round,
        missing,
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

/// The card a Stage 3 agent's question opens.
///
/// `Tier 1` when the agent offered a fixed enum of answers — that is exactly the homogeneous
/// binary/enum confirmation Quick Batch exists for.
fn stage3_question_card(
    row: &TicketRow,
    project_id: &str,
    downstream_blocked_count: u32,
    event: &HumanDecisionRequestedEvent,
    options: Vec<AttentionOption>,
) -> AttentionCard {
    let tier = if options.len() >= 2 {
        AttentionTier::TierOne
    } else {
        AttentionTier::TierTwo
    };
    AttentionCard {
        card_id: format!("card_{}", random_hex(8)),
        project_id: project_id.to_string(),
        brief_id: row.brief_id.clone(),
        proposal_round: None,
        ticket_id: Some(row.ticket_id.clone()),
        kind: AttentionKind::Stage3BlockedQuestion,
        tier,
        status: AttentionStatus::Open,
        title: format!("{} is blocked on a decision", row.spec.title),
        question: format!(
            "{} (agent recommends `{}`; context: {})",
            event.question, event.recommended_option, event.context
        ),
        options,
        priority: AttentionPriorityFactors {
            downstream_blocked_count,
            stage_weight: 1.5,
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

/// The card a Tier 2 high-risk operation opens; never batched, because it needs individual review.
fn tier2_approval_card(
    row: &TicketRow,
    project_id: &str,
    downstream_blocked_count: u32,
    event: &Tier2ApprovalRequestedEvent,
) -> AttentionCard {
    AttentionCard {
        card_id: format!("card_{}", random_hex(8)),
        project_id: project_id.to_string(),
        brief_id: row.brief_id.clone(),
        proposal_round: None,
        ticket_id: Some(row.ticket_id.clone()),
        kind: AttentionKind::Tier2ApprovalGate,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!("Tier 2 approval: {} on {}", event.tool_name, row.spec.title),
        question: format!(
            "The agent wants to run `{}` on `{}` ({}). Allow it or refuse it?",
            event.tool_name, event.target, event.reason
        ),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_TIER2_APPROVE.to_string(),
                label: "Allow once".to_string(),
                description: "Let this single high-risk operation run.".to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_TIER2_DENY.to_string(),
                label: "Refuse".to_string(),
                description: "Keep the operation blocked and let the agent work around it."
                    .to_string(),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count,
            stage_weight: 1.5,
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

/// The `Stage4SignOff` card: the sanitized bundle, ready for the Commander's signature.
fn stage4_sign_off_card(bundle: &AcceptanceBundle) -> AttentionCard {
    AttentionCard {
        card_id: format!("card_{}", random_hex(8)),
        project_id: bundle.project_id.clone(),
        brief_id: bundle.brief_id.clone(),
        proposal_round: None,
        ticket_id: None,
        kind: AttentionKind::Stage4SignOff,
        // A sign-off is never batched: it lands a branch.
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!("Stage 4 sign-off: {}", bundle.integration_branch),
        question: format!(
            "{} ticket(s) verified at {}: {} changed file(s), {} public contract change(s). Merge \
             the integration branch locally, or archive it as a tag?",
            bundle.ticket_reports.len(),
            bundle.head_commit_sha,
            bundle.file_diffs.len(),
            bundle.contract_diffs.len()
        ),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_ACCEPT_AND_MERGE.to_string(),
                label: "Accept & Merge".to_string(),
                description: format!(
                    "Merge {} into the local target branch.",
                    bundle.integration_branch
                ),
            },
            AttentionOption {
                option_id: CARD_OPTION_ACCEPT_AND_TAG.to_string(),
                label: "Accept & Tag".to_string(),
                description: "Archive the integration commit as a tag instead of merging."
                    .to_string(),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 3.0,
            quick_win_speed: 0.2,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: now_ms(),
        resolved_at_ms: None,
    }
}

// ---------------------------------------------------------------------------
// Web runtime: decisions, the inbox and the event stream
// ---------------------------------------------------------------------------

/// Which service owns a card's chosen option; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveRoute {
    /// `approve_and_freeze` on a `Stage2SpecGate`: instantiate the DAG.
    FreezeSpec,
    /// A Stage 2 decision the [`WorkflowEngine`] applies.
    Stage2,
    /// A `Stage4SignOff` choice: land the integration branch.
    Finalize,
    /// Anything else: record the answer and hand it to the Worker as a `DecisionReply`.
    Reply,
}

/// The owner of `option_id` on `card`.
fn resolve_route(card: &AttentionCard, option_id: &str) -> ResolveRoute {
    if card.kind == AttentionKind::Stage2SpecGate && option_id == CARD_OPTION_APPROVE_AND_FREEZE {
        return ResolveRoute::FreezeSpec;
    }
    if card.kind == AttentionKind::Stage4SignOff
        && matches!(
            option_id,
            CARD_OPTION_ACCEPT_AND_MERGE | CARD_OPTION_ACCEPT_AND_TAG
        )
    {
        return ResolveRoute::Finalize;
    }
    match Stage2Decision::from_option_id(option_id) {
        Some(_) => ResolveRoute::Stage2,
        None => ResolveRoute::Reply,
    }
}

/// The `FinalizeAcceptanceMode` a Stage 4 option selects.
fn finalize_mode(
    card: &AttentionCard,
    resolution: &AttentionResolution,
) -> Result<FinalizeAcceptanceMode, HubError> {
    match resolution.chosen_option_id.as_deref() {
        Some(CARD_OPTION_ACCEPT_AND_MERGE) => Ok(FinalizeAcceptanceMode::LocalMerge),
        Some(CARD_OPTION_ACCEPT_AND_TAG) => Ok(FinalizeAcceptanceMode::TagArchive),
        other => Err(HubError::UnknownCardOption {
            card_id: card.card_id.clone(),
            option_id: other.unwrap_or_default().to_string(),
        }),
    }
}

/// One Commander decision, as `panel-web` posts it.
///
/// The body is wider than [`AttentionResolution`] on purpose: an approval may carry the Commander's
/// inline adjustment of the ticket DAG (`ticket_dag`) and a Stage 4 sign-off may name the branch to
/// land on (`target_branch`). Who resolved the card and when are set by the Hub, never by the client.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResolveCardRequest {
    /// The option the Commander chose.
    #[serde(default)]
    pub chosen_option_id: Option<String>,
    /// Answers to the card's open questions.
    #[serde(default)]
    pub open_question_answers: Vec<QuestionAnswer>,
    /// A free-form note from the Commander.
    #[serde(default)]
    pub note: String,
    /// The Commander's adjusted ticket graph, replacing the report's `execution_plan`.
    #[serde(default)]
    pub ticket_dag: Option<TicketDAGDraft>,
    /// The local branch a Stage 4 sign-off lands on; the Hub default otherwise.
    #[serde(default)]
    pub target_branch: Option<String>,
}

/// What one resolution did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolveReply {
    /// The card the Commander decided.
    pub card_id: String,
    /// The option that was applied.
    pub chosen_option_id: String,
    /// Every card this decision closed.
    pub resolved_card_ids: Vec<String>,
    /// The Stage 3 tickets the decision dispatched.
    pub dispatched_ticket_ids: Vec<String>,
}

/// One Quick Batch decision, as `panel-web` posts it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BatchResolveRequest {
    /// The [`QuickBatch::batch_group_id`] the Commander clicked.
    pub batch_group_id: String,
    /// The option applied to every card of the group.
    #[serde(default)]
    pub chosen_option_id: Option<String>,
    /// Cards the Commander deselected: they stay open.
    #[serde(default)]
    pub exclude_card_ids: Vec<String>,
    /// A free-form note from the Commander.
    #[serde(default)]
    pub note: String,
    /// Answers applied to every card of the group.
    #[serde(default)]
    pub open_question_answers: Vec<QuestionAnswer>,
}

/// What one Quick Batch decision did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchResolveReply {
    /// The group that was resolved.
    pub batch_group_id: String,
    /// The cards this click closed, in inbox order.
    pub resolved_card_ids: Vec<String>,
    /// The cards the Commander deselected.
    pub excluded_card_ids: Vec<String>,
}

/// The inbox as `panel-web` reads it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttentionInboxResponse {
    /// Open cards, strictly descending by `priority_score`.
    pub cards: Vec<AttentionCard>,
    /// The homogeneous `Tier 1` groups a single click may resolve.
    pub batches: Vec<QuickBatch>,
    /// When this ranking was computed, in Unix milliseconds.
    pub generated_at_ms: i64,
}

/// The Hub's Web-side runtime: the inbox, the decision router, the Stage 3/4 scheduler and the SSE
/// bus, composed over one [`Db`] and one [`WorkerGateway`].
#[derive(Clone)]
pub struct WebRuntime {
    db: Db,
    gateway: Arc<WorkerGateway>,
    events: Arc<EventBus>,
    engine: Option<Arc<WorkflowEngine>>,
    scheduler: TicketScheduler,
    ranker: AttentionRanker,
}

impl std::fmt::Debug for WebRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebRuntime")
            .field("scheduler", &self.scheduler)
            .field("ranker", &self.ranker)
            .field("stage2_engine_attached", &self.engine.is_some())
            .finish_non_exhaustive()
    }
}

impl WebRuntime {
    /// Build the runtime over `db`, delivering directives through `gateway` and publishing
    /// [`HubEvent`]s on `events`.
    pub fn new(db: Db, gateway: Arc<WorkerGateway>, events: Arc<EventBus>) -> Self {
        Self {
            scheduler: TicketScheduler::new(db.clone(), Arc::clone(&gateway)),
            db,
            gateway,
            events,
            engine: None,
            ranker: AttentionRanker::default(),
        }
    }

    /// Attach the Stage 2 engine, which owns every Stage 2 decision option.
    pub fn with_stage2_engine(mut self, engine: Arc<WorkflowEngine>) -> Self {
        self.engine = Some(engine);
        self
    }

    /// Attach the Stage 2 engine from a client, sharing this runtime's `Db` and gateway.
    pub fn attach_stage2_engine(mut self, mcp: crate::mcp_client::BlindMcpClient) -> Self {
        let engine = WorkflowEngine::new(self.db.clone(), Arc::clone(&self.gateway), mcp);
        self.engine = Some(Arc::new(engine));
        self
    }

    /// Replace the scheduler's policy.
    pub fn with_scheduler_config(mut self, config: SchedulerConfig) -> Self {
        self.scheduler = self.scheduler.with_config(config);
        self
    }

    /// Replace the ROI weights.
    pub fn with_ranker_weights(mut self, weights: RankerWeights) -> Self {
        self.ranker = AttentionRanker::new(weights);
        self
    }

    /// The Stage 3/4 scheduler.
    pub fn scheduler(&self) -> &TicketScheduler {
        &self.scheduler
    }

    /// The Stage 2 engine, when one is attached.
    pub fn stage2_engine(&self) -> Option<&Arc<WorkflowEngine>> {
        self.engine.as_ref()
    }

    /// Rank the inbox as of `now_ms` and cache the scores on the cards.
    pub async fn inbox(&self, now_ms: i64) -> Result<AttentionInbox, HubError> {
        let cards = self.db.open_attention_cards().await?;
        let graphs = self.ticket_graphs(&cards).await?;
        let inbox = self.ranker.rank(cards, &graphs, now_ms);

        let rankings: Vec<AttentionRanking> = inbox
            .cards
            .iter()
            .map(|card| AttentionRanking {
                card_id: card.card_id.clone(),
                priority_score: card.priority_score,
                batch_group_id: card.batch_group_id.clone(),
            })
            .collect();
        self.db.record_attention_ranking(&rankings).await?;
        Ok(inbox)
    }

    /// Apply one ingested Worker event, publishing the frames the console needs.
    ///
    /// Stage 2 events go to the [`WorkflowEngine`] (which may leave a `solution-mcp` job in flight,
    /// handed to its background driver); Stage 3/4 events go to the [`TicketScheduler`]; agent
    /// telemetry is forwarded to the event bus unchanged.
    pub async fn apply_event(&self, event: &WorkerEvent) -> Result<(), HubError> {
        match event {
            WorkerEvent::BaselineScanned(_)
            | WorkerEvent::Stage2ExploreCompleted(_)
            | WorkerEvent::Stage2CompareCompleted(_)
            | WorkerEvent::Stage2Failed(_) => self.apply_stage2(event).await,
            WorkerEvent::AgentHeartbeat(heartbeat) => {
                self.events.publish(HubEvent::AgentTelemetry {
                    heartbeat: heartbeat.clone(),
                });
                Ok(())
            }
            WorkerEvent::SessionEnded(event) => {
                self.events.publish(HubEvent::SessionEnded {
                    event: event.clone(),
                });
                Ok(())
            }
            other => {
                self.publish(self.scheduler.apply_event(other).await?);
                Ok(())
            }
        }
    }

    /// Resolve one card, routing the decision to the service that owns its option.
    pub async fn resolve_card(
        &self,
        card_id: &str,
        request: &ResolveCardRequest,
        commander: &str,
    ) -> Result<ResolveReply, HubError> {
        let card = self
            .db
            .attention_card(card_id)
            .await?
            .ok_or_else(|| HubError::UnknownCard(card_id.to_string()))?;
        if card.status != AttentionStatus::Open {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(card.status),
            });
        }
        let resolution = self.resolution_for(&card, request, commander)?;

        let before_brief = self.db.brief(&card.brief_id).await?;
        let before_cards = self.db.brief_attention_cards(&card.brief_id).await?;

        let option_id = resolution.chosen_option_id.clone().unwrap_or_default();
        let mut events = match resolve_route(&card, &option_id) {
            ResolveRoute::FreezeSpec => {
                self.scheduler
                    .freeze_spec(&card, request.ticket_dag.clone(), &resolution)
                    .await?
            }
            ResolveRoute::Finalize => {
                let mode = finalize_mode(&card, &resolution)?;
                self.scheduler
                    .finalize_acceptance(&card, &resolution, mode, request.target_branch.clone())
                    .await?
            }
            ResolveRoute::Stage2 => self.decide_stage2(&card, &resolution).await?,
            ResolveRoute::Reply => self.reply(&card, &resolution).await?,
        };

        events.extend(self.substate_change(before_brief, &card.brief_id).await?);
        let after_cards = self.db.brief_attention_cards(&card.brief_id).await?;
        events.extend(superseded_frames(&before_cards, &after_cards));

        let dispatched_ticket_ids = events
            .iter()
            .filter_map(|event| match event {
                HubEvent::TicketStatusChanged {
                    ticket_id,
                    to: TicketStatus::Ready,
                    ..
                } => Some(ticket_id.clone()),
                _ => None,
            })
            .collect();
        self.publish(events);

        // A Stage 2 rejection supersedes its gate rather than resolving it, so the reply reports what
        // actually happened to the card instead of what the option was called.
        let resolved_card_ids = match self.db.attention_card(card_id).await? {
            Some(after) if after.status == AttentionStatus::Resolved => vec![card_id.to_string()],
            _ => Vec::new(),
        };
        Ok(ResolveReply {
            card_id: card.card_id,
            chosen_option_id: option_id,
            resolved_card_ids,
            dispatched_ticket_ids,
        })
    }

    /// Resolve every selected card of one Quick Batch.
    ///
    /// The reply-only cards of the group are closed in **one transaction** and each gets its own
    /// `HubCommand::DecisionReply`. A card whose option is owned by another service (a Stage 2
    /// decision, or a Stage 4 sign-off) is applied by that service one card at a time, because those
    /// decisions advance a state machine — the batch still resolves them all in one gesture.
    pub async fn resolve_batch(
        &self,
        request: &BatchResolveRequest,
        commander: &str,
    ) -> Result<BatchResolveReply, HubError> {
        let inbox = self.inbox(now_ms()).await?;
        let batch = inbox
            .batches
            .iter()
            .find(|batch| batch.batch_group_id == request.batch_group_id)
            .ok_or_else(|| HubError::UnknownBatch(request.batch_group_id.clone()))?;

        let selected: Vec<String> = batch
            .card_ids
            .iter()
            .filter(|card_id| !request.exclude_card_ids.contains(card_id))
            .cloned()
            .collect();

        let mut resolved_card_ids = Vec::new();
        let mut reply_only: Vec<(AttentionCard, AttentionResolution)> = Vec::new();
        for card_id in &selected {
            let card = self
                .db
                .attention_card(card_id)
                .await?
                .ok_or_else(|| HubError::UnknownCard(card_id.clone()))?;
            if card.status != AttentionStatus::Open {
                continue;
            }
            let request = ResolveCardRequest {
                chosen_option_id: request.chosen_option_id.clone(),
                open_question_answers: request.open_question_answers.clone(),
                note: request.note.clone(),
                ticket_dag: None,
                target_branch: None,
            };
            let resolution = self.resolution_for(&card, &request, commander)?;
            let option_id = resolution.chosen_option_id.clone().unwrap_or_default();
            if resolve_route(&card, &option_id) == ResolveRoute::Reply {
                reply_only.push((card, resolution));
            } else {
                let reply = self
                    .resolve_card(&card.card_id, &request, commander)
                    .await?;
                resolved_card_ids.extend(reply.resolved_card_ids);
            }
        }

        if !reply_only.is_empty() {
            // One Commander gesture, one write: the whole selected half of the batch lands or none
            // of it does.
            let resolutions: Vec<AttentionResolution> = reply_only
                .iter()
                .map(|(_, resolution)| resolution.clone())
                .collect();
            self.db
                .resolve_attention_cards(&resolutions, now_ms())
                .await?;

            let mut events = Vec::new();
            for (card, resolution) in &reply_only {
                self.reply_to_worker(card, resolution).await?;
                events.push(HubEvent::AttentionCardResolved {
                    card_id: card.card_id.clone(),
                    card_kind: card.kind,
                    resolution: resolution.clone(),
                });
                resolved_card_ids.push(card.card_id.clone());
            }
            self.publish(events);
        }

        Ok(BatchResolveReply {
            batch_group_id: request.batch_group_id.clone(),
            resolved_card_ids,
            excluded_card_ids: request.exclude_card_ids.clone(),
        })
    }

    // -- internals ---------------------------------------------------------

    /// A [`WorkflowEngine`] step, plus the frames it implies.
    async fn decide_stage2(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let engine = self
            .engine
            .as_ref()
            .ok_or(HubError::Stage2EngineUnavailable)?;
        let reply = engine.decide(resolution).await?;

        let mut events = vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }];
        if let Some(opened) = reply.card {
            events.push(HubEvent::AttentionCardCreated { card: opened });
        }
        // A Stage 2.2 refinement leaves a `solution-mcp` job in flight.
        engine.spawn_driver(reply.step);
        Ok(events)
    }

    /// The Hub records the Commander's answer and hands it to the Worker.
    async fn reply(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let resolved = self
            .db
            .resolve_attention_card(resolution, resolution.resolved_at_ms)
            .await?;
        if !resolved {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(card.status),
            });
        }
        self.reply_to_worker(card, resolution).await?;
        Ok(vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }])
    }

    /// Enqueue one `HubCommand::DecisionReply` for `resolution` on `card`'s project Worker.
    async fn reply_to_worker(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<(), HubError> {
        let project = self
            .db
            .project(&card.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(card.project_id.clone()))?;
        let worker_id = project
            .worker_id
            .clone()
            .ok_or_else(|| HubError::UnboundProject(card.project_id.clone()))?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&card.project_id),
                HubCommand::DecisionReply(DecisionReplyCommand {
                    resolutions: vec![resolution.clone()],
                }),
            )
            .await?;
        Ok(())
    }

    /// Build the [`AttentionResolution`] `request` describes, attributed to `commander`.
    fn resolution_for(
        &self,
        card: &AttentionCard,
        request: &ResolveCardRequest,
        commander: &str,
    ) -> Result<AttentionResolution, HubError> {
        let option_id =
            request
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
        Ok(AttentionResolution {
            card_id: card.card_id.clone(),
            resolution_kind: AttentionResolutionKind::Resolved,
            chosen_option_id: Some(option_id),
            open_question_answers: request.open_question_answers.clone(),
            note: request.note.clone(),
            resolved_by: commander.to_string(),
            resolved_at_ms: now_ms(),
        })
    }

    /// The `Stage2SubstateChanged` frame for `brief_id`, when the sub-state actually moved.
    async fn substate_change(
        &self,
        before: Option<crate::db::BriefRow>,
        brief_id: &str,
    ) -> Result<Vec<HubEvent>, HubError> {
        let (Some(before), Some(after)) = (before, self.db.brief(brief_id).await?) else {
            return Ok(Vec::new());
        };
        if before.stage2_substate == after.stage2_substate {
            return Ok(Vec::new());
        }
        Ok(vec![HubEvent::Stage2SubstateChanged {
            brief_id: after.brief_id.clone(),
            project_id: after.project_id.clone(),
            proposal_round: after.active_round,
            from: before.stage2_substate,
            to: after.stage2_substate,
        }])
    }

    /// The Stage 2 event path: engine first, then the frames only the Hub can observe.
    async fn apply_stage2(&self, event: &WorkerEvent) -> Result<(), HubError> {
        let engine = self
            .engine
            .as_ref()
            .ok_or(HubError::Stage2EngineUnavailable)?;
        let brief_id = stage2_brief_id(event);
        let before = match brief_id {
            Some(brief_id) => self.db.brief(brief_id).await?,
            None => None,
        };

        let reply = engine.apply_event(event).await?;
        if let Some(card) = reply.card {
            self.events.publish(HubEvent::AttentionCardCreated { card });
        }
        if let Some(brief_id) = brief_id {
            for frame in self.substate_change(before, brief_id).await? {
                self.events.publish(frame);
            }
        }
        engine.spawn_driver(reply.step);
        Ok(())
    }

    /// The frozen ticket graph of every brief the open cards belong to.
    async fn ticket_graphs(
        &self,
        cards: &[AttentionCard],
    ) -> Result<BTreeMap<String, TicketGraph>, HubError> {
        let briefs: BTreeSet<&str> = cards.iter().map(|card| card.brief_id.as_str()).collect();
        let mut graphs = BTreeMap::new();
        for brief_id in briefs {
            let tickets = self.db.tickets(brief_id).await?;
            if tickets.is_empty() {
                continue;
            }
            graphs.insert(
                brief_id.to_string(),
                TicketGraph::from_dependencies(
                    tickets
                        .iter()
                        .map(|row| (row.ticket_id.clone(), row.depends_on.clone())),
                ),
            );
        }
        Ok(graphs)
    }

    /// Publish every frame of `events`.
    fn publish(&self, events: Vec<HubEvent>) {
        for event in events {
            self.events.publish(event);
        }
    }
}

/// Every card that left the inbox because its round was superseded between two reads.
fn superseded_frames(before: &[AttentionCard], after: &[AttentionCard]) -> Vec<HubEvent> {
    before
        .iter()
        .filter(|card| card.status == AttentionStatus::Open)
        .filter_map(|card| {
            let now = after.iter().find(|other| other.card_id == card.card_id)?;
            (now.status == AttentionStatus::Superseded).then(|| HubEvent::AttentionCardSuperseded {
                card_id: card.card_id.clone(),
                brief_id: card.brief_id.clone(),
                proposal_round: card.proposal_round,
                superseded_at_ms: now.resolved_at_ms.unwrap_or_default(),
            })
        })
        .collect()
}

/// The requirement a Stage 2 event names, when it names one.
fn stage2_brief_id(event: &WorkerEvent) -> Option<&str> {
    match event {
        WorkerEvent::Stage2ExploreCompleted(event) => Some(event.brief_id.as_str()),
        WorkerEvent::Stage2CompareCompleted(event) => Some(event.brief_id.as_str()),
        WorkerEvent::Stage2Failed(event) => Some(event.brief_id.as_str()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /api/v1/attention-inbox`: the open cards, ranked, with their Quick Batches.
pub async fn attention_inbox(
    State(state): State<AppState>,
) -> Result<Json<AttentionInboxResponse>, WebError> {
    let generated_at_ms = now_ms();
    let inbox = state.web.inbox(generated_at_ms).await?;
    Ok(Json(AttentionInboxResponse {
        cards: inbox.cards,
        batches: inbox.batches,
        generated_at_ms,
    }))
}

/// `POST /api/v1/attention-inbox/{card_id}/resolve`: one Commander decision.
pub async fn resolve_card_route(
    State(state): State<AppState>,
    Path(card_id): Path<String>,
    session: WebSession,
    Json(request): Json<ResolveCardRequest>,
) -> Result<Json<ResolveReply>, WebError> {
    Ok(Json(
        state
            .web
            .resolve_card(&card_id, &request, &session.username)
            .await?,
    ))
}

/// `POST /api/v1/attention-inbox/batch-resolve`: one Quick Batch decision.
pub async fn batch_resolve_route(
    State(state): State<AppState>,
    session: WebSession,
    Json(request): Json<BatchResolveRequest>,
) -> Result<Json<BatchResolveReply>, WebError> {
    Ok(Json(
        state.web.resolve_batch(&request, &session.username).await?,
    ))
}

/// `GET /api/v1/events/stream`: the SSE frames that keep `panel-web` live.
///
/// A `Lagged` receiver means the console missed frames rather than that the Hub should slow down, so
/// the gap is dropped and the client re-syncs from the inbox on reconnect.
pub async fn event_stream(
    State(state): State<AppState>,
    _session: WebSession,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let frames = BroadcastStream::new(state.events.subscribe()).filter_map(|frame| match frame {
        Ok(event) => Some(Ok(sse_frame(&event))),
        Err(_lagged) => None,
    });
    Sse::new(frames).keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
}

/// One SSE frame: the event name plus the JSON payload.
fn sse_frame(event: &HubEvent) -> Event {
    let payload = serde_json::to_string(event).unwrap_or_else(|_| "{}".to_string());
    Event::default().event(event.kind()).data(payload)
}

/// Everything the Web API can fail a request with.
///
/// Mirrors [`crate::auth::ApiError`]'s body — a stable machine-readable `error` code plus a
/// human-readable `message` — so `panel-web` renders one error shape whatever island answered. It is
/// a separate type because the mapping input is [`HubError`]: a card that is already resolved is a
/// `409`, not the generic `500` a storage failure deserves.
#[derive(Debug)]
pub struct WebError {
    status: StatusCode,
    code: &'static str,
    message: String,
    detail: Option<String>,
}

impl WebError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            detail: None,
        }
    }

    fn internal(err: impl std::fmt::Display) -> Self {
        Self {
            detail: Some(err.to_string()),
            ..Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "internal server error",
            )
        }
    }
}

impl From<HubError> for WebError {
    fn from(err: HubError) -> Self {
        let message = err.to_string();
        match &err {
            // Storage and transport faults stay server-side: their text can name tables and paths.
            HubError::Db(_) | HubError::Gateway(_) => Self::internal(err),
            HubError::UnknownCard(_)
            | HubError::UnknownBrief(_)
            | HubError::UnknownProject(_)
            | HubError::UnknownBatch(_)
            | HubError::MissingAcceptanceBundle(_)
            | HubError::MissingRoundArtifact { .. } => {
                Self::new(StatusCode::NOT_FOUND, "not_found", message)
            }
            HubError::CardNotOpen { .. }
            | HubError::StaleRound { .. }
            | HubError::AcceptanceNotReady { .. }
            | HubError::DecisionNotOwned { .. } => {
                Self::new(StatusCode::CONFLICT, "conflict", message)
            }
            HubError::Stage2EngineUnavailable => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "stage2_engine_unavailable",
                message,
            ),
            HubError::UnknownCardOption { .. }
            | HubError::UnansweredOpenQuestions { .. }
            | HubError::ReportMismatch { .. }
            | HubError::BundleMismatch { .. }
            | HubError::Dag(_)
            | HubError::Stage2(_)
            | HubError::Transition(_)
            | HubError::Report(_) => {
                Self::new(StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", message)
            }
            _ => Self::internal(err),
        }
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        if let Some(detail) = &self.detail {
            eprintln!(
                "panel-hub: {} {} failed: {detail}",
                self.status.as_u16(),
                self.code
            );
        }
        (
            self.status,
            Json(json!({ "error": self.code, "message": self.message })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    //! Stage 3/4 and Web API tests, one per acceptance criterion of ticket 07.
    //!
    //! The Web API is exercised where the console exercises it — `tower::ServiceExt::oneshot` against
    //! the real [`crate::router`], over a real SQLite WAL database — and the Stage 3 scheduler where
    //! the Worker event stream would reach it: [`WebRuntime::apply_event`]. Stage 2 is driven in
    //! `fast_track` mode, so no `solution-mcp` double is needed: the point of these tests is the
    //! ticket DAG, not the blind proposal round (that is `workflow_engine`'s).

    use super::*;
    use crate::auth::{hash_password, CSRF_HEADER};
    use crate::db::sha256_hex;
    use crate::mcp_client::fixtures::{
        sample_brief, sample_dag, sample_repo_facts, sample_report, sample_worker_proposal,
    };
    use crate::mcp_client::BlindMcpClient;
    use crate::{router, AuthConfig};
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request};
    use axum::Router;
    use http_body_util::BodyExt;
    use panel_protocol::domain::{
        FileDiffSummary, RequirementBrief, VerifyCmdResult, VerifyPhase, VerifyReport,
    };
    use panel_protocol::state::AgentRunState;
    use panel_protocol::wire::{
        AcceptanceBundleReadyEvent, Stage2CompareCompletedEvent, Stage2ExploreCompletedEvent,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    const HEAD_COMMIT: &str = "b847ef5";
    const NODE_TOKEN: &str = "node_token_for_tests";
    const USERNAME: &str = "commander";
    const PASSWORD: &str = "correct-horse-battery-staple";
    /// The enum a Stage 3 agent offers when it asks whether to reuse the existing helper.
    const AGENT_OPTIONS: [&str; 2] = ["reuse", "extract"];

    struct Harness {
        _dir: tempfile::TempDir,
        state: AppState,
        app: Router,
        db: Db,
        worker_id: String,
        project_id: String,
        brief: RequirementBrief,
        cookie: String,
        csrf: String,
    }

    async fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open database");
        db.init().await.expect("init schema");
        db.create_user(USERNAME, &hash_password(PASSWORD).expect("hash"), now_ms())
            .await
            .expect("commander account");
        let worker_id = db
            .insert_worker("work-wsl-01", &sha256_hex(NODE_TOKEN))
            .await
            .expect("register worker");
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");

        // The fast-track flow below never calls `solution-mcp`, so the client is inert; it is
        // attached because `WorkflowEngine` owns the Stage 2 decision options.
        let state = AppState::new(db.clone(), AuthConfig::default()).with_stage2_engine(
            BlindMcpClient::new("http://127.0.0.1:9/mcp", "mcp_unused_token"),
        );
        let app = router(state.clone());

        let mut brief = sample_brief(true);
        brief.project_id = project_id.clone();

        let mut harness = Harness {
            _dir: dir,
            state,
            app,
            db,
            worker_id,
            project_id,
            brief,
            cookie: String::new(),
            csrf: String::new(),
        };
        let (cookie, csrf) = harness.login().await;
        harness.cookie = cookie;
        harness.csrf = csrf;
        harness
    }

    fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request")
    }

    fn empty_request(method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    fn with_session(mut request: Request<Body>, cookie: &str) -> Request<Body> {
        request.headers_mut().insert(
            header::COOKIE,
            header::HeaderValue::from_str(cookie).expect("cookie"),
        );
        request
    }

    fn with_csrf(mut request: Request<Body>, csrf: &str) -> Request<Body> {
        request.headers_mut().insert(
            header::HeaderName::from_static(CSRF_HEADER),
            header::HeaderValue::from_str(csrf).expect("csrf"),
        );
        request
    }

    impl Harness {
        async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
            let response = self.app.clone().oneshot(request).await.expect("route");
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 22)
                .await
                .expect("body");
            let body = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap_or(Value::Null)
            };
            (status, headers, body)
        }

        async fn login(&self) -> (String, String) {
            let (status, headers, body) = self
                .send(json_request(
                    "POST",
                    "/api/v1/auth/login",
                    &json!({ "username": USERNAME, "password": PASSWORD }),
                ))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let raw = headers
                .get(header::SET_COOKIE)
                .expect("set-cookie")
                .to_str()
                .expect("ascii cookie");
            let token = raw
                .split(';')
                .next()
                .and_then(|pair| pair.split_once('='))
                .map(|(_, value)| value.to_string())
                .expect("session token");
            let csrf = body["csrf_token"].as_str().expect("csrf").to_string();
            (format!("panel_session={token}"), csrf)
        }

        async fn get_json(&self, uri: &str) -> (StatusCode, Value) {
            let (status, _headers, body) = self
                .send(with_session(empty_request("GET", uri), &self.cookie))
                .await;
            (status, body)
        }

        async fn post_json(&self, uri: &str, body: &Value) -> (StatusCode, Value) {
            let request = with_csrf(
                with_session(json_request("POST", uri, body), &self.cookie),
                &self.csrf,
            );
            let (status, _headers, body) = self.send(request).await;
            (status, body)
        }

        /// Freeze `brief` and open its first Stage 2 round.
        async fn freeze(&self, brief: &RequirementBrief) {
            self.state
                .web
                .stage2_engine()
                .expect("a Stage 2 engine is attached")
                .freeze_brief(brief, HEAD_COMMIT)
                .await
                .expect("freeze the brief");
        }

        /// Drive a `fast_track` brief to its open `Stage2SpecGate` card.
        ///
        /// Stage 2.1's upload dispatches the comparison (no blind proposal in fast-track mode) and
        /// Stage 2.3's report moves the brief to `WaitDecision`, which is what opens the gate.
        async fn reach_spec_gate(&self, brief: &RequirementBrief) -> AttentionCard {
            self.freeze(brief).await;
            self.state
                .web
                .apply_event(&WorkerEvent::Stage2ExploreCompleted(
                    Stage2ExploreCompletedEvent {
                        brief_id: brief.brief_id.clone(),
                        proposal_round: 1,
                        repo_facts: sample_repo_facts(),
                        worker_proposal: sample_worker_proposal(),
                    },
                ))
                .await
                .expect("Stage 2.1 finished");

            let mut report = sample_report(true, 1);
            report.brief_id = brief.brief_id.clone();
            report.project_id = brief.project_id.clone();
            self.state
                .web
                .apply_event(&WorkerEvent::Stage2CompareCompleted(
                    Stage2CompareCompletedEvent {
                        brief_id: brief.brief_id.clone(),
                        proposal_round: 1,
                        report,
                    },
                ))
                .await
                .expect("Stage 2.3 finished");

            self.open_cards()
                .await
                .into_iter()
                .find(|card| card.kind == AttentionKind::Stage2SpecGate)
                .expect("the report opens the spec gate")
        }

        /// Approve the harness brief's spec gate with the report's own ticket plan.
        async fn approve_diamond(&self) -> AttentionCard {
            let card = self.reach_spec_gate(&self.brief).await;
            let (status, body) = self
                .post_json(
                    &format!("/api/v1/attention-inbox/{}/resolve", card.card_id),
                    &json!({
                        "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                        "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                        "note": "freeze the diamond",
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            card
        }

        async fn tickets(&self, brief_id: &str) -> Vec<crate::db::TicketRow> {
            self.db.tickets(brief_id).await.expect("read tickets")
        }

        async fn ticket_status(&self, ticket_id: &str) -> TicketStatus {
            self.tickets(&self.brief.brief_id)
                .await
                .into_iter()
                .find(|row| row.ticket_id == ticket_id)
                .expect("the ticket exists")
                .status
        }

        async fn open_cards(&self) -> Vec<AttentionCard> {
            self.db.open_attention_cards().await.expect("open cards")
        }

        async fn card_status(&self, card_id: &str) -> AttentionStatus {
            self.db
                .attention_card(card_id)
                .await
                .expect("read card")
                .expect("the card exists")
                .status
        }

        async fn outbox(&self) -> Vec<HubCommand> {
            self.db
                .unacked_outbox_commands(&self.worker_id)
                .await
                .expect("read the outbox")
                .iter()
                .map(|row| {
                    serde_json::from_str::<HubCommand>(&row.payload_json).expect("directive")
                })
                .collect()
        }

        /// Every dispatched ticket, as `(ticket_id, integration_head_sha)`, in dispatch order.
        async fn dispatched_tickets(&self) -> Vec<(String, String)> {
            self.outbox()
                .await
                .into_iter()
                .filter_map(|command| match command {
                    HubCommand::DispatchTicket(command) => Some((
                        command.ticket.ticket_id.clone(),
                        command.integration_head_sha.clone(),
                    )),
                    _ => None,
                })
                .collect()
        }

        async fn send_status(&self, ticket_id: &str, from: TicketStatus, to: TicketStatus) {
            self.state
                .web
                .apply_event(&WorkerEvent::TicketStatusChanged(
                    TicketStatusChangedEvent {
                        ticket_id: ticket_id.to_string(),
                        from,
                        to,
                        verify_report: None,
                    },
                ))
                .await
                .expect("ticket status change");
        }

        async fn send_succeeded(&self, ticket_id: &str, commit: &str) {
            self.state
                .web
                .apply_event(&WorkerEvent::TicketSucceeded(TicketSucceededEvent {
                    ticket_id: ticket_id.to_string(),
                    integration_commit_sha: commit.to_string(),
                    verify_report: verify_report(ticket_id, VerifyPhase::PhaseB),
                }))
                .await
                .expect("ticket succeeded");
        }

        /// Walk a ticket from wherever it stands to `Succeeded`, phase by phase.
        async fn run_ticket(&self, ticket_id: &str, commit: &str) {
            let mut current = self.ticket_status(ticket_id).await;
            for next in [
                TicketStatus::Running,
                TicketStatus::VerifyingTicket,
                TicketStatus::MergingIntegration,
            ] {
                if next == current {
                    continue;
                }
                self.send_status(ticket_id, current, next).await;
                current = next;
            }
            self.send_succeeded(ticket_id, commit).await;
        }

        /// The sanitized sign-off package a Worker uploads for `brief`.
        fn bundle(&self, brief: &RequirementBrief, head_commit_sha: &str) -> AcceptanceBundle {
            AcceptanceBundle {
                project_id: brief.project_id.clone(),
                brief_id: brief.brief_id.clone(),
                head_commit_sha: head_commit_sha.to_string(),
                integration_branch: integration_branch(&brief.brief_id),
                file_diffs: vec![FileDiffSummary {
                    path: "<REPO_ROOT>/crates/panel-hub/src/db.rs".to_string(),
                    additions: 320,
                    deletions: 4,
                }],
                contract_diffs: vec![],
                ticket_reports: vec![verify_report("T1", VerifyPhase::PhaseB)],
                global_verify_report: VerifyReport {
                    ticket_id: None,
                    phase: VerifyPhase::GlobalAcceptance,
                    results: vec![],
                    passed: true,
                    ran_at_ms: 1_732_000_900_000,
                },
                generated_at_ms: 1_732_000_900_000,
            }
        }

        /// Insert an attention card directly, for the ranking fixtures the flows cannot age.
        async fn seed_card(&self, card: AttentionCard) -> AttentionCard {
            self.db
                .insert_attention_card(&card)
                .await
                .expect("seed card");
            card
        }
    }

    fn verify_report(ticket_id: &str, phase: VerifyPhase) -> VerifyReport {
        VerifyReport {
            ticket_id: Some(ticket_id.to_string()),
            phase,
            results: vec![VerifyCmdResult {
                command: format!("cargo test -p panel-hub {}", ticket_id.to_lowercase()),
                exit_code: 0,
                duration_ms: 1_240,
                log_tail: "test result: ok".to_string(),
            }],
            passed: true,
            ran_at_ms: 1_732_000_500_000,
        }
    }

    fn option(option_id: &str) -> AttentionOption {
        AttentionOption {
            option_id: option_id.to_string(),
            label: option_id.to_string(),
            description: String::new(),
        }
    }

    /// A `Tier 1` binary card, the shape Quick Batch groups.
    fn seeded_binary_card(
        card_id: &str,
        brief_id: &str,
        project_id: &str,
        options: &[&str],
        created_at_ms: i64,
    ) -> AttentionCard {
        AttentionCard {
            card_id: card_id.to_string(),
            project_id: project_id.to_string(),
            brief_id: brief_id.to_string(),
            proposal_round: None,
            ticket_id: None,
            kind: AttentionKind::Stage3BlockedQuestion,
            tier: AttentionTier::TierOne,
            status: AttentionStatus::Open,
            title: card_id.to_string(),
            question: format!("{card_id}?"),
            options: options.iter().map(|id| option(id)).collect(),
            priority: AttentionPriorityFactors {
                downstream_blocked_count: 0,
                stage_weight: 1.5,
                quick_win_speed: 0.5,
                business_priority: 0.0,
                wait_age_ms: 0,
            },
            priority_score: 0.0,
            batch_group_id: None,
            created_at_ms,
            resolved_at_ms: None,
        }
    }

    // -- criterion 1: approving the spec gate -------------------------------

    #[tokio::test]
    async fn approving_the_spec_gate_freezes_the_dag_and_dispatches_its_roots() {
        let h = harness().await;
        let card = h.reach_spec_gate(&h.brief).await;

        // The Commander's inline adjustment: drop the sink, so the accepted graph is T1 -> (T2, T3).
        let mut adjusted = sample_dag();
        adjusted.tickets.retain(|ticket| ticket.ticket_id != "T4");

        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", card.card_id),
                &json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                    "note": "freeze the adjusted plan",
                    "ticket_dag": adjusted,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dispatched_ticket_ids"], json!(["T1"]));

        // The brief left Stage 2 and the project entered Stage 3.
        let brief =
            h.db.brief(&h.brief.brief_id)
                .await
                .expect("load brief")
                .expect("the brief exists");
        assert_eq!(brief.stage2_substate, Stage2SubState::SpecFrozen);
        let project =
            h.db.project(&h.project_id)
                .await
                .expect("load project")
                .expect("the project exists");
        assert_eq!(project.current_stage, WorkflowStage::Implement);

        // Every ticket of the adjusted draft exists, roots ready, the rest pending.
        let tickets = h.tickets(&h.brief.brief_id).await;
        assert_eq!(
            tickets.len(),
            3,
            "the Commander's graph, not the report's three-plus-one"
        );
        let status_of = |ticket_id: &str| {
            tickets
                .iter()
                .find(|row| row.ticket_id == ticket_id)
                .expect("the ticket exists")
                .status
        };
        assert_eq!(status_of("T1"), TicketStatus::Ready);
        assert_eq!(status_of("T2"), TicketStatus::Pending);
        assert_eq!(status_of("T3"), TicketStatus::Pending);

        let t2 = tickets
            .iter()
            .find(|row| row.ticket_id == "T2")
            .expect("T2 exists");
        assert_eq!(t2.depends_on, vec!["T1".to_string()]);
        assert_eq!(t2.spec.integration_branch, "panel/brief-stage2/integration");
        assert_eq!(t2.spec.max_verify_retries, DEFAULT_MAX_VERIFY_RETRIES);
        assert_eq!(
            t2.spec.depends_on,
            vec!["T1".to_string()],
            "the frozen spec carries its dependencies"
        );

        // Exactly the root was dispatched, from the commit the round was explored at.
        assert_eq!(
            h.dispatched_tickets().await,
            vec![("T1".to_string(), HEAD_COMMIT.to_string())],
            "only depends_on == [] is dispatchable"
        );

        assert_eq!(
            h.card_status(&card.card_id).await,
            AttentionStatus::Resolved
        );
    }

    #[tokio::test]
    async fn an_approval_with_an_unanswered_mandatory_question_is_refused() {
        let h = harness().await;
        let card = h.reach_spec_gate(&h.brief).await;

        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", card.card_id),
                &json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(h.card_status(&card.card_id).await, AttentionStatus::Open);
        assert!(
            h.tickets(&h.brief.brief_id).await.is_empty(),
            "a refused approval instantiates nothing"
        );
    }

    #[tokio::test]
    async fn an_approval_of_a_cyclic_dag_is_refused_by_the_m1_validator() {
        let h = harness().await;
        let card = h.reach_spec_gate(&h.brief).await;

        let mut cyclic = sample_dag();
        cyclic.tickets.reverse(); // T4 -> T3 -> T1 and T4 -> T2 -> T1: still acyclic, so close a loop
        cyclic
            .tickets
            .iter_mut()
            .find(|ticket| ticket.ticket_id == "T1")
            .expect("T1 exists")
            .depends_on = vec!["T4".to_string()];

        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", card.card_id),
                &json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                    "ticket_dag": cyclic,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("cycle"));
        assert_eq!(h.card_status(&card.card_id).await, AttentionStatus::Open);
    }

    // -- criterion 2: topological unlocking ---------------------------------

    #[tokio::test]
    async fn ticket_succeeded_unlocks_the_diamond_one_level_at_a_time() {
        let h = harness().await;
        h.approve_diamond().await;
        assert_eq!(
            h.dispatched_tickets().await,
            vec![("T1".to_string(), HEAD_COMMIT.to_string())],
            "the diamond starts at its root"
        );

        // T1 lands: both arms unlock together.
        h.run_ticket("T1", "land-t1").await;
        assert_eq!(h.ticket_status("T2").await, TicketStatus::Ready);
        assert_eq!(h.ticket_status("T3").await, TicketStatus::Ready);
        assert_eq!(
            h.ticket_status("T4").await,
            TicketStatus::Pending,
            "the sink waits for both arms"
        );
        let dispatched = h.dispatched_tickets().await;
        assert_eq!(
            dispatched,
            vec![
                ("T1".to_string(), HEAD_COMMIT.to_string()),
                ("T2".to_string(), "land-t1".to_string()),
                ("T3".to_string(), "land-t1".to_string()),
            ],
            "both arms are dispatched from the integration head T1 landed"
        );

        // T2 alone keeps the sink pending.
        h.run_ticket("T2", "land-t2").await;
        assert_eq!(h.ticket_status("T4").await, TicketStatus::Pending);
        assert!(
            !h.dispatched_tickets()
                .await
                .iter()
                .any(|(ticket_id, _)| ticket_id == "T4"),
            "one arm is not both arms"
        );

        // T3 lands: the sink unlocks immediately.
        h.run_ticket("T3", "land-t3").await;
        assert_eq!(h.ticket_status("T4").await, TicketStatus::Ready);
        assert_eq!(
            h.dispatched_tickets().await.last(),
            Some(&("T4".to_string(), "land-t3".to_string())),
            "the sink is dispatched as soon as its last dependency succeeds"
        );
    }

    #[tokio::test]
    async fn a_replayed_ticket_succeeded_unlocks_and_dispatches_exactly_once() {
        let h = harness().await;
        h.approve_diamond().await;
        h.run_ticket("T1", "land-t1").await;
        let before = h.dispatched_tickets().await.len();

        // The Worker retries its batch: the same `TicketSucceeded` arrives twice.
        h.send_succeeded("T1", "land-t1").await;
        h.send_succeeded("T1", "land-t1").await;

        assert_eq!(
            h.dispatched_tickets().await.len(),
            before,
            "a replayed success must not dispatch the arms twice"
        );
        assert_eq!(h.ticket_status("T2").await, TicketStatus::Ready);
    }

    // -- criterion 3: Stage 4 ----------------------------------------------

    #[tokio::test]
    async fn the_acceptance_bundle_opens_the_sign_off_and_its_resolution_dispatches_the_merge() {
        let h = harness().await;
        h.approve_diamond().await;

        // An early bundle is refused: acceptance signs off finished work.
        let early = h
            .state
            .web
            .apply_event(&WorkerEvent::AcceptanceBundleReady(
                AcceptanceBundleReadyEvent {
                    bundle: h.bundle(&h.brief, "land-t4"),
                },
            ))
            .await;
        assert!(
            matches!(early, Err(HubError::AcceptanceNotReady { .. })),
            "an early bundle must be refused, got {early:?}"
        );

        for (ticket_id, commit) in [
            ("T1", "land-t1"),
            ("T2", "land-t2"),
            ("T3", "land-t3"),
            ("T4", "land-t4"),
        ] {
            h.run_ticket(ticket_id, commit).await;
        }

        h.state
            .web
            .apply_event(&WorkerEvent::AcceptanceBundleReady(
                AcceptanceBundleReadyEvent {
                    bundle: h.bundle(&h.brief, "land-t4"),
                },
            ))
            .await
            .expect("the bundle is accepted");

        let project =
            h.db.project(&h.project_id)
                .await
                .expect("load project")
                .expect("the project exists");
        assert_eq!(project.current_stage, WorkflowStage::Accept);

        let sign_off = h
            .open_cards()
            .await
            .into_iter()
            .find(|card| card.kind == AttentionKind::Stage4SignOff)
            .expect("the bundle opens the sign-off card");
        assert_eq!(
            sign_off.tier,
            AttentionTier::TierTwo,
            "a sign-off is never batched"
        );

        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", sign_off.card_id),
                &json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let finalize = h
            .outbox()
            .await
            .into_iter()
            .find_map(|command| match command {
                HubCommand::FinalizeAcceptance(command) => Some(command),
                _ => None,
            })
            .expect("the sign-off lands the integration branch");
        assert_eq!(finalize.brief_id, h.brief.brief_id);
        assert_eq!(
            finalize.integration_branch,
            "panel/brief-stage2/integration"
        );
        assert_eq!(finalize.integration_commit_sha, "land-t4");
        assert_eq!(finalize.target_branch, DEFAULT_TARGET_BRANCH);
        assert_eq!(finalize.mode, FinalizeAcceptanceMode::LocalMerge);
        assert_eq!(
            h.card_status(&sign_off.card_id).await,
            AttentionStatus::Resolved
        );
    }

    #[tokio::test]
    async fn a_sign_off_can_target_a_named_branch_and_archive_a_tag_instead_of_merging() {
        let h = harness().await;
        h.approve_diamond().await;
        for (ticket_id, commit) in [
            ("T1", "land-t1"),
            ("T2", "land-t2"),
            ("T3", "land-t3"),
            ("T4", "land-t4"),
        ] {
            h.run_ticket(ticket_id, commit).await;
        }
        h.state
            .web
            .apply_event(&WorkerEvent::AcceptanceBundleReady(
                AcceptanceBundleReadyEvent {
                    bundle: h.bundle(&h.brief, "land-t4"),
                },
            ))
            .await
            .expect("the bundle is accepted");
        let sign_off = h
            .open_cards()
            .await
            .into_iter()
            .find(|card| card.kind == AttentionKind::Stage4SignOff)
            .expect("the bundle opens the sign-off card");

        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", sign_off.card_id),
                &json!({
                    "chosen_option_id": CARD_OPTION_ACCEPT_AND_TAG,
                    "target_branch": "release",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let finalize = h
            .outbox()
            .await
            .into_iter()
            .find_map(|command| match command {
                HubCommand::FinalizeAcceptance(command) => Some(command),
                _ => None,
            })
            .expect("the sign-off lands the integration branch");
        assert_eq!(finalize.mode, FinalizeAcceptanceMode::TagArchive);
        assert_eq!(
            finalize.target_branch, "release",
            "the Commander's named branch wins over the Hub default"
        );
    }

    // -- criterion 4: the ranked inbox -------------------------------------

    #[tokio::test]
    async fn the_inbox_lists_only_open_cards_in_strict_priority_order() {
        let h = harness().await;
        h.approve_diamond().await;

        // T1 asks a question that blocks both arms and the sink.
        h.send_status("T1", TicketStatus::Ready, TicketStatus::Running)
            .await;
        h.state
            .web
            .apply_event(&WorkerEvent::HumanDecisionRequested(
                HumanDecisionRequestedEvent {
                    session_id: "sess-t1".to_string(),
                    ticket_id: "T1".to_string(),
                    question: "Should T2 reuse the existing glob helper?".to_string(),
                    options: AGENT_OPTIONS.iter().map(ToString::to_string).collect(),
                    recommended_option: "reuse".to_string(),
                    context: "the helper already normalises both patterns".to_string(),
                },
            ))
            .await
            .expect("T1's question opens a card");
        h.send_status("T1", TicketStatus::Blocked, TicketStatus::Running)
            .await;
        h.run_ticket("T1", "land-t1").await;

        // T3 asks the same enum question: one path to the sink, and homogeneous with T1's card.
        h.send_status("T3", TicketStatus::Ready, TicketStatus::Running)
            .await;
        h.state
            .web
            .apply_event(&WorkerEvent::HumanDecisionRequested(
                HumanDecisionRequestedEvent {
                    session_id: "sess-t3".to_string(),
                    ticket_id: "T3".to_string(),
                    question: "Should T2 reuse the existing glob helper?".to_string(),
                    options: AGENT_OPTIONS.iter().map(ToString::to_string).collect(),
                    recommended_option: "reuse".to_string(),
                    context: "same helper".to_string(),
                },
            ))
            .await
            .expect("T3's question opens a card");

        // T2 wants a Tier 2 operation approved: high risk, never batched.
        h.send_status("T2", TicketStatus::Ready, TicketStatus::Running)
            .await;
        h.state
            .web
            .apply_event(&WorkerEvent::Tier2ApprovalRequested(
                Tier2ApprovalRequestedEvent {
                    session_id: "sess-t2".to_string(),
                    ticket_id: "T2".to_string(),
                    tool_name: "bash".to_string(),
                    target: "rm -rf crates/panel-hub/target".to_string(),
                    reason: "Tier 2 high-risk command".to_string(),
                },
            ))
            .await
            .expect("T2's approval opens a card");

        // A second requirement sits at its Stage 2 gate: it blocks its whole four-ticket plan.
        let mut other = sample_brief(true);
        other.brief_id = "brief-stage2-b".to_string();
        other.title = "the other requirement".to_string();
        other.project_id = h.project_id.clone();
        let gate = h.reach_spec_gate(&other).await;

        // Two cards the flows cannot age: identical shape, one of them an hour old.
        let aged = h
            .seed_card(seeded_binary_card(
                "card_aged",
                "brief-elsewhere",
                &h.project_id,
                &["yes", "no"],
                now_ms() - 3_600_000,
            ))
            .await;
        let fresh = h
            .seed_card(seeded_binary_card(
                "card_fresh",
                "brief-elsewhere",
                &h.project_id,
                &["yes", "no"],
                now_ms(),
            ))
            .await;
        // A decided card must never come back.
        let mut decided = seeded_binary_card(
            "card_decided",
            "brief-elsewhere",
            &h.project_id,
            &["yes", "no"],
            now_ms(),
        );
        decided.status = AttentionStatus::Resolved;
        decided.resolved_at_ms = Some(now_ms());
        h.seed_card(decided).await;

        let (status, body) = h.get_json("/api/v1/attention-inbox").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let cards = body["cards"].as_array().expect("cards");
        let scores: Vec<f64> = cards
            .iter()
            .map(|card| card["priority_score"].as_f64().expect("score"))
            .collect();
        assert!(
            scores.windows(2).all(|pair| pair[0] > pair[1]),
            "the inbox is strictly descending: {scores:?}"
        );
        for card in cards {
            assert_eq!(card["status"], "open", "only open cards are listed: {card}");
        }

        let ticket_card = |ticket_id: &str| {
            cards
                .iter()
                .find(|card| card["ticket_id"] == ticket_id)
                .unwrap_or_else(|| panic!("no card for {ticket_id}: {body}"))
        };
        let order: Vec<&str> = cards
            .iter()
            .map(|card| card["card_id"].as_str().expect("card id"))
            .collect();
        assert_eq!(
            order,
            vec![
                gate.card_id.as_str(),
                ticket_card("T1")["card_id"].as_str().expect("id"),
                ticket_card("T2")["card_id"].as_str().expect("id"),
                ticket_card("T3")["card_id"].as_str().expect("id"),
                aged.card_id.as_str(),
                fresh.card_id.as_str(),
            ],
            "the Stage 2 gate outranks every ticket card, leverage orders the rest, and the \
             hour-old card beats its fresh twin"
        );
        assert!(
            !order.contains(&"card_decided"),
            "a resolved card is not in the inbox"
        );
        assert_eq!(
            ticket_card("T1")["priority"]["downstream_blocked_count"],
            json!(3),
            "T1 blocks both arms and the sink"
        );
        assert_eq!(
            ticket_card("T3")["priority"]["downstream_blocked_count"],
            json!(1),
            "T3 blocks only the sink"
        );

        // Homogeneous Tier 1 cards share a batch; the Tier 2 gates and the other pair do not mix.
        let batches = body["batches"].as_array().expect("batches");
        assert_eq!(batches.len(), 2, "two homogeneous groups: {batches:?}");
        let t1_card = ticket_card("T1")["card_id"].as_str().expect("id");
        let t3_card = ticket_card("T3")["card_id"].as_str().expect("id");
        let question_batch = batches
            .iter()
            .find(|batch| {
                batch["card_ids"]
                    .as_array()
                    .expect("ids")
                    .iter()
                    .any(|id| id == t1_card)
            })
            .expect("T1's card is batched with T3's");
        assert_eq!(
            question_batch["card_ids"],
            json!([t1_card, t3_card]),
            "the two agent questions form one batch, in inbox order"
        );
        assert_eq!(question_batch["kind"], "stage3_blocked_question");
        assert_eq!(
            ticket_card("T1")["batch_group_id"],
            question_batch["batch_group_id"],
            "a batched card carries its group id"
        );
        assert!(
            ticket_card("T2")["batch_group_id"].is_null(),
            "a Tier 2 gate is never batched"
        );
        assert!(
            card_is_batched(batches, &aged.card_id, &fresh.card_id),
            "the two binary cards share the other batch"
        );
    }

    fn card_is_batched(batches: &[Value], a: &str, b: &str) -> bool {
        batches.iter().any(|batch| {
            let ids: Vec<&str> = batch["card_ids"]
                .as_array()
                .expect("ids")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            ids.contains(&a) && ids.contains(&b)
        })
    }

    // -- criterion 5: Quick Batch resolution -------------------------------

    #[tokio::test]
    async fn a_quick_batch_resolves_every_selected_card_and_replies_to_the_worker() {
        let h = harness().await;
        let mut cards = Vec::new();
        for (index, card_id) in ["card_a", "card_b", "card_c"].iter().enumerate() {
            cards.push(
                h.seed_card(seeded_binary_card(
                    card_id,
                    &h.brief.brief_id,
                    &h.project_id,
                    &["yes", "no"],
                    now_ms() - (3 - index as i64) * 1_000,
                ))
                .await,
            );
        }

        let (status, body) = h.get_json("/api/v1/attention-inbox").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let batch = body["batches"]
            .as_array()
            .expect("batches")
            .first()
            .expect("the three cards form one batch")
            .clone();
        let batch_group_id = batch["batch_group_id"]
            .as_str()
            .expect("group id")
            .to_string();
        assert_eq!(batch["card_ids"].as_array().expect("ids").len(), 3);

        // The Commander deselects `card_c` and confirms the rest in one click.
        let (status, body) = h
            .post_json(
                "/api/v1/attention-inbox/batch-resolve",
                &json!({
                    "batch_group_id": batch_group_id,
                    "chosen_option_id": "yes",
                    "exclude_card_ids": ["card_c"],
                    "note": "quick batch",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["resolved_card_ids"], json!(["card_a", "card_b"]));
        assert_eq!(body["excluded_card_ids"], json!(["card_c"]));

        assert_eq!(h.card_status("card_a").await, AttentionStatus::Resolved);
        assert_eq!(h.card_status("card_b").await, AttentionStatus::Resolved);
        assert_eq!(
            h.card_status("card_c").await,
            AttentionStatus::Open,
            "a deselected card stays in the inbox"
        );

        // One transaction: both cards were written with the same timestamp.
        let resolved_a =
            h.db.attention_card("card_a")
                .await
                .expect("card a")
                .expect("exists");
        let resolved_b =
            h.db.attention_card("card_b")
                .await
                .expect("card b")
                .expect("exists");
        assert!(resolved_a.resolved_at_ms.is_some());
        assert_eq!(
            resolved_a.resolved_at_ms, resolved_b.resolved_at_ms,
            "the batch is one write"
        );

        // One `DecisionReply` per resolved card, carrying the Commander's answer.
        let replies: Vec<Vec<AttentionResolution>> = h
            .outbox()
            .await
            .into_iter()
            .filter_map(|command| match command {
                HubCommand::DecisionReply(command) => Some(command.resolutions),
                _ => None,
            })
            .collect();
        assert_eq!(replies.len(), 2, "one reply per selected card");
        let answered: Vec<String> = replies
            .iter()
            .flatten()
            .map(|resolution| resolution.card_id.clone())
            .collect();
        assert_eq!(answered, vec!["card_a".to_string(), "card_b".to_string()]);
        for resolution in replies.iter().flatten() {
            assert_eq!(resolution.chosen_option_id.as_deref(), Some("yes"));
            assert_eq!(resolution.resolved_by, USERNAME);
        }
    }

    #[tokio::test]
    async fn an_unknown_batch_and_an_unknown_option_are_refused() {
        let h = harness().await;
        let card = h
            .seed_card(seeded_binary_card(
                "card_a",
                &h.brief.brief_id,
                &h.project_id,
                &["yes", "no"],
                now_ms(),
            ))
            .await;

        let (status, _body) = h
            .post_json(
                "/api/v1/attention-inbox/batch-resolve",
                &json!({ "batch_group_id": "batch_nope", "chosen_option_id": "yes" }),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", card.card_id),
                &json!({ "chosen_option_id": "maybe" }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(h.card_status(&card.card_id).await, AttentionStatus::Open);
    }

    // -- criterion 6: the SSE stream ---------------------------------------

    #[tokio::test]
    async fn the_event_stream_emits_a_frame_for_every_state_change() {
        let h = harness().await;

        // Subscribe before anything happens: the handler registers its receiver when it answers.
        let response = h
            .app
            .clone()
            .oneshot(with_session(
                empty_request("GET", "/api/v1/events/stream"),
                &h.cookie,
            ))
            .await
            .expect("route");
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .expect("content type")
            .to_str()
            .expect("ascii");
        assert!(
            content_type.starts_with("text/event-stream"),
            "an SSE stream: {content_type}"
        );
        let mut body = response.into_body();

        // A card appears, a brief changes sub-state, an agent reports telemetry.
        let gate = h.reach_spec_gate(&h.brief).await;
        h.state
            .web
            .apply_event(&WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: "sess-t1".to_string(),
                managed: true,
                state: AgentRunState::Running,
                active_tool: Some("edit".to_string()),
                reported_at_ms: 1_732_000_500_000,
            }))
            .await
            .expect("telemetry");

        // Approving closes a card, advances the project and dispatches a ticket.
        let (status, body_json) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", gate.card_id),
                &json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body_json}");

        // Sending a spec back for another round supersedes its gate card.
        let mut other = sample_brief(true);
        other.brief_id = "brief-stage2-b".to_string();
        other.project_id = h.project_id.clone();
        let other_gate = h.reach_spec_gate(&other).await;
        let (status, body_json) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{}/resolve", other_gate.card_id),
                &json!({
                    "chosen_option_id": crate::workflow_engine::CARD_OPTION_REJECT_AND_RE_EXPLORE,
                    "note": "round 1 missed the seam",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body_json}");

        let wanted = [
            "attention_card_created",
            "attention_card_resolved",
            "attention_card_superseded",
            "stage2_substate_changed",
            "ticket_status_changed",
            "project_stage_changed",
            "agent_telemetry",
        ];
        let frames = collect_frames(&mut body, &wanted).await;

        for (name, payload) in &frames {
            assert_eq!(
                payload["type"], *name,
                "the frame's serde tag must match its SSE event name"
            );
            assert!(
                payload["data"].is_object(),
                "every frame carries its payload"
            );
        }
        let stage2 = frames
            .iter()
            .find(|(name, _)| name == "stage2_substate_changed")
            .expect("a sub-state frame");
        assert_eq!(stage2.1["data"]["to"], "wait_decision");
        let superseded = frames
            .iter()
            .find(|(name, _)| name == "attention_card_superseded")
            .expect("a supersede frame");
        assert_eq!(superseded.1["data"]["card_id"], json!(other_gate.card_id));
        let ticket = frames
            .iter()
            .find(|(name, _)| name == "ticket_status_changed")
            .expect("a ticket frame");
        assert_eq!(ticket.1["data"]["to"], "ready");
        let telemetry = frames
            .iter()
            .find(|(name, _)| name == "agent_telemetry")
            .expect("a telemetry frame");
        assert_eq!(telemetry.1["data"]["heartbeat"]["session_id"], "sess-t1");
    }

    /// Read SSE frames off the response body until every `wanted` event name has arrived.
    async fn collect_frames(body: &mut Body, wanted: &[&str]) -> Vec<(String, Value)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut frames: Vec<(String, Value)> = Vec::new();
        while !wanted
            .iter()
            .all(|want| frames.iter().any(|(name, _)| name == want))
        {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for {wanted:?}; saw {:?}",
                frames.iter().map(|(name, _)| name).collect::<Vec<_>>()
            );
            let frame = tokio::time::timeout(remaining, body.frame())
                .await
                .expect("a frame arrives before the deadline");
            let Some(frame) = frame else {
                panic!("the event stream closed early: {frames:?}");
            };
            let frame = frame.expect("body frame");
            let Ok(data) = frame.into_data() else {
                continue;
            };
            let text = String::from_utf8(data.to_vec()).expect("utf-8 SSE frame");
            if let Some(parsed) = parse_frame(&text) {
                frames.push(parsed);
            }
        }
        frames
    }

    /// One SSE frame's event name and JSON payload; `None` for a keep-alive comment.
    fn parse_frame(text: &str) -> Option<(String, Value)> {
        let mut name = None;
        let mut data = String::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("event: ") {
                name = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("data: ") {
                data.push_str(rest);
            }
        }
        let name = name?;
        let payload = serde_json::from_str(&data).expect("an SSE data field is JSON");
        Some((name, payload))
    }
}
