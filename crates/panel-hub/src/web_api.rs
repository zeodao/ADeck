//! The Stage 3 ticket scheduler, the Stage 4 sign-off, and the REST/SSE surface `panel-web` reads.
//!
//! See `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" →
//! `attention_ranker` & `web_api`, `GLOSSARY.md` §4 (Stage 3/Stage 4) and §5 (Attention Inbox).
//!
//! | Route | What it answers |
//! | :--- | :--- |
//! | `POST /api/v1/projects` | bind a repository to a Worker (Stage 1 entry point) |
//! | `GET /api/v1/projects` | every bound project with its Stage 1 baseline |
//! | `GET /api/v1/projects/{project_id}` | one project, its baseline facts and its briefs |
//! | `POST /api/v1/projects/{project_id}/briefs` | freeze a `RequirementBrief` and open Stage 2 |
//! | `GET /api/v1/projects/{project_id}/briefs` | the project's briefs |
//! | `GET /api/v1/briefs/{brief_id}` | one brief: its round, report, DAG and open cards |
//! | `GET /api/v1/briefs/{brief_id}/acceptance-bundle` | the persisted Stage 4 `AcceptanceBundle` the sign-off reviews |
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
//! `Pending → Ready` write is a compare-and-set, so the *ticket state* cannot move twice.
//!
//! The directive is enqueued **before** that compare-and-set, on purpose: a `Ready` ticket with no
//! directive behind it has no recovery path, while a duplicate directive is absorbed at the other end
//! — `panel-worker::verify_loop` recognises a ticket it has already landed from its durable
//! landed-ticket ledger and re-reports `TicketSucceeded` instead of implementing it twice, and the
//! Hub's `Succeeded` transition is itself a compare-and-set. So two arms of a diamond that land
//! simultaneously can enqueue two `DispatchTicket`s for the sink, and the sink ends up running it
//! once. (The Hub has no outbox idempotency key yet; the Worker-side ledger is what makes the
//! duplicate harmless.)
//!
//! # Resuming an answered escalation
//!
//! `Blocked → Running` is the Hub's own edge and no Worker report ever carries it, so resolving a
//! card bound to a `Blocked` ticket writes it inside the resolution transaction. That is only half
//! the answer: the Hub cannot know whether the session that asked is still there. A Tier 2 gate
//! blocks a *tool call* and returns without registering a waiter, and `/ipc/v1/human/ask` gives up
//! as `superseded` after its own timeout — in both the agent's run can be over before the Commander
//! clicks. So [`TicketScheduler::dispatch_resumes`] re-sends `DispatchTicket` for every ticket the
//! resolution actually resumed. That directive is the Tier 2 gate's only delivery path — the card has
//! no ask to reply to, and the approved operation on it is what the Worker turns into a one-shot
//! approval (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`) — while a `Stage3BlockedQuestion`
//! whose session is still alive gets its `DecisionReply` through its ask identity and absorbs the
//! duplicate directive. An ended session is replaced either way, which is the same directive the
//! unlock path already relies on being duplicate-safe.
//!
//! The ordering has one more consequence, and [`TicketScheduler::on_ticket_succeeded`] owns it: the
//! abandoned session may have finished both phases and reported `TicketSucceeded` while the row was
//! `Blocked` or a resumed `Running`. Those two rows are coalesced through the edges the Worker really
//! walked instead of being refused, because a refused report keeps its applied-event ledger row for
//! ever — dependents never unlock and Stage 4 is refused for the whole requirement
//! (`docs/adr/0001-…`).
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
//! * everything else (Tier 2 approvals, Stage 3 blocked questions) → the Hub records the answer,
//!   hands it to the Worker as `HubCommand::DecisionReply` and re-dispatches the ticket it resumed.
//!   A Tier 2 approval is handed over on that re-dispatch alone (see [`Self::reply_to_worker`] for
//!   why the reply would be misaddressed).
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
//! `open_attention_cards`, `brief_attention_cards`, `resolve_attention_cards_resuming_tickets` — so
//! this module owns the DAG, the decisions and the wire shapes while `db` keeps its role as the only
//! module that speaks SQL.
//!
//! # The Worker event stream
//!
//! `POST /api/v1/worker/events` belongs to [`crate::worker_gateway`], which hands every event it
//! applied to [`WebRuntime::apply_event`] — in ascending `seq_id`, after the batch has been durably
//! ingested. That is the only production entry point: Stage 2 events are then routed to
//! [`WorkflowEngine::apply_event`] and Stage 3/4 events to [`TicketScheduler::apply_event`], so the
//! whole ticket DAG advances from the Worker's own reports and never from a Web request.
//!
//! # Where Stage 3 lives
//!
//! `docs/architecture.md` §M2 says so explicitly: the `Implement`-stage topological unlock and
//! `DispatchTicket` belong to [`TicketScheduler`] here, not to [`crate::workflow_engine`] (which
//! owns Stage 2 decisions), and the DAG algebra they read is [`crate::attention_ranker`]'s.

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
    AttentionResolution, AttentionResolutionKind, AttentionStatus, AttentionTier, ComparisonReport,
    HumanAskIdentity, QuestionAnswer, RepoBaselineFacts, RequirementBrief, TicketDAGDraft,
    TicketSpec, Tier2ApprovalTarget,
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

use crate::attention_ranker::{AttentionInbox, AttentionRanker, QuickBatch, TicketGraph};
use crate::auth::WebSession;
use crate::db::{Db, EnterAcceptStage, ResumedTicket, Stage2Freeze, TicketRow, TicketTransition};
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

// ---------------------------------------------------------------------------
// Stage 1: projects, briefs, and the read models `panel-web` needs
// ---------------------------------------------------------------------------

/// `POST /api/v1/projects`: bind a repository to the Worker that owns it.
///
/// This is the Stage 1 entry point `docs/specs/m2-panel-hub.md` names under `/api/v1/projects/*`.
/// Without it a `RequirementBrief` could never be frozen from the console: `projects` is what a
/// brief hangs off, and `WorkflowEngine::register_project` was library-only until now.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateProjectRequest {
    /// Human-facing repository name, e.g. `panel`.
    pub name: String,
    /// The Worker that owns the checkout. Absent binds the project to no Worker, which only the
    /// baseline upload path can fill in later.
    #[serde(default)]
    pub worker_id: Option<String>,
}

/// One project as the console lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectResponse {
    /// Stable project identifier.
    pub project_id: String,
    /// Human-facing name.
    pub name: String,
    /// The Worker that owns the checkout, when one is bound.
    pub worker_id: Option<String>,
    /// The macro stage the project sits in.
    pub current_stage: WorkflowStage,
    /// The commit the last baseline scan reported.
    pub baseline_commit_sha: Option<String>,
    /// The sanitized baseline facts, once a Worker has uploaded them.
    pub baseline_facts: Option<RepoBaselineFacts>,
}

impl From<&crate::db::ProjectRow> for ProjectResponse {
    fn from(row: &crate::db::ProjectRow) -> Self {
        Self {
            project_id: row.project_id.clone(),
            name: row.name.clone(),
            worker_id: row.worker_id.clone(),
            current_stage: row.current_stage,
            baseline_commit_sha: row.baseline_commit_sha.clone(),
            baseline_facts: row.baseline_facts.clone(),
        }
    }
}

/// One brief as the console lists it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BriefSummary {
    /// Stable brief identifier.
    pub brief_id: String,
    /// The project it belongs to.
    pub project_id: String,
    /// The frozen Stage 1 requirement.
    pub requirement: RequirementBrief,
    /// Whether Stage 2 skips the blind external proposal.
    pub fast_track: bool,
    /// Where Stage 2 stands.
    pub stage2_substate: Stage2SubState,
    /// The 1-based round in flight.
    pub active_round: u32,
}

impl From<&crate::db::BriefRow> for BriefSummary {
    fn from(row: &crate::db::BriefRow) -> Self {
        Self {
            brief_id: row.brief_id.clone(),
            project_id: row.project_id.clone(),
            requirement: row.requirement.clone(),
            fast_track: row.fast_track,
            stage2_substate: row.stage2_substate,
            active_round: row.active_round,
        }
    }
}

/// `POST /api/v1/projects/{project_id}/briefs`: freeze the Stage 1 output and open Stage 2.
///
/// The body is the requirement the console edited, plus the commit Stage 2's read-only snapshot is
/// detached at. Freezing is `WorkflowEngine::freeze_brief`: the brief reaches `WorkerExploring` and
/// `HubCommand::DispatchExplore` is queued for the project's Worker.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateBriefRequest {
    /// The Stage 1 requirement to freeze.
    pub brief: RequirementBrief,
    /// The commit the Stage 2 snapshot is detached at.
    pub head_commit_sha: String,
}

/// What freezing a brief answered: the brief plus the directive it queued.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CreateBriefReply {
    /// The brief as persisted.
    pub brief: BriefSummary,
    /// The `DispatchExplore` now sitting in the Worker's outbox.
    pub command: panel_protocol::wire::HubCommandEnvelope,
}

/// One Stage 2 round, as the Spec Studio renders it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RoundResponse {
    /// The 1-based round number.
    pub round: u32,
    /// The commit the exploration ran at.
    pub head_commit_sha: Option<String>,
    /// Whether Stage 2.1's artifacts have landed.
    pub has_worker_proposal: bool,
    /// The `solution-mcp` job solving this round, when one was submitted.
    pub mcp_task_id: Option<String>,
    /// Whether the blind external proposal has landed.
    pub has_mcp_proposal: bool,
    /// The validated decision package, once Stage 2.3 finished.
    pub comparison_report: Option<ComparisonReport>,
}

/// One ticket of the brief's DAG, as the ticket board renders it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TicketResponse {
    /// Ticket identifier.
    pub ticket_id: String,
    /// Where it stands.
    pub status: TicketStatus,
    /// Ticket identifiers it waits on.
    pub depends_on: Vec<String>,
    /// The frozen work item.
    pub spec: TicketSpec,
    /// How many self-repair rounds the Hub has recorded for the ticket
    /// (`tickets.retry_count`, `GLOSSARY.md` §4 Phase A). The console reads this instead of guessing
    /// a count per node; the number arrives on `TicketStatusChangedEvent::repair_count`, which the
    /// Worker sends on each Phase A/B retry edge, so it is the retries that actually happened.
    pub retry_count: u32,
    /// The commit it landed as, once `Succeeded`.
    pub integration_commit_sha: Option<String>,
}

/// `GET /api/v1/projects/{project_id}`: one project plus the briefs frozen against it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectDetailResponse {
    /// The project and its Stage 1 baseline.
    pub project: ProjectResponse,
    /// The briefs frozen against it, oldest first.
    pub briefs: Vec<BriefSummary>,
}

/// `GET /api/v1/briefs/{brief_id}`: everything the Spec Studio and the ticket board need.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BriefDetailResponse {
    /// The brief itself.
    pub brief: BriefSummary,
    /// The round in flight.
    pub round: Option<RoundResponse>,
    /// The frozen DAG, in declaration order; empty until the spec is frozen.
    pub tickets: Vec<TicketResponse>,
    /// The brief's `Open` attention cards, so the console can link straight to the decision.
    pub open_cards: Vec<AttentionCard>,
}

/// One escalation the Commander answered: the `Blocked` ticket the card holds and the answer.
///
/// The two travel together, because the answer is only meaningful as "resume *this* ticket with it":
/// the row is what the `Blocked → Running` transition is a compare-and-set on, and the resolution is
/// what the re-dispatch carries to the session that takes over.
#[derive(Debug, Clone)]
struct AnsweredEscalation {
    /// The ticket the card blocked.
    row: TicketRow,
    /// The Commander's answer, as recorded on the card.
    answer: AttentionResolution,
}

/// What [`TicketScheduler::record_resolutions`] did with one Commander gesture.
struct RecordedResolutions {
    /// How many of the gesture's cards were still open and are now resolved.
    resolved: u64,
    /// The frames the tickets the gesture re-dispatched produced.
    frames: Vec<HubEvent>,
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
    /// The graph is recorded *before* anything is dispatched, and then dispatched by
    /// [`Self::unlock`] — the same topological step every later `TicketSucceeded` uses. Enqueueing
    /// first would put a `DispatchTicket` in the outbox for a ticket whose persistence then lost the
    /// compare-and-set; this order can only leave a `Pending` ticket undelivered, which is the state
    /// every unlock is written to recover from.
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
        brief
            .stage2_substate
            .can_transition_to(Stage2SubState::SpecFrozen, brief.fast_track)
            .map_err(HubError::Transition)?;

        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        project
            .current_stage
            .can_transition_to(WorkflowStage::Implement)
            .map_err(HubError::Transition)?;
        project
            .worker_id
            .clone()
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;

        let integration_branch = integration_branch(&brief.brief_id);
        let tickets: Vec<TicketSpec> = draft
            .tickets
            .iter()
            .map(|item| TicketSpec {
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
            })
            .collect();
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

        let mut events = vec![HubEvent::ProjectStageChanged {
            project_id: brief.project_id.clone(),
            from: project.current_stage,
            to: WorkflowStage::Implement,
        }];
        // The roots are exactly the tickets with no dependency, which is what this unlock step
        // derives — the same code path every later `TicketSucceeded` uses.
        events.extend(self.unlock(&brief.brief_id).await?);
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
                // A repair edge carries the count the Worker just spent; anything else leaves the
                // column alone, so the number only advances on a repair and never resets.
                retry_count: event.repair_count,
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
    ///
    /// The report is coalesced, not refused, when the row it describes can no longer take the single
    /// `MergingIntegration → Succeeded` edge: an escalation answered after its agent's run ended
    /// leaves the ticket `Blocked` (no waiter existed to continue it) or `Running` (the Hub resumed
    /// it and re-dispatched the session) behind a Worker that has already run both phases. Refusing
    /// those kept the applied-event ledger row for ever (`docs/adr/0001-…`), so dependents never
    /// unlocked and Stage 4 was refused for the whole requirement; [`Self::success_edges`] documents
    /// which rows are coalesced and why. Every edge written is still one the M1 state machine allows,
    /// and the last one carries the report's own evidence.
    async fn on_ticket_succeeded(
        &self,
        event: &TicketSucceededEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let Some((row, edges)) = self.success_edges(&event.ticket_id).await? else {
            return Ok(Vec::new());
        };

        let mut events = Vec::new();
        let mut from = row.status;
        for to in edges {
            let landed = to == TicketStatus::Succeeded;
            let moved = self
                .db
                .transition_ticket(TicketTransition {
                    brief_id: &row.brief_id,
                    ticket_id: &row.ticket_id,
                    expected: from,
                    next: to,
                    verify_report: landed.then_some(&event.verify_report),
                    integration_commit_sha: landed.then_some(event.integration_commit_sha.as_str()),
                    retry_count: None,
                })
                .await?;
            if !moved {
                // Another writer moved the row between the read and this hop: publish the hops that
                // did land and let its own frames stand, exactly as a single-hop replay does.
                return Ok(events);
            }
            events.push(HubEvent::TicketStatusChanged {
                brief_id: row.brief_id.clone(),
                ticket_id: row.ticket_id.clone(),
                from,
                to,
            });
            from = to;
        }

        events.extend(self.unlock(&row.brief_id).await?);
        Ok(events)
    }

    /// The stored row a success report describes, and the edges that take it to `Succeeded`.
    ///
    /// `Ok(None)` means "nothing to do": no such ticket, or a replay whose row is already
    /// `Succeeded`. The ordinary row is `MergingIntegration`, one edge away. The two rows a Hub
    /// resume can leave behind are coalesced through the edges the Worker actually walked, because a
    /// `TicketSucceeded` is only ever emitted after Phase A *and* Phase B passed (`panel-worker::
    /// verify_loop::drive_ticket`, or its landed-ticket ledger re-reporting what it already did):
    ///
    /// * `Running` — the Hub resumed the row and re-dispatched it, and the report belongs to the
    ///   abandoned session that had already merged;
    /// * `Blocked` — the same, before the Commander's answer arrived, so the card stays open with a
    ///   landed ticket behind it (`blocked_ticket_of` then resumes nothing, which is correct: there
    ///   is nothing left to resume);
    /// * `VerifyingTicket` — the same, one edge short: the report means the ticket passed Phase A
    ///   *and* Phase B, so a row that has not yet announced its end of Phase A is still a row whose
    ///   landing is true.
    ///
    /// Anything else (`Pending`, `Ready`, `Failed`) is still a stage-machine violation and is
    /// reported as one.
    async fn success_edges(
        &self,
        ticket_id: &str,
    ) -> Result<Option<(TicketRow, Vec<TicketStatus>)>, HubError> {
        let rows = self.rows_of(ticket_id).await?;
        if let Some(row) = rows.iter().find(|row| {
            row.status
                .can_transition_to(TicketStatus::Succeeded)
                .is_ok()
        }) {
            return Ok(Some((row.clone(), vec![TicketStatus::Succeeded])));
        }
        let resumed = rows.iter().find(|row| {
            matches!(
                row.status,
                TicketStatus::Running | TicketStatus::Blocked | TicketStatus::VerifyingTicket
            )
        });
        let Some(row) = resumed else {
            return match rows.first() {
                None => Ok(None),
                Some(row) if row.status == TicketStatus::Succeeded => Ok(None),
                Some(row) => Err(HubError::Transition(
                    panel_protocol::state::ProtocolError::InvalidStateTransition {
                        from: row.status.as_str(),
                        to: TicketStatus::Succeeded.as_str(),
                    },
                )),
            };
        };
        let edges = match row.status {
            TicketStatus::Running => vec![
                TicketStatus::VerifyingTicket,
                TicketStatus::MergingIntegration,
                TicketStatus::Succeeded,
            ],
            TicketStatus::Blocked => vec![
                TicketStatus::Running,
                TicketStatus::VerifyingTicket,
                TicketStatus::MergingIntegration,
                TicketStatus::Succeeded,
            ],
            // `VerifyingTicket` is one edge short of the ordinary row.
            _ => vec![TicketStatus::MergingIntegration, TicketStatus::Succeeded],
        };
        // The M1 guard, applied by the module that owns the transition: the coalesced path is only
        // honest while every hop is one the state machine allows.
        let mut from = row.status;
        for to in &edges {
            from.can_transition_to(*to).map_err(HubError::Transition)?;
            from = *to;
        }
        Ok(Some((row.clone(), edges)))
    }

    /// A ticket exhausted its self-repair budget.
    async fn on_ticket_failed(&self, event: &TicketFailedEvent) -> Result<Vec<HubEvent>, HubError> {
        let Some(row) = self
            .row_that_reaches(&event.ticket_id, TicketStatus::Failed)
            .await?
        else {
            return Ok(Vec::new());
        };

        let moved = self
            .db
            .transition_ticket(TicketTransition {
                brief_id: &row.brief_id,
                ticket_id: &row.ticket_id,
                expected: row.status,
                next: TicketStatus::Failed,
                verify_report: None,
                integration_commit_sha: None,
                retry_count: None,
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
        let Some(row) = self.running_row(&event.ticket_id).await? else {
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
            .ticket_graph(&row.brief_id)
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
        let Some(row) = self.running_row(&event.ticket_id).await? else {
            return Ok(Vec::new());
        };
        let project_id = self.project_of(&row.brief_id).await?;
        let downstream = self
            .ticket_graph(&row.brief_id)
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
                    retry_count: None,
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
        let graph = TicketGraph::from_tickets(&tickets);
        let statuses: BTreeMap<String, TicketStatus> = tickets
            .iter()
            .map(|row| (row.ticket_id.clone(), row.status))
            .collect();
        let dispatchable = graph.dispatchable(&statuses);
        if dispatchable.is_empty() {
            return Ok(Vec::new());
        }
        // The M1 guard, applied by the module that owns the transition: `Pending -> Ready` and
        // nothing else. `db.mark_tickets_ready` narrows to the same edge, so the two agree.
        for ticket_id in &dispatchable {
            let status = statuses
                .get(ticket_id)
                .copied()
                .unwrap_or(TicketStatus::Pending);
            status
                .can_transition_to(TicketStatus::Ready)
                .map_err(HubError::Transition)?;
        }

        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let worker_id = self.project_worker(&brief.project_id).await?;

        // Directives first, then the compare-and-set that makes them at-most-once: a Worker that
        // receives the same ticket twice is bounded by the ticket id, while a `Ready` ticket with no
        // directive behind it has no recovery path.
        for ticket_id in &dispatchable {
            self.enqueue_dispatch(&brief, &tickets, &worker_id, ticket_id, None)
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
    ///
    /// A bundle for a project that already reached `Accept` is **absorbed**, not an error. Two
    /// legitimate sources produce one: a Worker whose outbound queue retries a batch it never saw
    /// acked, and a Worker that re-bundles a completed requirement after a restart. `Accept` is
    /// terminal (`WorkflowStage::can_transition_to` refuses `Accept → Accept`), so refusing here would
    /// leave the event's ledger row permanently unappliable — the one condition `docs/adr/0001-…`
    /// tells operators to watch. The sign-off card already exists, open or decided; nothing is
    /// duplicated and nothing is re-opened.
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
        if project.current_stage == WorkflowStage::Accept {
            // Already accepted: this is a re-delivery, so absorb it. A bundle naming a different
            // integration head than the one the Commander signed off is still absorbed — the stage
            // machine has no edge back out of `Accept` — but it is worth a line, because the Worker
            // and the Hub disagree about what was signed.
            if let Some(accepted) = self.db.acceptance_bundle(&bundle.brief_id).await? {
                if accepted.head_commit_sha != bundle.head_commit_sha {
                    eprintln!(
                        "panel-hub: absorbed a re-offered acceptance bundle for {} naming {}; the \
                         signed-off head is {}",
                        bundle.brief_id, bundle.head_commit_sha, accepted.head_commit_sha
                    );
                }
            }
            return Ok(Vec::new());
        }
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
            // A concurrent writer moved the project between the read above and this compare-and-set.
            // Same verdict as the `Accept` branch: the sign-off already exists, so this bundle adds
            // nothing.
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

        self.record_resolution(card, resolution).await?;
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

    /// The stored ticket an event about `ticket_id` describes: the row whose status can legally
    /// move to `next`.
    ///
    /// Only the lifecycle disambiguates two briefs that both declared a `T1`, so an event with no
    /// `from` field is matched against the transition it asks for. `Ok(None)` means "nothing to do":
    /// no such ticket, or a replay whose row already *is* `next` — the Worker retrying a batch it
    /// already delivered. A row that exists but cannot legally move is a stage-machine violation and
    /// is reported rather than swallowed.
    async fn row_that_reaches(
        &self,
        ticket_id: &str,
        next: TicketStatus,
    ) -> Result<Option<TicketRow>, HubError> {
        let rows = self.rows_of(ticket_id).await?;
        if let Some(row) = rows
            .iter()
            .find(|row| row.status.can_transition_to(next).is_ok())
        {
            return Ok(Some(row.clone()));
        }
        match rows.first() {
            // Already where the event wants it, or no such ticket: nothing to apply.
            None => Ok(None),
            Some(row) if row.status == next => Ok(None),
            Some(row) => Err(HubError::Transition(
                panel_protocol::state::ProtocolError::InvalidStateTransition {
                    from: row.status.as_str(),
                    to: next.as_str(),
                },
            )),
        }
    }

    /// The stored ticket a `HumanDecisionRequested`/`Tier2ApprovalRequested` is about: the row that
    /// is actually `Running`, because only a running session can block.
    async fn running_row(&self, ticket_id: &str) -> Result<Option<TicketRow>, HubError> {
        Ok(self
            .rows_of(ticket_id)
            .await?
            .into_iter()
            .find(|row| row.status == TicketStatus::Running))
    }

    /// The frozen ticket graph of `brief_id`.
    async fn ticket_graph(&self, brief_id: &str) -> Result<TicketGraph, HubError> {
        Ok(TicketGraph::from_tickets(&self.db.tickets(brief_id).await?))
    }

    /// Record `resolution` on `card` and resume the ticket it un-blocked, or report that the card
    /// was no longer open.
    ///
    /// The single-card half of [`Self::record_resolutions`], which does the work for both resolve
    /// routes: only the "this card was no longer open" answer is this route's own.
    async fn record_resolution(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let recorded = self
            .record_resolutions(&[(card, resolution)], resolution.resolved_at_ms)
            .await?;
        if recorded.resolved == 0 {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(card.status),
            });
        }
        Ok(recorded.frames)
    }

    /// Record one Commander gesture's resolutions and resume every ticket they answered.
    ///
    /// One implementation for the single-card route and for a Quick Batch, because a batch must
    /// resume exactly as a single card does: the answered escalations are collected the same way, the
    /// same `Blocked → Running` edges are derived from them, and the two cannot drift into ordering
    /// the directive differently.
    ///
    /// `Blocked → Running` is the Hub's own edge and no Worker report will ever bring it: the asking
    /// session either continues in place once the answer arrives, or has already ended. So a card
    /// bound to a `Blocked` ticket resumes the row here, in the same transaction as the resolution
    /// ([`TicketTransition::resume`]), re-dispatches it ([`Self::dispatch_resumes`]) and returns the
    /// frame the board and the inbox see. Without the resume an answered escalation would leave the
    /// ticket `Blocked` for good — every later report of it would be dropped against a status the
    /// Worker had already left — which is the second half of the escalation path's
    /// `Ready → Running → Blocked → Running` lifecycle.
    ///
    /// A card that is not bound to a `Blocked` ticket (a Stage 2 gate, a sign-off, a question about a
    /// ticket already past it) resolves exactly as before and contributes no frames.
    async fn record_resolutions(
        &self,
        gesture: &[(&AttentionCard, &AttentionResolution)],
        resolved_at_ms: i64,
    ) -> Result<RecordedResolutions, HubError> {
        let mut answered: Vec<AnsweredEscalation> = Vec::new();
        for (card, resolution) in gesture {
            if let Some(escalation) = self.answered_escalation(card, resolution).await? {
                answered.push(escalation);
            }
        }
        // Derived from the vector `answered` owns, so the edges and the directives that carry them
        // are built from the same rows.
        let resumes: Vec<TicketTransition<'_>> = answered
            .iter()
            .map(|escalation| TicketTransition::resume(&escalation.row))
            .collect();
        // The directive is enqueued **before** the compare-and-set, for the reason `unlock` gives:
        // a `Running` row with no directive behind it has no recovery path (reconcile re-delivers
        // only unacked outbox rows, and `unlock` only dispatches `Pending`), while a directive whose
        // compare-and-set then lost is a duplicate the Worker absorbs. So a failed enqueue leaves
        // the card open and the row untouched — the Commander retries — instead of stalling a row
        // the console can only answer `CardNotOpen` for.
        self.dispatch_resumes(&answered).await?;
        let resolutions: Vec<AttentionResolution> = gesture
            .iter()
            .map(|(_, resolution)| (*resolution).clone())
            .collect();
        let (resolved, resumed) = self
            .db
            .resolve_attention_cards_resuming_tickets(&resolutions, resolved_at_ms, &resumes)
            .await?;
        Ok(RecordedResolutions {
            resolved,
            frames: resumed_frames(&resumed),
        })
    }

    /// The `DispatchTicket` directive for one ticket of `tickets`.
    ///
    /// One construction, because the unlock path and an Escalation Resume must send the same
    /// directive shape: `resume` is the only difference between "start this ticket" and "start it
    /// again from the answer the Commander already gave", and the two drifting apart is exactly how
    /// a resumed session would lose the decision it was dispatched for.
    async fn enqueue_dispatch(
        &self,
        brief: &crate::db::BriefRow,
        tickets: &[TicketRow],
        worker_id: &str,
        ticket_id: &str,
        resume: Option<AttentionResolution>,
    ) -> Result<(), HubError> {
        let spec = tickets
            .iter()
            .find(|row| row.ticket_id == ticket_id)
            .map(|row| row.spec.clone())
            .ok_or_else(|| HubError::UnknownTicket(ticket_id.to_string()))?;
        let integration_head_sha = self.integration_head_sha(brief, tickets).await?;
        self.gateway
            .enqueue_command(
                worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchTicket(DispatchTicketCommand {
                    all_ticket_ids: vec![],
                    ticket: spec,
                    integration_head_sha,
                    resume,
                }),
            )
            .await?;
        Ok(())
    }

    /// Re-dispatch every ticket an answered card just resumed, replaying the Commander's answer.
    ///
    /// The Hub cannot know whether the session that asked is still there: a Tier 2 gate blocks a
    /// tool call and returns without registering a waiter
    /// (`docs/adr/0006-decisions-are-delivered-by-the-ask-identity.md`), and
    /// `/ipc/v1/human/ask` gives up as `superseded` after its own timeout. `Blocked → Running` alone
    /// would then leave a row that no agent is working on, and no later report would ever land it.
    /// `DispatchTicket` is that resume directive, and it is idempotent at the other end: the Worker
    /// ignores it while a session for that ticket is live here — the answer reaches that session as
    /// a `DecisionReply` — and starts a fresh one when the previous session ended, which re-reports
    /// from its landed-ticket ledger instead of implementing the ticket twice. That is the same
    /// arrangement the unlock path relies on for a duplicate `DispatchTicket` this module
    /// deliberately sends before its compare-and-set.
    ///
    /// The directive carries the answer itself (`DispatchTicketCommand::resume`), because the fresh
    /// session has no memory of the question: without it the agent re-asks what the Commander just
    /// decided, the Hub opens a second card, and a ticket that needs that decision burns its repair
    /// budget instead of landing (`panel_worker::verify_loop::stage3_resume_prompt`).
    async fn dispatch_resumes(&self, answered: &[AnsweredEscalation]) -> Result<(), HubError> {
        for escalation in answered {
            let brief = self
                .db
                .brief(&escalation.row.brief_id)
                .await?
                .ok_or_else(|| HubError::UnknownBrief(escalation.row.brief_id.clone()))?;
            let worker_id = self.project_worker(&brief.project_id).await?;
            let tickets = self.db.tickets(&escalation.row.brief_id).await?;
            self.enqueue_dispatch(
                &brief,
                &tickets,
                &worker_id,
                &escalation.row.ticket_id,
                Some(escalation.answer.clone()),
            )
            .await?;
        }
        Ok(())
    }

    /// The ticket `card`'s answer resumes, with that answer.
    ///
    /// `None` for a card that is not bound to a `Blocked` ticket (a Stage 2 gate, a sign-off, a
    /// question about a ticket already past it): nothing is re-dispatched and nothing is resumed.
    async fn answered_escalation(
        &self,
        card: &AttentionCard,
        answer: &AttentionResolution,
    ) -> Result<Option<AnsweredEscalation>, HubError> {
        let Some(row) = self.blocked_ticket_of(card).await? else {
            return Ok(None);
        };
        row.status
            .can_transition_to(TicketStatus::Running)
            .map_err(HubError::Transition)?;
        Ok(Some(AnsweredEscalation {
            row,
            answer: answer.clone(),
        }))
    }

    /// The stored ticket `card` blocks, i.e. its own ticket when that row is `Blocked`.
    ///
    /// A card names a ticket only when a Stage 3 agent asked (`GLOSSARY.md` §5 Agent Ask Identity),
    /// and the row is `Blocked` only while that question is the one holding it. Anything else — a
    /// resolved-out row, a ticket that moved on — is not resumed by this resolution.
    async fn blocked_ticket_of(&self, card: &AttentionCard) -> Result<Option<TicketRow>, HubError> {
        let Some(ticket_id) = card.ticket_id.as_deref() else {
            return Ok(None);
        };
        Ok(self
            .rows_of(ticket_id)
            .await?
            .into_iter()
            .find(|row| row.brief_id == card.brief_id && row.status == TicketStatus::Blocked))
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
        // The agent is blocked inside `/ipc/v1/human/ask`, so the card carries the ask's identity:
        // the `DecisionReply` that resolves it echoes both halves back and the Worker's
        // `DecisionInbox` delivers the answer to exactly this waiter. An empty id is a Worker built
        // before `ask_id` existed (it has a serde default), which leaves the session-only identity a
        // Tier 2 gate carries rather than an ask id that names nothing.
        answer_to: Some(HumanAskIdentity {
            session_id: event.session_id.clone(),
            ask_id: (!event.ask_id.is_empty()).then(|| event.ask_id.clone()),
        }),
        // A question is not a Tier 2 gate: the answer travels as a `DecisionReply` to the ask above.
        tier2_approval: None,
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
        // A Tier 2 gate blocks a tool call rather than a registered `/ipc/v1/human/ask`, so there is
        // no waiter to answer: the gate check answered the turn synchronously
        // (`/ipc/v1/tier2/gate-check`) and no component holds the gated call open. The session is
        // named for the Commander's benefit only — this card gets no `DecisionReply` — because its
        // delivery path is the Escalation Resume, which re-dispatches the ticket with the approved
        // operation on the directive (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
        answer_to: Some(HumanAskIdentity {
            session_id: event.session_id.clone(),
            ask_id: None,
        }),
        // The operation itself, so an approval can be replayed to the resumed session: the Commander's
        // allow is echoed onto the resolution and the Worker turns it into a one-shot grant.
        tier2_approval: Some(Tier2ApprovalTarget {
            brief_id: None,
            ticket_id: row.ticket_id.clone(),
            tool_name: event.tool_name.clone(),
            target: event.target.clone(),
        }),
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
        answer_to: None,
        tier2_approval: None,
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
    /// Anything else: record the answer — and reply to the Worker only when the card carries an ask.
    ///
    /// A `Tier2ApprovalGate` card routes here too, and it is the exception the wording above has to
    /// keep in view: it registered no `/ipc/v1/human/ask`, so [`TicketScheduler::reply_to_worker`]
    /// sends it **no** `DecisionReply` (one naming its session would answer an unrelated question).
    /// The Escalation Resume is its delivery path, and the approved operation on it is what the
    /// Worker turns into a one-shot grant
    /// (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). No behaviour is wrong today; the
    /// distinction is written down because re-adding a reply for this kind is the misaddressed
    /// answer that ADR forbids.
    DecisionReply,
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
        None => ResolveRoute::DecisionReply,
    }
}

/// Whether every option of `card` is a plain Commander answer the batch may record in one write.
///
/// This is the *routability* half of the Quick Batch eligibility rule, and it is the same routing
/// rule the single-card path uses: a batch is one transaction, so it can only carry decisions whose
/// whole effect is "record the answer" — decisions that neither advance a Stage 2 round nor land a
/// Stage 4 branch. A Stage 2 option advances the round, and a Stage 4 option lands a branch, so
/// neither is ever offered as a batch member.
///
/// A `Tier2ApprovalGate` card passes this predicate — its options are plain answers — and is kept
/// out of every batch by the second half of the rule, `attention_ranker::quick_batches`
/// (`card.tier != AttentionTier::TierOne`, `GLOSSARY.md` §5: a high-risk operation is reviewed on its
/// own), which also drops a group of one. That is also why a batch never has to deal with the
/// `DecisionReply` exception: a Tier 2 card is resolved on its own and resumed, not replied to.
fn is_batchable(card: &AttentionCard) -> bool {
    card.options
        .iter()
        .all(|option| resolve_route(card, &option.option_id) == ResolveRoute::DecisionReply)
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

/// `GET /api/v1/briefs/{brief_id}/acceptance-bundle`: the sanitized Stage 4 package the Worker
/// uploaded, so the console can render AC2's file statistics, contract diffs and verify exit codes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AcceptanceBundleResponse {
    /// The requirement the bundle proves.
    pub brief_id: String,
    /// The sanitized bundle, or `None` before the Worker has offered one (no sign-off yet).
    pub bundle: Option<AcceptanceBundle>,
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
            ranker: AttentionRanker::default().with_batch_filter(is_batchable),
        }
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

    /// The Stage 2 engine, when one is attached.
    pub fn stage2_engine(&self) -> Option<&Arc<WorkflowEngine>> {
        self.engine.as_ref()
    }

    /// Rank the inbox as of `now_ms`.
    ///
    /// A pure read: the score depends on how long each card has waited, so it is recomputed here and
    /// never written back — `GET /api/v1/attention-inbox` stays idempotent at the storage layer and
    /// concurrent readers never queue on the WAL writer.
    pub async fn inbox(&self, now_ms: i64) -> Result<AttentionInbox, HubError> {
        let cards = self.db.open_attention_cards().await?;
        let graphs = self.ticket_graphs(&cards).await?;
        Ok(self.ranker.rank(cards, &graphs, now_ms))
    }

    /// Apply every ingested event the Hub still owes a state-machine effect, in
    /// `(worker_id, seq_id)` order, closing each ledger row as it lands.
    ///
    /// This is the recoverable half of ingestion. [`crate::worker_gateway::WorkerGateway::ingest`]
    /// commits the ack, the ledger rows and `last_ack_seq_id` in one transaction; this method is
    /// what turns those ledger rows into state, and it is called after every batch, on reconnect
    /// reconcile and at Hub boot. An event whose application fails keeps its row — so it is retried
    /// by the next call instead of being lost — and the failure is reported rather than swallowed,
    /// because a ledger that never drains is the one condition an operator must see.
    ///
    /// Every stage step is a compare-and-set ([`crate::db::Db::claim_stage2_explore`],
    /// [`crate::db::Db::transition_ticket`], …), so re-applying an event whose first attempt
    /// partially succeeded is safe: the halves that landed are refused and the rest proceed.
    pub async fn apply_pending(&self, gateway: &WorkerGateway) -> Result<Vec<u64>, HubError> {
        let pending = gateway.all_pending_events().await?;
        let mut applied = Vec::new();
        let mut first_error: Option<HubError> = None;
        for envelope in pending {
            match self.apply_event(&envelope.event).await {
                Ok(()) => {
                    gateway
                        .mark_events_applied(&envelope.worker_id, &[envelope.seq_id])
                        .await?;
                    applied.push(envelope.seq_id);
                }
                Err(error) => {
                    eprintln!(
                        "panel-hub: ingested worker event `{}` seq {} of {} but could not apply it: \
                         {error}",
                        envelope.event.event_kind(),
                        envelope.seq_id,
                        envelope.worker_id
                    );
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(applied),
        }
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

    // -- Stage 1 surface ---------------------------------------------------

    /// Bind a repository to `worker_id` (or to no Worker) and return the new project row.
    ///
    /// # Errors
    ///
    /// [`HubError::UnknownWorker`] when the named Worker does not exist: a project pointed at a
    /// denominator that is not there would have nowhere to dispatch a brief.
    pub async fn register_project(
        &self,
        name: &str,
        worker_id: Option<&str>,
    ) -> Result<ProjectResponse, HubError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(HubError::InvalidRequest(
                "a project needs a name".to_string(),
            ));
        }
        let worker_id = match worker_id {
            Some(worker_id) => {
                if self.db.worker_by_id(worker_id).await?.is_none() {
                    return Err(HubError::UnknownWorker(worker_id.to_string()));
                }
                Some(worker_id)
            }
            None => None,
        };
        let project_id = match worker_id {
            Some(worker_id) => self.db.insert_project(name, worker_id).await?,
            None => self.db.insert_project_unbound(name).await?,
        };
        let row = self
            .db
            .project(&project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.clone()))?;
        Ok(ProjectResponse::from(&row))
    }

    /// Every bound project.
    pub async fn projects(&self) -> Result<Vec<ProjectResponse>, HubError> {
        Ok(self
            .db
            .projects()
            .await?
            .iter()
            .map(ProjectResponse::from)
            .collect())
    }

    /// One project with its briefs.
    pub async fn project_detail(
        &self,
        project_id: &str,
    ) -> Result<(ProjectResponse, Vec<BriefSummary>), HubError> {
        let row = self
            .db
            .project(project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.to_string()))?;
        let briefs = self
            .db
            .briefs(project_id)
            .await?
            .iter()
            .map(BriefSummary::from)
            .collect();
        Ok((ProjectResponse::from(&row), briefs))
    }

    /// Freeze a Stage 1 brief and open Stage 2, returning the brief and the queued directive.
    ///
    /// Requires the Stage 2 engine ([`Self::attach_stage2_engine`]): freezing is the engine's step,
    /// and a Hub booted without a `solution-mcp` client must say so instead of half-applying it.
    pub async fn freeze_brief(
        &self,
        brief: &RequirementBrief,
        head_commit_sha: &str,
    ) -> Result<CreateBriefReply, HubError> {
        let engine = self
            .engine
            .as_ref()
            .ok_or(HubError::Stage2EngineUnavailable)?;
        if self.db.project(&brief.project_id).await?.is_none() {
            return Err(HubError::UnknownProject(brief.project_id.clone()));
        }
        let command = engine.freeze_brief(brief, head_commit_sha).await?;
        let row = self
            .db
            .brief(&brief.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief.brief_id.clone()))?;
        Ok(CreateBriefReply {
            brief: BriefSummary::from(&row),
            command,
        })
    }

    /// One brief with its round, its DAG and its open cards — the Spec Studio read model.
    pub async fn brief_detail(&self, brief_id: &str) -> Result<BriefDetailResponse, HubError> {
        let row = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let round = self.db.stage2_round(brief_id, row.active_round).await?;
        let tickets = self
            .db
            .tickets(brief_id)
            .await?
            .into_iter()
            .map(|ticket| TicketResponse {
                ticket_id: ticket.ticket_id,
                status: ticket.status,
                depends_on: ticket.depends_on,
                spec: ticket.spec,
                retry_count: ticket.retry_count,
                integration_commit_sha: ticket.integration_commit_sha,
            })
            .collect();
        let open_cards = self
            .db
            .brief_attention_cards(brief_id)
            .await?
            .into_iter()
            .filter(|card| card.status == AttentionStatus::Open)
            .collect();
        Ok(BriefDetailResponse {
            brief: BriefSummary::from(&row),
            round: round.map(|round| RoundResponse {
                round: round.round,
                head_commit_sha: round.head_commit_sha,
                has_worker_proposal: round.worker_proposal.is_some(),
                mcp_task_id: round.mcp_task_id,
                has_mcp_proposal: round.mcp_proposal.is_some(),
                comparison_report: round.comparison_report,
            }),
            tickets,
            open_cards,
        })
    }

    /// The Stage 4 `AcceptanceBundle` a Worker uploaded for `brief_id`.
    ///
    /// The bundle is the persisted one (`briefs.acceptance_bundle_json`, written when
    /// `WorkerEvent::AcceptanceBundleReady` opened the sign-off card), so a reloaded console renders
    /// the same evidence that card was created from. An unknown brief is an error; a known brief
    /// with no bundle is an explicit `null` rather than an empty bundle that would look like proof.
    pub async fn acceptance_bundle(
        &self,
        brief_id: &str,
    ) -> Result<AcceptanceBundleResponse, HubError> {
        if self.db.brief(brief_id).await?.is_none() {
            return Err(HubError::UnknownBrief(brief_id.to_string()));
        }
        Ok(AcceptanceBundleResponse {
            brief_id: brief_id.to_string(),
            bundle: self.db.acceptance_bundle(brief_id).await?,
        })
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
            ResolveRoute::DecisionReply => self.reply(&card, &resolution).await?,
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

    /// Resolve every selected card of one Quick Batch, in one transaction.
    ///
    /// Every card of a Quick Batch is reply-routed by construction ([`is_batchable`] is the group's
    /// membership rule), so the whole click is one write plus one `HubCommand::DecisionReply` per
    /// card. A group id naming a card whose option belongs to a state machine — which only a
    /// hand-computed id can do, since the inbox never groups one — is refused with
    /// [`HubError::DecisionNotOwned`] *before* anything is written, so a batch can never be half
    /// applied.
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

        let single = ResolveCardRequest {
            chosen_option_id: request.chosen_option_id.clone(),
            open_question_answers: request.open_question_answers.clone(),
            note: request.note.clone(),
            ticket_dag: None,
            target_branch: None,
        };

        // Pass one: read every selected card and build the resolutions, refusing the whole batch if
        // any member is not a reply-only decision. Nothing is written yet.
        let mut resolved: Vec<(AttentionCard, AttentionResolution)> = Vec::new();
        for card_id in &selected {
            let card = self
                .db
                .attention_card(card_id)
                .await?
                .ok_or_else(|| HubError::UnknownCard(card_id.clone()))?;
            if card.status != AttentionStatus::Open {
                // Another driver resolved it between the inbox read and this one: skip, don't fail.
                continue;
            }
            let resolution = self.resolution_for(&card, &single, commander)?;
            let option_id = resolution.chosen_option_id.clone().unwrap_or_default();
            if !is_batchable(&card) {
                return Err(HubError::DecisionNotOwned {
                    card_id: card.card_id.clone(),
                    option_id,
                });
            }
            resolved.push((card, resolution));
        }

        // Pass two: one Commander gesture, one write — including the resumes. A batch member is a
        // `Tier 1` card with plain options, and a Stage 3 agent's question is exactly that when it
        // offers two answers, so the batch path owes every blocked ticket its `Blocked -> Running`
        // edge just as the single-card path does — through the same helper, in the same order.
        if !resolved.is_empty() {
            let gesture: Vec<(&AttentionCard, &AttentionResolution)> = resolved
                .iter()
                .map(|(card, resolution)| (card, resolution))
                .collect();
            let recorded = self
                .scheduler
                .record_resolutions(&gesture, now_ms())
                .await?;

            let mut events = Vec::new();
            for (card, resolution) in &resolved {
                self.reply_to_worker(card, resolution).await?;
                events.push(HubEvent::AttentionCardResolved {
                    card_id: card.card_id.clone(),
                    card_kind: card.kind,
                    resolution: resolution.clone(),
                });
            }
            events.extend(recorded.frames);
            self.publish(events);
        }

        Ok(BatchResolveReply {
            batch_group_id: request.batch_group_id.clone(),
            resolved_card_ids: resolved
                .iter()
                .map(|(card, _)| card.card_id.clone())
                .collect(),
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
        // The record and the resume are one write; the frame ordering below is the console's: the
        // card leaves the inbox first, then the ticket board shows the ticket running again.
        let resumed = self.scheduler.record_resolution(card, resolution).await?;
        self.reply_to_worker(card, resolution).await?;
        let mut events = vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }];
        events.extend(resumed);
        Ok(events)
    }

    /// Enqueue one `HubCommand::DecisionReply` for `resolution` on `card`'s project Worker.
    ///
    /// A `Tier2ApprovalGate` card is deliberately **not** replied to. It registered no ask waiter
    /// (the gate check answered synchronously), so a `DecisionReply` naming its session would be
    /// delivered to that session's oldest open `/ipc/v1/human/ask` — an unrelated question — and the
    /// real answer to it would then be dropped as misaddressed. The Escalation Resume **is** that
    /// card's delivery path: the directive re-dispatches the ticket carrying the resolution, and the
    /// approved operation on it is what the Worker turns into its one-shot approval
    /// (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
    async fn reply_to_worker(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<(), HubError> {
        if card.kind == AttentionKind::Tier2ApprovalGate {
            return Ok(());
        }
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
            // Echoed verbatim: this is the identity the Worker resolves its waiting ask by.
            answer_to: card.answer_to.clone(),
            // The card records the operation a Tier 2 gate asked about; the resolution carries it
            // **only when the Commander allowed it**, because that is the whole of what the Worker
            // needs to make the operation executable once in the resumed session. A refusal carries
            // `None`, so the command gates again rather than granted by a decision that said no.
            tier2_approval: card
                .tier2_approval
                .clone()
                .filter(|_| option_id == CARD_OPTION_TIER2_APPROVE),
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
            graphs.insert(brief_id.to_string(), TicketGraph::from_tickets(&tickets));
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

/// The `Blocked → Running` frame of every ticket an answered card resumed.
///
/// One mapping for both resolve routes: the single-card reply and a Quick Batch resume the same edge
/// and the board reads the same frame either way.
fn resumed_frames(resumed: &[ResumedTicket]) -> Vec<HubEvent> {
    resumed
        .iter()
        .map(|ticket| HubEvent::TicketStatusChanged {
            brief_id: ticket.brief_id.clone(),
            ticket_id: ticket.ticket_id.clone(),
            from: TicketStatus::Blocked,
            to: TicketStatus::Running,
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

/// `POST /api/v1/projects`: bind a repository to the Worker that owns it.
pub async fn create_project_route(
    State(state): State<AppState>,
    _session: WebSession,
    Json(request): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectResponse>), WebError> {
    let project = state
        .web
        .register_project(&request.name, request.worker_id.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(project)))
}

/// `GET /api/v1/projects`: every bound project with its Stage 1 baseline.
pub async fn list_projects_route(
    State(state): State<AppState>,
    _session: WebSession,
) -> Result<Json<Vec<ProjectResponse>>, WebError> {
    Ok(Json(state.web.projects().await?))
}

/// `GET /api/v1/projects/{project_id}`: one project, its baseline and its briefs.
pub async fn project_detail_route(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    _session: WebSession,
) -> Result<Json<ProjectDetailResponse>, WebError> {
    let (project, briefs) = state.web.project_detail(&project_id).await?;
    Ok(Json(ProjectDetailResponse { project, briefs }))
}

/// `POST /api/v1/projects/{project_id}/briefs`: freeze the Stage 1 output and open Stage 2.
pub async fn create_brief_route(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    _session: WebSession,
    Json(request): Json<CreateBriefRequest>,
) -> Result<(StatusCode, Json<CreateBriefReply>), WebError> {
    if request.brief.project_id != project_id {
        return Err(WebError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "project_mismatch",
            "the brief names a different project than the route",
        ));
    }
    let reply = state
        .web
        .freeze_brief(&request.brief, &request.head_commit_sha)
        .await?;
    Ok((StatusCode::CREATED, Json(reply)))
}

/// `GET /api/v1/projects/{project_id}/briefs`: the project's briefs.
pub async fn list_briefs_route(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    _session: WebSession,
) -> Result<Json<Vec<BriefSummary>>, WebError> {
    let (_project, briefs) = state.web.project_detail(&project_id).await?;
    Ok(Json(briefs))
}

/// `GET /api/v1/briefs/{brief_id}`: the round, the DAG and the open decisions of one brief.
pub async fn brief_detail_route(
    State(state): State<AppState>,
    Path(brief_id): Path<String>,
    _session: WebSession,
) -> Result<Json<BriefDetailResponse>, WebError> {
    Ok(Json(state.web.brief_detail(&brief_id).await?))
}

/// `GET /api/v1/briefs/{brief_id}/acceptance-bundle`: the sanitized Stage 4 package.
pub async fn acceptance_bundle_route(
    State(state): State<AppState>,
    Path(brief_id): Path<String>,
    _session: WebSession,
) -> Result<Json<AcceptanceBundleResponse>, WebError> {
    Ok(Json(state.web.acceptance_bundle(&brief_id).await?))
}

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
    //! # Where the seams are
    //!
    //! Everything crosses the Hub exactly as it does in production
    //! (`docs/specs/m2-panel-hub.md` §Testing Decisions): Worker events go in through
    //! `POST /api/v1/worker/events`, directives come out of `GET /api/v1/worker/poll`, and each
    //! batch's `ack_cmd_ids` retires what the Worker saw — the spec's own good test, "poll as the
    //! Worker to verify only `DispatchTicket(T1)` is returned, report `T1 Succeeded` to verify `T2`
    //! and `T3` unlock", is `the_worker_reports_the_diamond_awake_one_level_at_a_time` verbatim. The
    //! Commander's side is `GET /api/v1/attention-inbox`, the two resolve endpoints and
    //! `GET /api/v1/events/stream`, always through the real router over a real SQLite WAL database.
    //!
    //! Stage 1 crosses the same seam: the project is bound through `POST /api/v1/projects` and the
    //! brief is frozen through `POST /api/v1/projects/{project_id}/briefs`, so a Stage 2 flow runs
    //! from the console's first click to the `DispatchTicket` poll with no in-process shortcut. Only
    //! the Web user and the Worker node token are seeded through the admin routes an operator uses.

    use super::*;
    use crate::auth::CSRF_HEADER;
    use crate::mcp_client::fixtures::{
        sample_brief, sample_dag, sample_repo_facts, sample_report, sample_worker_proposal,
    };
    use crate::mcp_client::BlindMcpClient;
    use crate::worker_gateway::EventsAccepted;
    use crate::{bootstrap_admin_user, router, AuthConfig};
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request};
    use axum::Router;
    use http_body_util::BodyExt;
    use panel_protocol::domain::{
        FileDiffSummary, RequirementBrief, VerifyCmdResult, VerifyPhase, VerifyReport,
    };
    use panel_protocol::state::AgentRunState;
    use panel_protocol::wire::{
        AcceptanceBundleReadyEvent, HubCommandEnvelope, Stage2CompareCompletedEvent,
        Stage2ExploreCompletedEvent, WorkerEventBatch, WorkerEventEnvelope,
    };
    use serde_json::{json, Value};
    use std::cell::{Cell, RefCell};
    use tower::ServiceExt;

    const HEAD_COMMIT: &str = "b847ef5";
    const USERNAME: &str = "commander";
    const PASSWORD: &str = "correct-horse-battery-staple";
    /// The enum a Stage 3 agent offers when it asks whether to reuse the existing helper.
    const AGENT_OPTIONS: [&str; 2] = ["reuse", "extract"];

    struct Harness {
        _dir: tempfile::TempDir,
        app: Router,
        worker_id: String,
        node_token: String,
        project_id: String,
        brief: RequirementBrief,
        cookie: String,
        csrf: String,
        /// The next `seq_id` this Worker will stamp, so every batch is a fresh one.
        seq: Cell<u64>,
        /// `cmd_id`s this Worker was handed and has not acknowledged yet.
        unacked: RefCell<Vec<String>>,
    }

    async fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open database");
        db.init().await.expect("init schema");
        bootstrap_admin_user(&db, USERNAME, PASSWORD)
            .await
            .expect("commander account");

        // The fast-track Stage 2 flow below never calls `solution-mcp`, so the client is inert; it is
        // attached because `WorkflowEngine` owns the Stage 2 decision options.
        let state = AppState::new(db, AuthConfig::default()).with_stage2_engine(
            BlindMcpClient::new("http://127.0.0.1:9/mcp", "mcp_unused_token"),
        );
        let app = router(state.clone());

        let mut harness = Harness {
            _dir: dir,
            app,
            worker_id: String::new(),
            node_token: String::new(),
            project_id: String::new(),
            brief: sample_brief(true),
            cookie: String::new(),
            csrf: String::new(),
            seq: Cell::new(0),
            unacked: RefCell::new(Vec::new()),
        };
        let (cookie, csrf) = harness.login().await;
        harness.cookie = cookie;
        harness.csrf = csrf;

        // The Worker credential and the project binding both come from the admin/Stage 1 routes an
        // operator and the console use.
        let (worker_id, node_token) = harness.issue_worker_token().await;
        harness.worker_id = worker_id.clone();
        harness.node_token = node_token;
        harness.project_id = harness.bind_project("panel").await;
        harness.brief.project_id = harness.project_id.clone();
        harness
    }

    // -- request builders --------------------------------------------------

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

    fn parse<T: serde::de::DeserializeOwned>(body: &Value) -> T {
        serde_json::from_value(body.clone()).expect("the body deserializes")
    }

    // -- Worker-side wire events -------------------------------------------

    fn ticket_moved(ticket_id: &str, from: TicketStatus, to: TicketStatus) -> WorkerEvent {
        WorkerEvent::TicketStatusChanged(TicketStatusChangedEvent {
            brief_id: None,
            ticket_id: ticket_id.to_string(),
            from,
            to,
            verify_report: None,
            repair_count: None,
        })
    }

    /// A Phase A/B retry edge, which is the only report that carries a repair count.
    fn ticket_repaired(
        ticket_id: &str,
        from: TicketStatus,
        to: TicketStatus,
        repairs: u32,
    ) -> WorkerEvent {
        WorkerEvent::TicketStatusChanged(TicketStatusChangedEvent {
            brief_id: None,
            ticket_id: ticket_id.to_string(),
            from,
            to,
            verify_report: None,
            repair_count: Some(repairs),
        })
    }

    fn ticket_succeeded(ticket_id: &str, commit: &str) -> WorkerEvent {
        WorkerEvent::TicketSucceeded(TicketSucceededEvent {
            brief_id: None,
            ticket_id: ticket_id.to_string(),
            integration_commit_sha: commit.to_string(),
            verify_report: verify_report(ticket_id, VerifyPhase::PhaseB),
        })
    }

    /// The Tier 2 gate a Stage 3 agent's high-risk tool call raises. It blocks a *tool call* rather
    /// than a registered ask, so it registers no waiter at all on the Worker side.
    fn tier2_ask(ticket_id: &str) -> WorkerEvent {
        WorkerEvent::Tier2ApprovalRequested(Tier2ApprovalRequestedEvent {
            brief_id: None,
            gate_id: None,
            session_id: format!("sess-{ticket_id}"),
            ticket_id: ticket_id.to_string(),
            tool_name: "bash".to_string(),
            target: "git push origin main".to_string(),
            reason: "Tier 2 high-risk command".to_string(),
        })
    }

    fn question(ticket_id: &str, options: &[&str]) -> WorkerEvent {
        WorkerEvent::HumanDecisionRequested(HumanDecisionRequestedEvent {
            brief_id: None,
            session_id: format!("sess-{ticket_id}"),
            ask_id: format!("ask-{ticket_id}"),
            ticket_id: ticket_id.to_string(),
            question: "Should the next ticket reuse the existing glob helper?".to_string(),
            options: options.iter().map(ToString::to_string).collect(),
            recommended_option: options[0].to_string(),
            context: "the helper already normalises both patterns".to_string(),
        })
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

    impl Harness {
        // -- the Commander's side -------------------------------------------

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

        /// `POST /api/v1/admin/worker-tokens`: issue this Hub's Worker credential the way an operator
        /// does, returning `(worker_id, node_token)`.
        async fn issue_worker_token(&self) -> (String, String) {
            let (status, body) = self
                .post_json(
                    "/api/v1/admin/worker-tokens",
                    &json!({ "name": "work-wsl-01" }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            (
                body["worker_id"].as_str().expect("worker id").to_string(),
                body["node_token"].as_str().expect("node token").to_string(),
            )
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

        /// `GET /api/v1/attention-inbox` as the console reads it.
        async fn inbox(&self) -> Value {
            let (status, body) = self.get_json("/api/v1/attention-inbox").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }

        // -- the Worker's side ----------------------------------------------

        /// `GET /api/v1/worker/poll`: hand out every unacknowledged directive.
        ///
        /// What comes back is remembered as unacknowledged, so the next [`Self::publish`] retires it —
        /// re-delivery until `ack_cmd_ids` is the real protocol, and it is what keeps each poll's
        /// directives attributable to the step that earned them.
        async fn poll(&self) -> Vec<HubCommand> {
            let (status, _headers, body) = self
                .send(
                    Request::builder()
                        .method("GET")
                        .uri("/api/v1/worker/poll?timeout_s=0")
                        .header(header::AUTHORIZATION, format!("Bearer {}", self.node_token))
                        .body(Body::empty())
                        .expect("request"),
                )
                .await;
            if status == StatusCode::NO_CONTENT {
                return Vec::new();
            }
            assert_eq!(status, StatusCode::OK, "{body}");
            let envelopes: Vec<HubCommandEnvelope> = parse(&body);
            self.unacked.borrow_mut().extend(
                envelopes
                    .iter()
                    .map(|envelope| envelope.cmd_id.clone())
                    .collect::<Vec<_>>(),
            );
            envelopes
                .into_iter()
                .map(|envelope| envelope.command)
                .collect()
        }

        /// The `DispatchTicket` directives `commands` carries, as `(ticket_id, integration_head_sha)`.
        fn dispatched(commands: &[HubCommand]) -> Vec<(String, String)> {
            commands
                .iter()
                .filter_map(|command| match command {
                    HubCommand::DispatchTicket(command) => Some((
                        command.ticket.ticket_id.clone(),
                        command.integration_head_sha.clone(),
                    )),
                    _ => None,
                })
                .collect()
        }

        /// The `DispatchTicket` directives `commands` carries, with the answer each one replays.
        ///
        /// The resume payload is what tells a re-dispatched ticket apart from a first dispatch, so
        /// the tests that care read it rather than the `(ticket_id, sha)` pair.
        fn resumed(commands: &[HubCommand]) -> Vec<(String, Option<AttentionResolution>)> {
            commands
                .iter()
                .filter_map(|command| match command {
                    HubCommand::DispatchTicket(command) => {
                        Some((command.ticket.ticket_id.clone(), command.resume.clone()))
                    }
                    _ => None,
                })
                .collect()
        }

        /// Poll and return only the dispatched tickets.
        async fn polled_tickets(&self) -> Vec<(String, String)> {
            Self::dispatched(&self.poll().await)
        }

        /// Poll and return only the dispatched tickets, with their resume payloads.
        async fn polled_resumes(&self) -> Vec<(String, Option<AttentionResolution>)> {
            Self::resumed(&self.poll().await)
        }

        /// Post one batch of events as the Worker, acknowledging what it was handed so far.
        async fn publish(&self, events: Vec<WorkerEvent>) -> EventsAccepted {
            let envelopes: Vec<WorkerEventEnvelope> = events
                .into_iter()
                .map(|event| self.envelope(event))
                .collect();
            self.post_batch(envelopes).await
        }

        /// Post `events` exactly as given — the retry case, where the `seq_id`s repeat.
        async fn post_batch(&self, events: Vec<WorkerEventEnvelope>) -> EventsAccepted {
            let batch = WorkerEventBatch {
                worker_id: self.worker_id.clone(),
                ack_cmd_ids: std::mem::take(&mut *self.unacked.borrow_mut()),
                events,
            };
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/worker/events")
                .header(header::AUTHORIZATION, format!("Bearer {}", self.node_token))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&batch).expect("serialize batch"),
                ))
                .expect("request");
            let (status, _headers, body) = self.send(request).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            parse(&body)
        }

        /// `POST /api/v1/worker/reconcile`: the reconnect alignment the Worker runs on boot.
        async fn reconcile(&self) -> (StatusCode, Value) {
            let snapshot = panel_protocol::wire::ReconcileSnapshot {
                worker_id: self.worker_id.clone(),
                reported_seq_id: self.seq.get(),
                last_ack_seq_id: 0,
                active_sessions: Vec::new(),
                reported_at_ms: now_ms(),
            };
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/worker/reconcile")
                .header(header::AUTHORIZATION, format!("Bearer {}", self.node_token))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&snapshot).expect("serialize snapshot"),
                ))
                .expect("request");
            let (status, _headers, body) = self.send(request).await;
            (status, body)
        }

        fn envelope(&self, event: WorkerEvent) -> WorkerEventEnvelope {
            let seq_id = self.seq.get() + 1;
            self.seq.set(seq_id);
            WorkerEventEnvelope {
                seq_id,
                worker_id: self.worker_id.clone(),
                emitted_at_ms: now_ms(),
                event,
            }
        }

        /// Publish the verification walk from `from` through Phase A, Phase B and `Succeeded`.
        async fn run_ticket(&self, ticket_id: &str, from: TicketStatus, commit: &str) {
            let mut events = Vec::new();
            let mut current = from;
            for next in [
                TicketStatus::Running,
                TicketStatus::VerifyingTicket,
                TicketStatus::MergingIntegration,
            ] {
                if next == current {
                    continue;
                }
                events.push(ticket_moved(ticket_id, current, next));
                current = next;
            }
            events.push(ticket_succeeded(ticket_id, commit));
            let expected = events.len();
            let accepted = self.publish(events).await;
            assert_eq!(
                accepted.applied_seq_ids.len(),
                expected,
                "every report of {ticket_id} is applied: {accepted:?}"
            );
        }

        // -- Stage 1 setup and the Stage 2 round ----------------------------

        /// `POST /api/v1/projects`: bind a repository to this harness's Worker.
        async fn bind_project(&self, name: &str) -> String {
            let (status, body) = self
                .post_json(
                    "/api/v1/projects",
                    &json!({ "name": name, "worker_id": self.worker_id }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            assert_eq!(body["worker_id"], json!(self.worker_id));
            assert_eq!(body["current_stage"], json!("discuss"));
            body["project_id"].as_str().expect("project id").to_string()
        }

        /// Freeze `brief` through `POST /api/v1/projects/{project_id}/briefs`, then take the
        /// `DispatchExplore` it queued off the Worker long poll.
        ///
        /// The `DispatchExplore` is acknowledged here, so every later poll only shows what the stage
        /// change under test dispatched.
        async fn freeze(&self, brief: &RequirementBrief) {
            let (status, body) = self
                .post_json(
                    &format!("/api/v1/projects/{}/briefs", brief.project_id),
                    &json!({ "brief": brief, "head_commit_sha": HEAD_COMMIT }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            assert_eq!(body["brief"]["brief_id"], json!(brief.brief_id));
            assert_eq!(
                body["brief"]["stage2_substate"],
                json!("worker_exploring"),
                "freezing opens Stage 2 in its entry state: {body}"
            );
            assert_eq!(body["brief"]["active_round"], json!(1));
            assert!(
                matches!(
                    body["command"]["command"]["type"].as_str(),
                    Some("dispatch_explore")
                ),
                "freezing queues the round-1 exploration: {body}"
            );

            let commands = self.poll().await;
            assert!(
                commands.iter().any(|command| matches!(
                    command,
                    HubCommand::DispatchExplore(command)
                        if command.brief.brief_id == brief.brief_id && command.proposal_round == 1
                )),
                "freezing the brief dispatches round 1's exploration: {commands:?}"
            );
        }

        /// Drive a `fast_track` brief to its open `Stage2SpecGate` card over the Worker ingress.
        async fn reach_spec_gate(&self, brief: &RequirementBrief) -> String {
            self.freeze(brief).await;
            self.publish(vec![WorkerEvent::Stage2ExploreCompleted(
                Stage2ExploreCompletedEvent {
                    brief_id: brief.brief_id.clone(),
                    proposal_round: 1,
                    repo_facts: sample_repo_facts(),
                    worker_proposal: sample_worker_proposal(),
                },
            )])
            .await;
            // Fast-track mode skips the blind proposal, so Stage 2.1's upload is answered with the
            // comparison dispatch immediately.
            let commands = self.poll().await;
            assert!(
                commands
                    .iter()
                    .any(|command| matches!(command, HubCommand::DispatchCompare(_))),
                "Stage 2.1's upload dispatches the comparison: {commands:?}"
            );

            let mut report = sample_report(true, 1);
            report.brief_id = brief.brief_id.clone();
            report.project_id = brief.project_id.clone();
            self.publish(vec![WorkerEvent::Stage2CompareCompleted(
                Stage2CompareCompletedEvent {
                    brief_id: brief.brief_id.clone(),
                    proposal_round: 1,
                    report,
                },
            )])
            .await;

            self.open_card(&brief.brief_id, "stage2_spec_gate").await
        }

        /// `POST /api/v1/attention-inbox/{card_id}/resolve`.
        async fn resolve(&self, card_id: &str, body: Value) -> (StatusCode, Value) {
            self.post_json(&format!("/api/v1/attention-inbox/{card_id}/resolve"), &body)
                .await
        }

        /// Approve `brief`'s spec gate with the report's own four-ticket plan.
        async fn approve_diamond(&self, brief: &RequirementBrief) -> String {
            let card_id = self.reach_spec_gate(brief).await;
            let (status, body) = self
                .resolve(
                    &card_id,
                    json!({
                        "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                        "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            card_id
        }

        /// The `tickets.retry_count` the Hub has persisted for `ticket_id` of this harness's brief.
        async fn ticket_retry_count(&self, ticket_id: &str) -> u64 {
            let (status, body) = self
                .get_json(&format!("/api/v1/briefs/{}", self.brief.brief_id))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["tickets"]
                .as_array()
                .expect("tickets")
                .iter()
                .find(|ticket| ticket["ticket_id"] == json!(ticket_id))
                .and_then(|ticket| ticket["retry_count"].as_u64())
                .unwrap_or_else(|| panic!("no stored ticket {ticket_id}: {body}"))
        }

        /// The lifecycle state the Hub has stored for `ticket_id` of this harness's brief.
        async fn ticket_status(&self, ticket_id: &str) -> String {
            let (status, body) = self
                .get_json(&format!("/api/v1/briefs/{}", self.brief.brief_id))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["tickets"]
                .as_array()
                .expect("tickets")
                .iter()
                .find(|ticket| ticket["ticket_id"] == json!(ticket_id))
                .and_then(|ticket| ticket["status"].as_str())
                .unwrap_or_else(|| panic!("no stored ticket {ticket_id}: {body}"))
                .to_string()
        }

        /// The id of the one open card of `brief` with `kind`.
        async fn open_card(&self, brief_id: &str, kind: &str) -> String {
            let inbox = self.inbox().await;
            inbox["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .find(|card| card["brief_id"] == brief_id && card["kind"] == kind)
                .and_then(|card| card["card_id"].as_str())
                .unwrap_or_else(|| panic!("no open `{kind}` card for {brief_id}: {inbox}"))
                .to_string()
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

        /// Walk `T1` up to `Running` and let its agent ask `options`; the card it opens stays open.
        async fn t1_asks(&self, options: &[&str]) -> String {
            self.publish(vec![
                ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
                question("T1", options),
            ])
            .await;
            self.open_card(&self.brief.brief_id, "stage3_blocked_question")
                .await
        }

        /// Resolve one card as the Commander and assert the answer was recorded.
        async fn resolve_option(&self, card_id: &str, option_id: &str) {
            let (status, body) = self
                .resolve(
                    card_id,
                    json!({ "chosen_option_id": option_id, "note": "decided" }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["resolved_card_ids"], json!([card_id]), "{body}");
        }
    }

    // -- criterion 1: approving the spec gate -------------------------------

    #[tokio::test]
    async fn approving_the_spec_gate_freezes_the_dag_and_dispatches_its_roots() {
        let h = harness().await;
        let card_id = h.reach_spec_gate(&h.brief).await;

        // The Commander's inline adjustment: drop the sink, so the accepted graph is T1 -> (T2, T3).
        let mut adjusted = sample_dag();
        adjusted.tickets.retain(|ticket| ticket.ticket_id != "T4");

        let (status, body) = h
            .resolve(
                &card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                    "note": "freeze the adjusted plan",
                    "ticket_dag": adjusted,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dispatched_ticket_ids"], json!(["T1"]));

        // The Worker's next poll carries exactly the root, with the frozen spec on it.
        let commands = h.poll().await;
        assert_eq!(
            Harness::dispatched(&commands),
            vec![("T1".to_string(), HEAD_COMMIT.to_string())],
            "only depends_on == [] is dispatchable"
        );
        let HubCommand::DispatchTicket(root) = &commands[0] else {
            panic!("expected DispatchTicket, got {:?}", commands[0]);
        };
        assert_eq!(
            root.ticket.integration_branch,
            "panel/brief-stage2/integration"
        );
        assert_eq!(root.ticket.max_verify_retries, DEFAULT_MAX_VERIFY_RETRIES);
        assert!(root.ticket.depends_on.is_empty());
        assert_eq!(root.ticket.brief_id, h.brief.brief_id);

        // The gate is gone from the inbox: the decision was taken.
        assert!(
            !h.inbox().await["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .any(|card| card["card_id"] == json!(card_id)),
            "a resolved card leaves the inbox"
        );

        // The adjusted graph, not the report's four tickets: T1 unlocks exactly T2 and T3.
        h.run_ticket("T1", TicketStatus::Ready, "land-t1").await;
        assert_eq!(
            Harness::dispatched(&h.poll().await)
                .into_iter()
                .map(|(ticket_id, _)| ticket_id)
                .collect::<Vec<_>>(),
            vec!["T2".to_string(), "T3".to_string()],
            "the accepted DAG has three tickets, so T4 was never instantiated"
        );
    }

    #[tokio::test]
    async fn an_approval_with_an_unanswered_mandatory_question_is_refused() {
        let h = harness().await;
        let card_id = h.reach_spec_gate(&h.brief).await;

        let (status, body) = h
            .resolve(
                &card_id,
                json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            h.open_card(&h.brief.brief_id, "stage2_spec_gate").await,
            card_id,
            "a refused approval leaves the gate open"
        );
        assert!(h.poll().await.is_empty(), "and dispatches nothing");
    }

    #[tokio::test]
    async fn an_approval_of_a_cyclic_dag_is_refused_by_the_m1_validator() {
        let h = harness().await;
        let card_id = h.reach_spec_gate(&h.brief).await;

        let mut cyclic = sample_dag();
        cyclic
            .tickets
            .iter_mut()
            .find(|ticket| ticket.ticket_id == "T1")
            .expect("T1 exists")
            .depends_on = vec!["T4".to_string()];

        let (status, body) = h
            .resolve(
                &card_id,
                json!({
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
        assert!(
            h.poll().await.is_empty(),
            "a refused graph dispatches nothing"
        );
    }

    // -- criterion 2: topological unlocking ---------------------------------

    #[tokio::test]
    async fn the_worker_reports_the_diamond_awake_one_level_at_a_time() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        assert_eq!(
            h.polled_tickets().await,
            vec![("T1".to_string(), HEAD_COMMIT.to_string())],
            "the diamond starts at its root"
        );

        // T1 lands: both arms unlock together, from the commit T1 landed as.
        h.run_ticket("T1", TicketStatus::Ready, "land-t1").await;
        assert_eq!(
            h.polled_tickets().await,
            vec![
                ("T2".to_string(), "land-t1".to_string()),
                ("T3".to_string(), "land-t1".to_string()),
            ],
            "both arms of the diamond are dispatched at once"
        );

        // T2 alone: the sink waits.
        h.run_ticket("T2", TicketStatus::Ready, "land-t2").await;
        assert!(
            h.poll().await.is_empty(),
            "one arm is not both arms, so nothing new is dispatched"
        );

        // T3 lands: the sink unlocks immediately.
        h.run_ticket("T3", TicketStatus::Ready, "land-t3").await;
        assert_eq!(
            h.polled_tickets().await,
            vec![("T4".to_string(), "land-t3".to_string())],
            "the sink is dispatched as soon as its last dependency succeeds"
        );
    }

    /// The Stage 3 lifecycle the escalation path rides on: dispatch leaves the row `Ready`, the
    /// Worker's own `Ready → Running` report moves it, and every later report of the ticket is
    /// applied — which is exactly what the Hub could not do while nothing produced that edge.
    ///
    /// `run_ticket` in the harness walks a ticket from wherever it already is, so this test drives
    /// the pair the Worker emits (`verify_loop::run_ticket`) by hand instead, one report at a time.
    #[tokio::test]
    async fn a_dispatched_ticket_runs_then_verifies_and_unlocks_its_dependents() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        assert_eq!(
            h.polled_tickets().await,
            vec![("T1".to_string(), HEAD_COMMIT.to_string())],
            "the diamond starts at its root"
        );
        assert_eq!(
            h.ticket_status("T1").await,
            "ready",
            "dispatch moves a ticket out of Pending and no further: nothing claims an agent is \
             working before the Worker says so"
        );

        // The Worker reports `Ready -> Running` when the ticket's session comes up.
        let accepted = h
            .publish(vec![ticket_moved(
                "T1",
                TicketStatus::Ready,
                TicketStatus::Running,
            )])
            .await;
        assert_eq!(
            accepted.applied_seq_ids.len(),
            1,
            "the start report is applied, not dropped against a status the Hub never wrote"
        );
        assert_eq!(h.ticket_status("T1").await, "running");

        // A re-delivered start report is a replay, not a stage-machine violation.
        h.publish(vec![ticket_moved(
            "T1",
            TicketStatus::Ready,
            TicketStatus::Running,
        )])
        .await;
        assert_eq!(h.ticket_status("T1").await, "running");

        // Phase A, then Phase B, then the landing: each report finds the row its `from` names.
        h.publish(vec![
            ticket_moved("T1", TicketStatus::Running, TicketStatus::VerifyingTicket),
            ticket_moved(
                "T1",
                TicketStatus::VerifyingTicket,
                TicketStatus::MergingIntegration,
            ),
        ])
        .await;
        assert_eq!(h.ticket_status("T1").await, "merging_integration");

        // `on_ticket_succeeded` resolves the row by the edge it can take; a `Ready` row would have
        // made it an `Err(HubError::Transition)` and left the arms locked.
        h.publish(vec![ticket_succeeded("T1", "land-t1")]).await;
        assert_eq!(h.ticket_status("T1").await, "succeeded");
        assert_eq!(
            h.polled_tickets().await,
            vec![
                ("T2".to_string(), "land-t1".to_string()),
                ("T3".to_string(), "land-t1".to_string()),
            ],
            "the landed ticket unlocks both arms of the diamond"
        );
    }

    /// A Phase A/B repair reaches `tickets.retry_count`, so the board's `retry n / 3` is the Hub's
    /// persisted number rather than a console guess (`docs/adr/0008` §2).
    #[tokio::test]
    async fn a_repair_report_advances_the_tickets_retry_count() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            ticket_moved("T1", TicketStatus::Running, TicketStatus::VerifyingTicket),
        ])
        .await;
        assert_eq!(h.ticket_retry_count("T1").await, 0, "no repair yet");

        // Phase A failed inside the budget: the loop spent its first repair.
        h.publish(vec![ticket_repaired(
            "T1",
            TicketStatus::VerifyingTicket,
            TicketStatus::Running,
            1,
        )])
        .await;
        assert_eq!(h.ticket_retry_count("T1").await, 1);

        // A report that carries no repair never resets the column.
        h.publish(vec![ticket_moved(
            "T1",
            TicketStatus::Running,
            TicketStatus::VerifyingTicket,
        )])
        .await;
        assert_eq!(h.ticket_retry_count("T1").await, 1);

        // Phase B conflicted: the second repair lands on the same column.
        h.publish(vec![ticket_moved(
            "T1",
            TicketStatus::VerifyingTicket,
            TicketStatus::MergingIntegration,
        )])
        .await;
        h.publish(vec![ticket_repaired(
            "T1",
            TicketStatus::MergingIntegration,
            TicketStatus::Running,
            2,
        )])
        .await;
        assert_eq!(h.ticket_retry_count("T1").await, 2);
    }

    #[tokio::test]
    async fn a_retried_event_batch_advances_a_stage_once() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // The Worker loses the answer and retries the same batch: same seq_ids, no re-application.
        let walk: Vec<WorkerEventEnvelope> = [
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            ticket_moved("T1", TicketStatus::Running, TicketStatus::VerifyingTicket),
            ticket_moved(
                "T1",
                TicketStatus::VerifyingTicket,
                TicketStatus::MergingIntegration,
            ),
            ticket_succeeded("T1", "land-t1"),
        ]
        .into_iter()
        .map(|event| h.envelope(event))
        .collect();
        let first = h.post_batch(walk.clone()).await;
        assert_eq!(first.applied_seq_ids.len(), 4);
        let retried = h.post_batch(walk).await;
        assert!(retried.applied_seq_ids.is_empty(), "{retried:?}");
        assert_eq!(retried.ignored_seq_ids.len(), 4);

        // A second `TicketSucceeded` under a fresh `seq_id` is a replay of the same fact, not a
        // second landing: the arms are dispatched once.
        h.publish(vec![ticket_succeeded("T1", "land-t1")]).await;
        assert_eq!(
            h.polled_tickets().await,
            vec![
                ("T2".to_string(), "land-t1".to_string()),
                ("T3".to_string(), "land-t1".to_string()),
            ],
            "a replayed success unlocks and dispatches exactly once"
        );
    }

    // -- criterion 3: Stage 4 ----------------------------------------------

    #[tokio::test]
    async fn the_acceptance_bundle_opens_the_stage4_sign_off_and_its_resolution_lands_the_branch() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // An early bundle is refused: acceptance signs off finished work.
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;
        assert!(
            !h.inbox().await["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .any(|card| card["kind"] == "stage4_sign_off"),
            "a bundle that arrives before the last ticket opens nothing"
        );

        for (ticket_id, from, commit) in [
            ("T1", TicketStatus::Ready, "land-t1"),
            ("T2", TicketStatus::Ready, "land-t2"),
            ("T3", TicketStatus::Ready, "land-t3"),
            ("T4", TicketStatus::Ready, "land-t4"),
        ] {
            h.run_ticket(ticket_id, from, commit).await;
        }
        let _ = h.poll().await;

        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;

        let inbox = h.inbox().await;
        let sign_off = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|card| card["kind"] == "stage4_sign_off")
            .unwrap_or_else(|| panic!("the bundle opens the sign-off card: {inbox}"));
        assert_eq!(
            sign_off["tier"], "tier_2",
            "a sign-off is never batched: it lands a branch"
        );
        assert_eq!(sign_off["status"], "open");
        let card_id = sign_off["card_id"].as_str().expect("id").to_string();

        let (status, body) = h
            .resolve(
                &card_id,
                json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let finalize = h
            .poll()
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
        assert!(
            !h.inbox().await["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .any(|card| card["card_id"] == json!(card_id)),
            "a signed-off card leaves the inbox"
        );
    }

    /// AC2's channel: the bundle the sign-off card was created from is readable by the console, so a
    /// reloaded tab renders the same evidence instead of only what the card's question summarises.
    #[tokio::test]
    async fn the_console_reads_the_persisted_acceptance_bundle() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // Before the Worker offers one, the answer is an explicit `null` rather than an empty bundle.
        let (status, body) = h
            .get_json(&format!(
                "/api/v1/briefs/{}/acceptance-bundle",
                h.brief.brief_id
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["bundle"].is_null(), "{body}");

        for (ticket_id, commit) in [
            ("T1", "land-t1"),
            ("T2", "land-t2"),
            ("T3", "land-t3"),
            ("T4", "land-t4"),
        ] {
            h.run_ticket(ticket_id, TicketStatus::Ready, commit).await;
        }
        let _ = h.poll().await;
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;

        let (status, body) = h
            .get_json(&format!(
                "/api/v1/briefs/{}/acceptance-bundle",
                h.brief.brief_id
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["brief_id"], json!(h.brief.brief_id), "{body}");
        // The three things the Stage 4 view renders: file statistics, contract diffs, exit codes.
        assert_eq!(
            body["bundle"]["file_diffs"][0]["path"], "<REPO_ROOT>/crates/panel-hub/src/db.rs",
            "{body}"
        );
        assert_eq!(body["bundle"]["head_commit_sha"], "land-t4", "{body}");
        assert_eq!(
            body["bundle"]["ticket_reports"][0]["ticket_id"], "T1",
            "every landed ticket's verification travels with the bundle"
        );
        assert_eq!(
            body["bundle"]["global_verify_report"]["passed"], true,
            "{body}"
        );

        // The persisted counter the board renders per node, rather than a number the console invents.
        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(
            detail["tickets"][0]["retry_count"], 0,
            "the board reads the Hub's own persisted retry counter: {detail}"
        );

        // An unknown brief is a `404`, not an empty bundle.
        let (status, _) = h
            .get_json("/api/v1/briefs/no-such-brief/acceptance-bundle")
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The Stage 4 re-offer, from the Hub's side: a Worker that retries its batch, or that re-bundles
    /// a completed requirement after a reboot, must not open a second sign-off card and must not be
    /// refused. `Accept` is terminal, so a refusal would leave the ingest row permanently unappliable
    /// — the poisoned applied-event ledger of `docs/adr/0001-…`.
    #[tokio::test]
    async fn a_re_offered_bundle_for_an_accepted_brief_is_absorbed() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        for (ticket_id, commit) in [
            ("T1", "land-t1"),
            ("T2", "land-t2"),
            ("T3", "land-t3"),
            ("T4", "land-t4"),
        ] {
            h.run_ticket(ticket_id, TicketStatus::Ready, commit).await;
        }
        let offer = || {
            WorkerEvent::AcceptanceBundleReady(AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            })
        };
        h.publish(vec![offer()]).await;
        let card_id = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        // The same bundle arrives twice while the card is still open: one card, no error.
        let re_offered = h.publish(vec![offer()]).await;
        assert_eq!(
            re_offered.applied_seq_ids.len(),
            1,
            "the re-offer is ingested like any other event: {re_offered:?}"
        );
        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([]),
            "the re-offer is applied, not left owed: {directive}"
        );
        let inbox = h.inbox().await;
        let open_sign_offs: Vec<&Value> = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .filter(|card| card["kind"] == "stage4_sign_off")
            .collect();
        assert_eq!(
            open_sign_offs.len(),
            1,
            "a re-offered bundle opens no second sign-off card: {open_sign_offs:?}"
        );
        assert_eq!(open_sign_offs[0]["card_id"], json!(card_id));

        // The Commander signs off, and the rebooted Worker offers the bundle once more.
        let (status, body) = h
            .resolve(
                &card_id,
                json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let _ = h.poll().await;

        let after_sign_off = h.publish(vec![offer()]).await;
        assert_eq!(
            after_sign_off.applied_seq_ids.len(),
            1,
            "{after_sign_off:?}"
        );
        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([]),
            "a bundle for an already signed-off brief is absorbed: {directive}"
        );
        assert!(
            !h.inbox().await["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .any(|card| card["kind"] == "stage4_sign_off"),
            "a signed-off brief never returns to the inbox"
        );
    }

    #[tokio::test]
    async fn a_sign_off_can_target_a_named_branch_and_archive_a_tag_instead_of_merging() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        for (ticket_id, commit) in [
            ("T1", "land-t1"),
            ("T2", "land-t2"),
            ("T3", "land-t3"),
            ("T4", "land-t4"),
        ] {
            h.run_ticket(ticket_id, TicketStatus::Ready, commit).await;
        }
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;
        let _ = h.poll().await;
        let card_id = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        let (status, body) = h
            .resolve(
                &card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_ACCEPT_AND_TAG,
                    "target_branch": "release",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let finalize = h
            .poll()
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

    /// The `quick_win_speed` the Hub documents is the one the card builders actually store.
    ///
    /// The term has no formula behind it — nothing estimates a `T_est_sec` — so the mapping in
    /// `docs/adr/0005-attention-score-is-an-additive-weighted-sum.md`, `docs/specs/m2-panel-hub.md`
    /// and the `attention_ranker` banner *is* the contract. This test is what keeps the three
    /// documents and the three builders below from drifting apart again; the Stage 2 half of the
    /// table is pinned in the `workflow_engine` card tests.
    #[tokio::test]
    async fn the_documented_quick_win_speed_mapping_is_what_the_card_builders_store() {
        let h = harness().await;
        let spec_gate = h.reach_spec_gate(&h.brief).await;
        assert_eq!(
            quick_win_speed_of(&h.inbox().await, &spec_gate),
            json!(0.5),
            "a Stage2SpecGate is a 0.5 constant"
        );

        let (status, body) = h
            .resolve(
                &spec_gate,
                json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let _ = h.poll().await;

        // A Stage 3 agent's question. Its own harness, because the card builder under test also
        // blocks the ticket (`Running -> Blocked`), which would hide the next card behind it.
        let question_card = h.t1_asks(&AGENT_OPTIONS).await;
        assert_eq!(
            quick_win_speed_of(&h.inbox().await, &question_card),
            json!(0.5),
            "a Stage3BlockedQuestion is a 0.5 constant"
        );

        // And the Tier 2 gate the same session may need.
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            WorkerEvent::Tier2ApprovalRequested(Tier2ApprovalRequestedEvent {
                brief_id: None,
                gate_id: None,
                session_id: "sess-T1".to_string(),
                ticket_id: "T1".to_string(),
                tool_name: "bash".to_string(),
                target: "git push origin main".to_string(),
                reason: "Tier 2 high-risk command".to_string(),
            }),
        ])
        .await;
        let tier2_card = h.open_card(&h.brief.brief_id, "tier2_approval_gate").await;
        assert_eq!(
            quick_win_speed_of(&h.inbox().await, &tier2_card),
            json!(1.0),
            "a Tier2ApprovalGate is a 1.0 constant: allow or refuse, nothing to read"
        );

        // A Stage 4 sign-off is the slowest decision on the board, hence 0.2.
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        for (ticket_id, commit) in [
            ("T1", "land-t1"),
            ("T2", "land-t2"),
            ("T3", "land-t3"),
            ("T4", "land-t4"),
        ] {
            h.run_ticket(ticket_id, TicketStatus::Ready, commit).await;
        }
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;
        let inbox = h.inbox().await;
        let sign_off = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;
        assert_eq!(
            quick_win_speed_of(&inbox, &sign_off),
            json!(0.2),
            "a Stage4SignOff is a 0.2 constant"
        );
    }

    /// The `quick_win_speed` of one open card in `inbox`.
    fn quick_win_speed_of(inbox: &Value, card_id: &str) -> Value {
        inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|card| card["card_id"] == json!(card_id))
            .unwrap_or_else(|| panic!("no card {card_id} in {inbox}"))["priority"]
            ["quick_win_speed"]
            .clone()
    }

    #[tokio::test]
    async fn the_inbox_lists_only_open_cards_in_strict_priority_order() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // T1 blocks both arms and the sink; its question is the oldest card.
        let t1_card = h.t1_asks(&AGENT_OPTIONS).await;
        h.run_ticket("T1", TicketStatus::Blocked, "land-t1").await;
        // T2 and T3 each block only the sink. They are created milliseconds apart, so the wait-age
        // term is the only thing separating their scores.
        h.publish(vec![
            ticket_moved("T2", TicketStatus::Ready, TicketStatus::Running),
            question("T2", &AGENT_OPTIONS),
        ])
        .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        h.publish(vec![
            ticket_moved("T3", TicketStatus::Ready, TicketStatus::Running),
            question("T3", &AGENT_OPTIONS),
        ])
        .await;

        // The two unlock directives from T1's landing are still in the outbox. Take them and retire
        // them, so the poll after the batch shows exactly what the batch enqueued.
        assert_eq!(h.polled_tickets().await.len(), 2);
        let _ = h.post_batch(Vec::new()).await;

        // A second requirement sits at its Stage 2 gate: it blocks its whole four-ticket plan.
        let mut other = sample_brief(true);
        other.brief_id = "brief-stage2-b".to_string();
        other.title = "the other requirement".to_string();
        other.project_id = h.project_id.clone();
        let gate = h.reach_spec_gate(&other).await;

        let inbox = h.inbox().await;
        let cards = inbox["cards"].as_array().expect("cards");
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

        let card_id_of = |ticket_id: &str| {
            cards
                .iter()
                .find(|card| card["ticket_id"] == ticket_id)
                .and_then(|card| card["card_id"].as_str())
                .unwrap_or_else(|| panic!("no card for {ticket_id}: {inbox}"))
                .to_string()
        };
        let order: Vec<String> = cards
            .iter()
            .map(|card| card["card_id"].as_str().expect("card id").to_string())
            .collect();
        assert_eq!(
            order,
            vec![
                gate.clone(),
                t1_card.clone(),
                card_id_of("T2"),
                card_id_of("T3"),
            ],
            "the Stage 2 gate outranks every ticket card, leverage orders the rest, and the older \
             of two otherwise identical cards wins"
        );
        assert_eq!(
            cards[1]["priority"]["downstream_blocked_count"],
            json!(3),
            "T1 blocks both arms and the sink"
        );
        assert_eq!(
            card_id_of("T3"),
            cards[3]["card_id"].as_str().expect("id"),
            "T3's card is last: same leverage, created later"
        );

        // The three agent questions are homogeneous, so they form one Quick Batch; the Tier 2 gate is
        // not batchable at all.
        let batches = inbox["batches"].as_array().expect("batches");
        assert_eq!(batches.len(), 1, "one homogeneous group: {batches:?}");
        assert_eq!(
            batches[0]["card_ids"],
            json!([t1_card, card_id_of("T2"), card_id_of("T3")]),
            "the batch lists its members in inbox order"
        );
        assert_eq!(batches[0]["kind"], "stage3_blocked_question");
        assert_eq!(
            cards[1]["batch_group_id"], batches[0]["batch_group_id"],
            "a batched card carries its group id"
        );
        assert!(
            cards[0]["batch_group_id"].is_null(),
            "a Tier 2 gate is never batched"
        );
    }

    // -- the Commander's answer reaches the ask that is waiting --------------

    #[tokio::test]
    async fn a_stage3_question_carries_the_agents_ask_and_the_reply_echoes_it() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        let card_id = h.t1_asks(&AGENT_OPTIONS).await;

        // The card names the session and the Worker's local ask id: without them the Worker cannot
        // match the `DecisionReply` to the `/ipc/v1/human/ask` that is blocked.
        let inbox = h.inbox().await;
        let card = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|card| card["card_id"] == json!(card_id))
            .expect("the question card")
            .clone();
        assert_eq!(card["answer_to"]["session_id"], "sess-T1", "{card}");
        assert_eq!(card["answer_to"]["ask_id"], "ask-T1", "{card}");
        // The ticket the ask belongs to survives the whole path — Worker IPC, the event, the card —
        // and it is what the Fleet Monitor binds the session to and the inbox scores by leverage.
        assert_eq!(
            card["ticket_id"], "T1",
            "the card names the ticket that is blocked: {card}"
        );
        assert_eq!(
            h.ticket_status("T1").await,
            "blocked",
            "an answered ask leaves the ticket Running until the card opens, then Blocked"
        );

        h.resolve_option(&card_id, AGENT_OPTIONS[0]).await;

        // Answering the question un-blocks the ticket: `Blocked -> Running` is the Hub's own edge,
        // because the session that asked simply continues and never re-announces itself.
        assert_eq!(
            h.ticket_status("T1").await,
            "running",
            "an answered escalation resumes its ticket"
        );

        let replies: Vec<AttentionResolution> = h
            .poll()
            .await
            .into_iter()
            .filter_map(|command| match command {
                HubCommand::DecisionReply(command) => Some(command.resolutions),
                _ => None,
            })
            .flatten()
            .collect();
        let resolution = replies.first().expect("one reply for the decision");
        assert_eq!(resolution.card_id, card_id);
        let identity = resolution
            .answer_to
            .as_ref()
            .expect("the reply echoes the ask identity");
        assert_eq!(identity.session_id, "sess-T1");
        assert_eq!(identity.ask_id.as_deref(), Some("ask-T1"));
    }

    /// The resumed row is a live one: the Worker's next report of the same ticket is applied
    /// (`Running -> VerifyingTicket`) instead of being dropped against the `Blocked` status the Hub
    /// would otherwise have kept for good.
    #[tokio::test]
    async fn an_answered_escalation_resumes_its_ticket_and_accepts_the_following_report() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        let card_id = h.t1_asks(&AGENT_OPTIONS).await;
        assert_eq!(h.ticket_status("T1").await, "blocked");

        h.resolve_option(&card_id, AGENT_OPTIONS[0]).await;
        assert_eq!(h.ticket_status("T1").await, "running");

        let accepted = h
            .publish(vec![ticket_moved(
                "T1",
                TicketStatus::Running,
                TicketStatus::VerifyingTicket,
            )])
            .await;
        assert_eq!(accepted.applied_seq_ids.len(), 1, "{accepted:?}");
        assert_eq!(h.ticket_status("T1").await, "verifying_ticket");

        // The whole rest of the lifecycle stays reachable from there.
        h.publish(vec![
            ticket_moved(
                "T1",
                TicketStatus::VerifyingTicket,
                TicketStatus::MergingIntegration,
            ),
            ticket_succeeded("T1", "land-t1"),
        ])
        .await;
        assert_eq!(h.ticket_status("T1").await, "succeeded");
    }

    /// An escalation answered after its agent's run ended resumes the requirement instead of stalling
    /// it: the Hub's `Blocked -> Running` edge carries a re-dispatch that replays the Commander's
    /// answer, and the fresh session reports the whole lifecycle from its own start report.
    ///
    /// This is the ordering an earlier review found broken (`docs/adr/0006-…`): a Tier 2 gate
    /// registers no waiter, so the answer reached nobody and the ticket stayed `Blocked` while the
    /// Worker moved on — and every later report of it was dropped, `TicketSucceeded` included. The
    /// Hub cannot know whether the asking session is still there, so it always re-dispatches: the
    /// duplicate is absorbed by `panel-worker`'s
    /// `a_redispatched_ticket_runs_when_its_session_ended_and_is_ignored_while_one_is_live`, and the
    /// answer the directive carries is what the replacement session's prompt starts from
    /// (`panel_worker::verify_loop::stage3_resume_prompt`).
    #[tokio::test]
    async fn an_escalation_answered_after_its_session_ended_redispatches_the_ticket() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        assert_eq!(
            h.polled_resumes().await,
            vec![("T1".to_string(), None)],
            "a first dispatch carries no answer: {HEAD_COMMIT}"
        );

        // The ticket's session comes up, a Tier 2 gate blocks it, and the run then ends: the guard
        // refuses the call and returns, so nothing is waiting when the Commander answers.
        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            tier2_ask("T1"),
        ])
        .await;
        assert_eq!(h.ticket_status("T1").await, "blocked");
        let card_id = h.open_card(&h.brief.brief_id, "tier2_approval_gate").await;

        h.resolve_option(&card_id, CARD_OPTION_TIER2_APPROVE).await;
        assert_eq!(h.ticket_status("T1").await, "running");
        // One long-poll cycle. The re-dispatch is a single in-flight directive, so both views below
        // describe what that *same* poll was handed: the Hub does not hand an in-flight command out
        // twice (`worker_gateway::deliver_pending`).
        let polled = h.poll().await;
        assert_eq!(
            Harness::dispatched(&polled),
            vec![("T1".to_string(), HEAD_COMMIT.to_string())],
            "the answered escalation re-dispatches the ticket, so a session that already ended is \
             replaced instead of leaving the row `Running` with no agent behind it"
        );

        // And the directive carries the answer: the session it starts is a *replacement* for the one
        // that asked, so it must learn the decision instead of raising the same question again
        // (`docs/adr/0006-…`, `panel_worker::verify_loop::stage3_resume_prompt`).
        let resumed = Harness::resumed(&polled);
        assert_eq!(resumed.len(), 1, "{resumed:?}");
        assert_eq!(resumed[0].0, "T1");
        let answer = resumed[0]
            .1
            .as_ref()
            .expect("the resume re-dispatches with the Commander's answer");
        assert_eq!(answer.card_id, card_id);
        assert_eq!(
            answer.chosen_option_id.as_deref(),
            Some(CARD_OPTION_TIER2_APPROVE)
        );
        assert_eq!(answer.note, "decided", "the note travels with the option");
        assert_eq!(
            answer
                .answer_to
                .as_ref()
                .map(|identity| identity.session_id.as_str()),
            Some("sess-T1"),
            "the answer keeps the identity of the ask it answers"
        );

        // The resumed session reports the whole lifecycle. Its own `Ready -> Running` start report is
        // a no-op replay against the row the Hub already resumed — applied and retired, not retried.
        let accepted = h
            .publish(vec![
                ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
                ticket_moved("T1", TicketStatus::Running, TicketStatus::VerifyingTicket),
                ticket_moved(
                    "T1",
                    TicketStatus::VerifyingTicket,
                    TicketStatus::MergingIntegration,
                ),
            ])
            .await;
        assert_eq!(
            accepted.applied_seq_ids.len(),
            3,
            "every report of the resumed session lands: {accepted:?}"
        );
        assert_eq!(h.ticket_status("T1").await, "merging_integration");

        h.publish(vec![ticket_succeeded("T1", "land-t1")]).await;
        assert_eq!(h.ticket_status("T1").await, "succeeded");
        assert_eq!(
            h.polled_tickets().await,
            vec![
                ("T2".to_string(), "land-t1".to_string()),
                ("T3".to_string(), "land-t1".to_string()),
            ],
            "the resumed ticket lands and the diamond unlocks: the requirement is not stalled"
        );
    }

    /// A success report from a session the Hub has already left behind is coalesced through the edges
    /// the Worker actually walked, not refused: refusing kept the applied-event ledger row for ever
    /// (`docs/adr/0001-…`), so dependents never unlocked and Stage 4 was refused for the requirement.
    #[tokio::test]
    async fn a_late_success_from_an_abandoned_session_lands_instead_of_poisoning_the_ledger() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            tier2_ask("T1"),
        ])
        .await;
        assert_eq!(h.ticket_status("T1").await, "blocked");
        let card_id = h.open_card(&h.brief.brief_id, "tier2_approval_gate").await;

        // The abandoned session's tail arrives against a row that has left `Running`: phase A, then
        // phase B, then the landing — the first two are dropped against `Blocked`, and the landing
        // has no `MergingIntegration -> Succeeded` row to land on.
        let accepted = h
            .publish(vec![
                ticket_moved("T1", TicketStatus::Running, TicketStatus::VerifyingTicket),
                ticket_moved(
                    "T1",
                    TicketStatus::VerifyingTicket,
                    TicketStatus::MergingIntegration,
                ),
                ticket_succeeded("T1", "land-t1"),
            ])
            .await;
        assert_eq!(
            accepted.applied_seq_ids.len(),
            3,
            "the late reports are applied and retired rather than retried for ever: {accepted:?}"
        );
        assert_eq!(
            h.ticket_status("T1").await,
            "succeeded",
            "the report that the ticket landed is honoured through the legal edges"
        );
        assert_eq!(
            h.polled_tickets().await,
            vec![
                ("T2".to_string(), "land-t1".to_string()),
                ("T3".to_string(), "land-t1".to_string()),
            ],
            "a landed ticket still unlocks its dependents"
        );

        // The card the escalation opened outlives the ticket by design: there is nothing left to
        // resume, so answering it resolves the card and dispatches nothing. (The empty batch is the
        // Worker acking the two unlocks above, so the next poll shows only something new.)
        let _ = h.post_batch(Vec::new()).await;
        h.resolve_option(&card_id, CARD_OPTION_TIER2_APPROVE).await;
        assert!(
            h.polled_tickets().await.is_empty(),
            "a card whose ticket already landed resumes nothing"
        );

        // Nothing above is left owed to the applied-event ledger: the abandoned session's tail was
        // applied (or coalesced) instead of being refused and retried for ever.
        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([]),
            "every ingested report has an effect: {directive}"
        );

        // The coalescing is confined to the two rows a Hub resume leaves behind: a success report for
        // a ticket that never ran is still a stage-machine violation, and it stays owed rather than
        // landing.
        h.publish(vec![ticket_succeeded("T4", "land-t4")]).await;
        assert_eq!(h.ticket_status("T4").await, "pending");
        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([h.seq.get()]),
            "a `Pending` ticket cannot be reported as landed: {directive}"
        );
    }

    /// A landing that arrives while the row is `VerifyingTicket` is coalesced, not refused for ever:
    /// the Worker only emits `TicketSucceeded` after Phase A *and* Phase B passed
    /// (`panel_worker::verify_loop::drive_ticket`), so a report that overtakes the row's own
    /// `VerifyingTicket → MergingIntegration` hop still means "this ticket landed". Refusing it kept
    /// the applied-event ledger row owed: dependents never unlocked and Stage 4 stayed refused.
    #[tokio::test]
    async fn a_late_success_while_verifying_ticket_lands_instead_of_being_refused() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            ticket_moved("T1", TicketStatus::Running, TicketStatus::VerifyingTicket),
        ])
        .await;
        assert_eq!(h.ticket_status("T1").await, "verifying_ticket");

        let accepted = h.publish(vec![ticket_succeeded("T1", "land-t1")]).await;
        assert_eq!(
            accepted.applied_seq_ids.len(),
            1,
            "the landing is applied and retired rather than owed for ever: {accepted:?}"
        );
        assert_eq!(
            h.ticket_status("T1").await,
            "succeeded",
            "a ticket that passed both phases is not `Pending`, `Ready` or `Failed`: it landed"
        );
        assert_eq!(
            h.polled_tickets().await,
            vec![
                ("T2".to_string(), "land-t1".to_string()),
                ("T3".to_string(), "land-t1".to_string()),
            ],
            "the landing still unlocks the diamond"
        );

        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([]),
            "nothing is left owed to the applied-event ledger: {directive}"
        );
    }

    /// A Tier 2 gate blocks a tool call rather than a registered ask, so its card names the session
    /// only — the Worker then answers that session's oldest open ask.
    #[tokio::test]
    async fn a_tier2_card_names_its_session_without_an_ask_id() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            WorkerEvent::Tier2ApprovalRequested(Tier2ApprovalRequestedEvent {
                brief_id: None,
                gate_id: None,
                session_id: "sess-T1".to_string(),
                ticket_id: "T1".to_string(),
                tool_name: "bash".to_string(),
                target: "git push origin main".to_string(),
                reason: "Tier 2 high-risk command".to_string(),
            }),
        ])
        .await;

        let inbox = h.inbox().await;
        let card = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|card| card["kind"] == json!("tier2_approval_gate"))
            .expect("the Tier 2 card")
            .clone();
        assert_eq!(card["answer_to"]["session_id"], "sess-T1", "{card}");
        assert!(
            card["answer_to"]["ask_id"].is_null(),
            "a Tier 2 gate registers no ask id: {card}"
        );
    }

    /// The Commander's Tier 2 approval is executable. The card carries the operation it gates, the
    /// resolution echoes it **only** because the Commander allowed it, and that resolution reaches the
    /// Worker on the Escalation Resume — the card's only delivery path, because it has no ask to reply
    /// to (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
    #[tokio::test]
    async fn a_tier2_approval_resumes_the_ticket_with_the_operation_it_allowed() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            tier2_ask("T1"),
        ])
        .await;
        let card_id = h.open_card(&h.brief.brief_id, "tier2_approval_gate").await;

        let inbox = h.inbox().await;
        let card = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|card| card["card_id"] == json!(card_id))
            .expect("the Tier 2 card")
            .clone();
        assert_eq!(
            card["tier2_approval"],
            json!({
                "ticket_id": "T1",
                "tool_name": "bash",
                "target": "git push origin main",
            }),
            "the card records the operation it gates: {card}"
        );

        h.resolve_option(&card_id, CARD_OPTION_TIER2_APPROVE).await;
        let commands = h.poll().await;
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, HubCommand::DecisionReply(_))),
            "a Tier 2 card has no ask waiter, so a `DecisionReply` naming its session would be \
             delivered to an unrelated open ask: {commands:?}"
        );
        let resumed = Harness::resumed(&commands);
        assert_eq!(resumed.len(), 1, "{resumed:?}");
        let answer = resumed[0]
            .1
            .as_ref()
            .expect("the resume carries the Commander's answer");
        assert_eq!(
            answer.tier2_approval,
            Some(Tier2ApprovalTarget {
                brief_id: None,
                ticket_id: "T1".to_string(),
                tool_name: "bash".to_string(),
                target: "git push origin main".to_string(),
            }),
            "the allowed operation travels with the answer, so the resumed session can run it"
        );
    }

    /// A refusal grants nothing: the ticket still resumes (the agent works around the command), but
    /// the answer carries no approved operation, so the Worker keeps gating that command.
    #[tokio::test]
    async fn a_tier2_refusal_resumes_the_ticket_carrying_no_approved_operation() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![
            ticket_moved("T1", TicketStatus::Ready, TicketStatus::Running),
            tier2_ask("T1"),
        ])
        .await;
        let card_id = h.open_card(&h.brief.brief_id, "tier2_approval_gate").await;

        h.resolve_option(&card_id, CARD_OPTION_TIER2_DENY).await;
        let resumed = h.polled_resumes().await;
        assert_eq!(
            resumed.len(),
            1,
            "the refusal still un-blocks the ticket: {resumed:?}"
        );
        let answer = resumed[0]
            .1
            .as_ref()
            .expect("the resume carries the Commander's answer");
        assert_eq!(
            answer.chosen_option_id.as_deref(),
            Some(CARD_OPTION_TIER2_DENY)
        );
        assert_eq!(
            answer.tier2_approval, None,
            "a decision that said no must not make the operation executable"
        );
    }

    // -- criterion 5: Quick Batch resolution -------------------------------

    #[tokio::test]
    async fn a_quick_batch_resolves_every_selected_card_and_replies_to_the_worker() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // A single decision first: one card, one reply.
        let t1_card = h.t1_asks(&AGENT_OPTIONS).await;
        h.resolve_option(&t1_card, AGENT_OPTIONS[0]).await;
        let first_replies: Vec<Vec<AttentionResolution>> = h
            .poll()
            .await
            .into_iter()
            .filter_map(|command| match command {
                HubCommand::DecisionReply(command) => Some(command.resolutions),
                _ => None,
            })
            .collect();
        assert_eq!(first_replies.len(), 1, "one reply for one decision");
        assert_eq!(first_replies[0][0].card_id, t1_card);
        h.run_ticket("T1", TicketStatus::Blocked, "land-t1").await;

        // Two more of the same shape: they are one Quick Batch.
        h.publish(vec![
            ticket_moved("T2", TicketStatus::Ready, TicketStatus::Running),
            question("T2", &AGENT_OPTIONS),
        ])
        .await;
        h.publish(vec![
            ticket_moved("T3", TicketStatus::Ready, TicketStatus::Running),
            question("T3", &AGENT_OPTIONS),
        ])
        .await;

        // The two unlock directives from T1's landing are still in the outbox. Take them and retire
        // them, so the poll after the batch shows exactly what the batch enqueued.
        assert_eq!(h.polled_tickets().await.len(), 2);
        let _ = h.post_batch(Vec::new()).await;

        let inbox = h.inbox().await;
        let batch = inbox["batches"]
            .as_array()
            .expect("batches")
            .first()
            .expect("the two open questions form one batch")
            .clone();
        let batch_group_id = batch["batch_group_id"]
            .as_str()
            .expect("group id")
            .to_string();
        let members: Vec<String> = batch["card_ids"]
            .as_array()
            .expect("ids")
            .iter()
            .filter_map(|id| id.as_str().map(str::to_string))
            .collect();
        assert_eq!(members.len(), 2, "two homogeneous cards: {batch}");
        let excluded = members[1].clone();
        let ticket_of: Vec<(String, String)> = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .filter_map(|card| {
                Some((
                    card["card_id"].as_str()?.to_string(),
                    card["ticket_id"].as_str()?.to_string(),
                ))
            })
            .collect();
        let answered_ticket = ticket_of
            .iter()
            .find(|(card_id, _)| *card_id == members[0])
            .map(|(_, ticket_id)| ticket_id.clone())
            .expect("the answered card names its ticket");
        let excluded_ticket = ticket_of
            .iter()
            .find(|(card_id, _)| *card_id == excluded)
            .map(|(_, ticket_id)| ticket_id.clone())
            .expect("the excluded card names its ticket");

        // The Commander deselects the last card and confirms the rest in one click.
        let (status, body) = h
            .post_json(
                "/api/v1/attention-inbox/batch-resolve",
                &json!({
                    "batch_group_id": batch_group_id,
                    "chosen_option_id": AGENT_OPTIONS[0],
                    "exclude_card_ids": [excluded],
                    "note": "quick batch",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["resolved_card_ids"],
            json!([members[0]]),
            "the selected card, and only it"
        );
        assert_eq!(body["excluded_card_ids"], json!([excluded]));

        // One `DecisionReply` per resolved card arrives on the Worker's next poll, and the answered
        // member's ticket is re-dispatched with the same answer the reply carries.
        let commands = h.poll().await;
        let replies: Vec<Vec<AttentionResolution>> = commands
            .iter()
            .filter_map(|command| match command {
                HubCommand::DecisionReply(command) => Some(command.resolutions.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(replies.len(), 1, "one reply per selected card: {replies:?}");
        let resumed = Harness::resumed(&commands);
        assert_eq!(
            resumed.len(),
            1,
            "the batch carries the `Blocked -> Running` resume of the one card it answered, and \
             nothing for the card it left alone: {resumed:?}"
        );
        assert_eq!(resumed[0].0, answered_ticket);
        let answer = resumed[0]
            .1
            .as_ref()
            .expect("the batched resume re-dispatches with the Commander's answer");
        assert_eq!(answer.chosen_option_id.as_deref(), Some(AGENT_OPTIONS[0]));
        assert_eq!(
            answer.note, "quick batch",
            "the batch note is the answer the fresh session starts from"
        );
        let answered: Vec<&str> = replies
            .iter()
            .flatten()
            .map(|resolution| resolution.card_id.as_str())
            .collect();
        assert_eq!(answered, vec![members[0].as_str()]);
        for resolution in replies.iter().flatten() {
            assert_eq!(
                resolution.chosen_option_id.as_deref(),
                Some(AGENT_OPTIONS[0])
            );
            assert_eq!(resolution.resolved_by, USERNAME);
        }

        // The deselected card is still in the inbox; the two decided ones are gone.
        let remaining: Vec<String> = h.inbox().await["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .filter_map(|card| card["card_id"].as_str().map(str::to_string))
            .collect();
        assert!(
            remaining.contains(&excluded),
            "a deselected card stays open"
        );
        assert!(!remaining.contains(&members[0]));
        assert!(!remaining.contains(&t1_card));

        // A batched question un-blocks its ticket exactly like a single one: the batch is one write
        // that carries the `Blocked -> Running` resume of every card it resolved, and nothing for
        // the card it left alone.
        assert_eq!(
            h.ticket_status(&answered_ticket).await,
            "running",
            "the answered member's ticket resumes"
        );
        assert_eq!(
            h.ticket_status(&excluded_ticket).await,
            "blocked",
            "the deselected member's ticket stays blocked: its decision was not taken"
        );
    }

    #[tokio::test]
    async fn an_unknown_batch_and_an_unknown_option_are_refused() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        let card_id = h.t1_asks(&AGENT_OPTIONS).await;

        let (status, body) = h
            .post_json(
                "/api/v1/attention-inbox/batch-resolve",
                &json!({ "batch_group_id": "batch_nope", "chosen_option_id": "yes" }),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = h
            .resolve(&card_id, json!({ "chosen_option_id": "maybe" }))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            !h.inbox().await["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .all(|card| card["card_id"] != json!(card_id)),
            "a refused option leaves the card open"
        );
    }

    // -- criterion 5, the membership rule ----------------------------------

    /// A `DegradedRecovery` card: `Tier 1`, binary, and owned by the Stage 2 engine.
    fn degraded_card(card_id: &str, round: u32) -> AttentionCard {
        AttentionCard {
            card_id: card_id.to_string(),
            answer_to: None,
            tier2_approval: None,
            project_id: "project-1".to_string(),
            brief_id: "brief-1".to_string(),
            proposal_round: Some(round),
            ticket_id: None,
            kind: AttentionKind::DegradedRecovery,
            tier: AttentionTier::TierOne,
            status: AttentionStatus::Open,
            title: card_id.to_string(),
            question: "retry solution-mcp?".to_string(),
            options: vec![
                AttentionOption {
                    option_id: crate::workflow_engine::CARD_OPTION_RETRY_MCP.to_string(),
                    label: "Retry MCP".to_string(),
                    description: String::new(),
                },
                AttentionOption {
                    option_id: crate::workflow_engine::CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL
                        .to_string(),
                    label: "Degrade".to_string(),
                    description: String::new(),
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
            created_at_ms: 1,
            resolved_at_ms: None,
        }
    }

    /// A Stage 2 decision advances a round, so two of them are never one Quick Batch click.
    #[test]
    fn engine_owned_decisions_are_never_grouped_into_a_quick_batch() {
        let cards = vec![
            degraded_card("degraded-a", 1),
            degraded_card("degraded-b", 1),
        ];

        let ungrouped = AttentionRanker::default()
            .with_batch_filter(is_batchable)
            .rank(cards.clone(), &BTreeMap::new(), 0);
        assert!(
            ungrouped.batches.is_empty(),
            "a batch resolves in one transaction, so an option that advances the round is excluded"
        );

        let reply_only = AttentionRanker::default().rank(cards, &BTreeMap::new(), 0);
        assert_eq!(
            reply_only.batches.len(),
            1,
            "the same two cards would batch if their options were plain answers"
        );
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
        let mut stream = response.into_body();

        // A card appears and a brief changes sub-state (Stage 2), then an agent reports telemetry.
        h.freeze(&h.brief).await;
        h.publish(vec![WorkerEvent::Stage2ExploreCompleted(
            Stage2ExploreCompletedEvent {
                brief_id: h.brief.brief_id.clone(),
                proposal_round: 1,
                repo_facts: sample_repo_facts(),
                worker_proposal: sample_worker_proposal(),
            },
        )])
        .await;
        let mut report = sample_report(true, 1);
        report.brief_id = h.brief.brief_id.clone();
        report.project_id = h.brief.project_id.clone();
        h.publish(vec![WorkerEvent::Stage2CompareCompleted(
            Stage2CompareCompletedEvent {
                brief_id: h.brief.brief_id.clone(),
                proposal_round: 1,
                report,
            },
        )])
        .await;
        h.publish(vec![WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
            cwd: None,
            session_id: "sess-t1".to_string(),
            managed: true,
            state: AgentRunState::Running,
            active_tool: Some("edit".to_string()),
            reported_at_ms: 1_732_000_500_000,
        })])
        .await;

        // Approving closes a card, advances the project and dispatches a ticket.
        let gate = h.open_card(&h.brief.brief_id, "stage2_spec_gate").await;
        let (status, body) = h
            .resolve(
                &gate,
                json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Sending a spec back for another round supersedes its gate card.
        let mut other = sample_brief(true);
        other.brief_id = "brief-stage2-b".to_string();
        other.project_id = h.project_id.clone();
        let other_gate = h.reach_spec_gate(&other).await;
        let (status, body) = h
            .resolve(
                &other_gate,
                json!({
                    "chosen_option_id": crate::workflow_engine::CARD_OPTION_REJECT_AND_RE_EXPLORE,
                    "note": "round 1 missed the seam",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let wanted = [
            "attention_card_created",
            "attention_card_resolved",
            "attention_card_superseded",
            "stage2_substate_changed",
            "ticket_status_changed",
            "project_stage_changed",
            "agent_telemetry",
        ];
        let frames = collect_frames(&mut stream, &wanted).await;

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
        assert_eq!(superseded.1["data"]["card_id"], json!(other_gate));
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

    // -- Stage 1: the console's entry points ---------------------------------

    /// `POST /api/v1/projects` … `GET /api/v1/briefs/{brief_id}`: the whole Stage 1 / Stage 2 read
    /// surface `panel-web` needs, driven only through the router.
    #[tokio::test]
    async fn the_stage1_surface_binds_a_project_freezes_a_brief_and_reads_it_back() {
        let h = harness().await;
        let project_id = h.bind_project("panel-web").await;

        let (status, projects) = h.get_json("/api/v1/projects").await;
        assert_eq!(status, StatusCode::OK);
        let listed = projects
            .as_array()
            .expect("projects")
            .iter()
            .find(|project| project["project_id"] == json!(project_id))
            .unwrap_or_else(|| panic!("the new project is listed: {projects}"))
            .clone();
        assert_eq!(listed["name"], json!("panel-web"));
        assert_eq!(listed["worker_id"], json!(h.worker_id));
        assert_eq!(listed["current_stage"], json!("discuss"));
        assert!(
            listed["baseline_facts"].is_null(),
            "a repository with no uploaded baseline carries none: {listed}"
        );

        let (status, detail) = h.get_json(&format!("/api/v1/projects/{project_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["project"]["project_id"], json!(project_id));
        assert_eq!(detail["briefs"], json!([]), "no brief is frozen yet");

        // Freeze a brief against it; Stage 2 opens in `WorkerExploring` and round 1 is dispatched.
        let mut brief = sample_brief(true);
        brief.brief_id = "brief-stage1".to_string();
        brief.project_id = project_id.clone();
        h.freeze(&brief).await;

        let (status, briefs) = h
            .get_json(&format!("/api/v1/projects/{project_id}/briefs"))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(briefs.as_array().expect("briefs").len(), 1, "{briefs}");
        assert_eq!(briefs[0]["brief_id"], json!("brief-stage1"));

        let (status, brief) = h.get_json("/api/v1/briefs/brief-stage1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(brief["brief"]["stage2_substate"], json!("worker_exploring"));
        assert_eq!(brief["round"]["round"], json!(1));
        assert_eq!(brief["round"]["head_commit_sha"], json!(HEAD_COMMIT));
        assert_eq!(brief["round"]["has_worker_proposal"], json!(false));
        assert!(brief["round"]["comparison_report"].is_null());
        assert_eq!(brief["tickets"], json!([]), "nothing is frozen yet");
        assert_eq!(brief["open_cards"], json!([]));

        // Freezing advanced the project one Stage 1 step, which the project read model exposes.
        let (status, detail) = h.get_json(&format!("/api/v1/projects/{project_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["project"]["current_stage"], json!("specify"));
    }

    /// The apply ledger closes the ack-before-apply window: an event the Hub acknowledged while it
    /// could not apply it is replayed until its effect lands, and the reconcile directive reports
    /// both the Hub's `last_ack_seq_id` and what it still owes.
    #[tokio::test]
    async fn an_acked_event_whose_effect_failed_is_replayed_until_it_lands() {
        let h = harness().await;
        let project_id = h.bind_project("panel-replay").await;

        // Stage 2.1's completion for a brief nobody has frozen: the ingest transaction commits the
        // ack, but the engine cannot apply it (`UnknownBrief`).
        let accepted = h
            .publish(vec![WorkerEvent::Stage2ExploreCompleted(
                Stage2ExploreCompletedEvent {
                    brief_id: "brief-late".to_string(),
                    proposal_round: 1,
                    repo_facts: sample_repo_facts(),
                    worker_proposal: sample_worker_proposal(),
                },
            )])
            .await;
        assert_eq!(
            accepted.applied_seq_ids,
            vec![1],
            "the batch is ingested and acknowledged"
        );

        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            directive["last_ack_seq_id"],
            json!(1),
            "the Hub's ingestion position has moved past the event"
        );
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([1]),
            "and it is still owed a state-machine effect: {directive}"
        );

        // Now the brief exists, so the owed effect is applicable.
        let mut brief = sample_brief(true);
        brief.brief_id = "brief-late".to_string();
        brief.project_id = project_id.clone();
        h.freeze(&brief).await;

        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([]),
            "the replay applied the owed event: {directive}"
        );

        // The effect is visible on the wire: fast-track Stage 2.1 answers with the comparison.
        let commands = h.poll().await;
        assert!(
            commands.iter().any(|command| matches!(
                command,
                HubCommand::DispatchCompare(command)
                    if command.brief.brief_id == "brief-late" && command.proposal_round == 1
            )),
            "the replayed explore-completed event dispatched Stage 2.3: {commands:?}"
        );

        let (status, brief_view) = h.get_json("/api/v1/briefs/brief-late").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            brief_view["round"]["has_worker_proposal"],
            json!(true),
            "the replayed event recorded the round's artifacts: {brief_view}"
        );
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
