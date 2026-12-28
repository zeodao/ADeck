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

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use panel_protocol::domain::{
    AcceptanceBundle, AgentRuntimeKind, AttentionCard, AttentionKind, AttentionOption,
    AttentionPriorityFactors, AttentionResolution, AttentionResolutionKind, AttentionStatus,
    AttentionTier, ComparisonReport, DomainDocDraft, HumanAskIdentity, ImplementFlowLedgerSnapshot,
    ImplementFlowRunState, QuestionAnswer, RepoBaselineFacts, RequirementBrief, SpecQueryRequest,
    SpecQueryResult, TicketDAGDraft, TicketSpec,
};
use panel_protocol::state::{AgentRunState, Stage2SubState, TicketStatus, WorkflowStage};
use panel_protocol::wire::{
    AbortSessionCommand, AcceptanceFinalizeFailedEvent, AcceptanceFinalizedEvent,
    AgentHeartbeatEvent, ArchiveBriefCommand, CancelBriefCommand, DecisionReplyCommand,
    DispatchImplementFlowCommand, FinalizeAcceptanceCommand, FinalizeAcceptanceMode, HubCommand,
    HumanDecisionRequestedEvent, ImplementFlowCompletedEvent, ImplementFlowFailedEvent,
    ImplementFlowLedgerUpdatedEvent, InjectFeedbackCommand, PreFlightDirtyTreeEvent,
    PrepareImplementFlowBranchCommand, ReconcileIntegrationCommand,
    ResolveConflictWithAgentCommand, RetryWorktreeCleanupCommand, ReworkStage4Command,
    RunSpecQueryCommand, ScanBaselineCommand, SessionEndedEvent, SpecQueryAnsweredEvent,
    UnmanagedInteractiveIdleReportedEvent, UnmanagedLongToolDetectedEvent,
    UnmanagedNotificationRequestedEvent, UnmanagedToolCompletedEvent,
    UnmanagedUnexpectedStopDetectedEvent, WorkerEvent, WorkerEventEnvelope,
    WorktreeCleanupFailedEvent, WslMountWarningEvent,
};
pub use panel_protocol::{
    worktree_cleanup_failed_options, CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG,
    CARD_OPTION_ACK_UNEXPECTED_STOP, CARD_OPTION_ACK_WORKER_OFFLINE, CARD_OPTION_CANCEL_BRIEF,
    CARD_OPTION_CONFLICT_RESOLVED_RETRY, CARD_OPTION_CUSTOM_DECISION, CARD_OPTION_DISMISS_NOTICE,
    CARD_OPTION_DISMISS_WORKTREE_CLEANUP, CARD_OPTION_PREFLIGHT_COMMIT_ALL,
    CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP,
    CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS, CARD_OPTION_REPLY_UNMANAGED_PI,
    CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT, CARD_OPTION_RETRY_WORKTREE_CLEANUP,
    CARD_OPTION_SNOOZE_LONG_TOOL, CARD_OPTION_STAGE3_COLD_RESUME,
    CARD_OPTION_STAGE4_REJECT_AND_REWORK, CARD_OPTION_TIER2_APPROVE, CARD_OPTION_TIER2_DENY,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use crate::attention_ranker::{AttentionInbox, AttentionRanker, QuickBatch, TicketGraph};
use crate::auth::WebSession;
use crate::db::{
    AgentSessionRow, AgentSessionUpsert, BriefRow, Db, DbError, EnterAcceptStage, Stage2Freeze,
    Stage2RoundRow, TicketTransition, WorktreeCleanupTargets,
};
use crate::mcp_client::McpJobTicket;
use crate::worker_gateway::WorkerGateway;
use crate::workflow_engine::{
    Stage2Decision, Stage2Step, WorkflowEngine, CARD_OPTION_APPROVE_AND_FREEZE,
};
use crate::{now_ms, random_hex, AppState, HubError};

/// The sanitizer's `<REPO_ROOT>` placeholder (panel-protocol/worker convention); the Hub
/// re-renders sanitized repo-relative paths with it, e.g. the ticket-03 conflict file list.
const REPO_ROOT_PLACEHOLDER: &str = "<REPO_ROOT>";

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
    /// A decision request left the inbox because its round or session was superseded.
    AttentionCardSuperseded {
        /// The card that was retired.
        card_id: String,
        /// The requirement it belonged to (`None` for brief-less unmanaged cards).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        brief_id: Option<String>,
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
        /// The ticket's persisted Phase A/B self-repair count, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_count: Option<u32>,
    },
    /// A project or brief advanced to another macro stage.
    ProjectStageChanged {
        /// The project that moved.
        project_id: String,
        /// The requirement whose lifecycle drove the stage change, when brief-scoped.
        #[serde(skip_serializing_if = "Option::is_none")]
        brief_id: Option<String>,
        /// The stage it left.
        from: WorkflowStage,
        /// The stage it entered.
        to: WorkflowStage,
    },
    /// A project was manually created through the Web console.
    ProjectCreated {
        /// The created project row.
        project: ProjectResponse,
    },
    /// A Worker synchronized or rebound a project definition.
    ProjectSynced {
        /// The updated project row.
        project: ProjectResponse,
    },
    /// A project's Stage 1 repository baseline was scanned by its Worker.
    BaselineScanned {
        /// The project whose baseline updated.
        project_id: String,
        /// The sanitized baseline facts.
        facts: RepoBaselineFacts,
    },
    /// A Stage 1 `RequirementBrief` was frozen and entered Stage 2.
    BriefCreated {
        /// The newly frozen brief summary.
        brief: BriefSummary,
    },
    /// A stopped `RequirementBrief` was soft-archived and hidden from active views.
    BriefArchived {
        /// The project that owns the brief.
        project_id: String,
        /// The archived brief identifier.
        brief_id: String,
        /// When it was archived, in Unix milliseconds.
        archived_at_ms: i64,
        /// Stage 4 finalization mode (`local_merge` or `tag_archive`), when accepted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accepted_mode: Option<FinalizeAcceptanceMode>,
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
    /// A Worker reported a warning (e.g. repository on a WSL `/mnt/<drive>` 9p mount).
    WorkerWarning {
        /// The Worker that observed the warning.
        worker_id: String,
        /// The structured warning payload.
        warning: WslMountWarningEvent,
    },
    /// A read-only `SpecQuery` `pi` session answered a Commander question.
    SpecQueryAnswered {
        /// The project that owns the brief.
        project_id: String,
        /// The sanitized query result.
        result: SpecQueryResult,
    },
    /// Stage 3 `/pi-matt-implement-flow` ledger snapshot updated.
    ImplementFlowLedgerUpdated {
        /// The project that owns the brief.
        project_id: String,
        /// The latest sanitized ledger snapshot.
        snapshot: ImplementFlowLedgerSnapshot,
    },
    /// Stage 3 `/pi-matt-implement-flow` completed on `panel/<brief_id>/integration`.
    ImplementFlowCompleted {
        /// The project that owns the brief.
        project_id: String,
        /// The brief that completed Stage 3.
        brief_id: String,
        /// `panel/<brief_id>/integration`.
        integration_branch: String,
        /// Head commit SHA reached on `integration_branch`.
        head_commit_sha: String,
        /// Final ledger snapshot at completion.
        snapshot: ImplementFlowLedgerSnapshot,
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
            HubEvent::ProjectCreated { .. } => "project_created",
            HubEvent::ProjectSynced { .. } => "project_synced",
            HubEvent::BaselineScanned { .. } => "baseline_scanned",
            HubEvent::BriefCreated { .. } => "brief_created",
            HubEvent::BriefArchived { .. } => "brief_archived",
            HubEvent::AgentTelemetry { .. } => "agent_telemetry",
            HubEvent::SessionEnded { .. } => "session_ended",
            HubEvent::WorkerWarning { .. } => "worker_warning",
            HubEvent::SpecQueryAnswered { .. } => "spec_query_answered",
            HubEvent::ImplementFlowLedgerUpdated { .. } => "implement_flow_ledger_updated",
            HubEvent::ImplementFlowCompleted { .. } => "implement_flow_completed",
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
    /// The local branch Stage 3/4 targets when no override is supplied.
    pub default_target_branch: String,
    /// The commit the last baseline scan reported.
    pub baseline_commit_sha: Option<String>,
    /// The sanitized baseline facts, once a Worker has uploaded them.
    pub baseline_facts: Option<RepoBaselineFacts>,
    /// True when this is a per-Worker `AnonymousProject` (`anon:<worker_id>`).
    pub is_anonymous: bool,
}

impl From<&crate::db::ProjectRow> for ProjectResponse {
    fn from(row: &crate::db::ProjectRow) -> Self {
        Self {
            project_id: row.project_id.clone(),
            name: row.name.clone(),
            worker_id: row.worker_id.clone(),
            current_stage: row.current_stage,
            default_target_branch: row.default_target_branch.clone(),
            baseline_commit_sha: row.baseline_commit_sha.clone(),
            baseline_facts: row.baseline_facts.clone(),
            is_anonymous: row.is_anonymous,
        }
    }
}

/// `PATCH /api/v1/projects/{project_id}`: rebind a project to a live Worker.
#[derive(Debug, Clone, Deserialize)]
pub struct UpdateProjectRequest {
    /// The live Worker identifier to bind the project to.
    pub worker_id: String,
}

/// Optional query filter for `GET /api/v1/sessions`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionListQuery {
    /// Narrow to sessions belonging to a single Worker.
    #[serde(default)]
    pub worker_id: Option<String>,
}

/// One live agent session from `agent_sessions`, as `GET /api/v1/sessions` renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentSessionResponse {
    /// Session identifier (`PANEL_SESSION_ID`).
    pub session_id: String,
    /// Owning Worker identifier.
    pub worker_id: String,
    /// True for a managed `panel-worker` session, false for an unmanaged terminal run.
    pub managed: bool,
    /// Last reported run state.
    pub state: AgentRunState,
    /// Tool currently running, if any.
    pub active_tool: Option<String>,
    /// `<REPO_ROOT>`-normalized working directory, when known.
    pub cwd: Option<String>,
    /// Last heartbeat timestamp in Unix milliseconds.
    pub reported_at_ms: i64,
    /// Unmanaged runtime (`pi`, `opencode`, `antigravity`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized human-readable session label, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// Active tool start timestamp in Unix milliseconds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_started_at_ms: Option<i64>,
}

impl From<&AgentSessionRow> for AgentSessionResponse {
    fn from(row: &AgentSessionRow) -> Self {
        Self {
            session_id: row.session_id.clone(),
            worker_id: row.worker_id.clone(),
            managed: row.managed,
            state: row.state,
            active_tool: row.active_tool.clone(),
            cwd: row.cwd.clone(),
            reported_at_ms: row.reported_at_ms,
            agent_kind: row.agent_kind,
            session_label: row.session_label.clone(),
            tool_started_at_ms: row.tool_started_at_ms,
        }
    }
}

/// `GET /api/v1/sessions`: live fleet snapshot from `agent_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionListResponse {
    /// Active (non-ended) sessions, newest heartbeat first.
    pub sessions: Vec<AgentSessionResponse>,
}

/// `POST /api/v1/sessions/{session_id}/abort` request body.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AbortSessionRequest {
    /// Optional reason logged by the Worker when aborting the session.
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /api/v1/sessions/{session_id}/feedback` request body.
#[derive(Debug, Clone, Deserialize)]
pub struct InjectFeedbackRequest {
    /// Live steering feedback injected into the running managed `pi` session.
    pub message: String,
}

/// Reply for `POST /api/v1/sessions/{session_id}/abort` and `/feedback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionActionReply {
    /// The targeted session identifier.
    pub session_id: String,
    /// The Worker the directive was enqueued for.
    pub worker_id: String,
    /// The outbox command identifier enqueued for the Worker.
    pub cmd_id: String,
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
    /// The macro `WorkflowStage` this brief owns (ADR-0011).
    pub stage: WorkflowStage,
    /// When this brief was soft-archived, in Unix milliseconds (`None` while active).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<i64>,
    /// When Stage 4 `AcceptanceFinalized` completed, in Unix milliseconds (`None` while unaccepted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at_ms: Option<i64>,
    /// Stage 4 finalization mode (`local_merge` or `tag_archive`), when accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_mode: Option<FinalizeAcceptanceMode>,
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
            stage: row.stage,
            archived_at_ms: row.archived_at_ms,
            accepted_at_ms: row.accepted_at_ms,
            accepted_mode: row.accepted_mode,
        }
    }
}

/// Optional query parameters for `GET /api/v1/projects/{project_id}/briefs`.
#[derive(Debug, Default, Deserialize)]
pub struct ListBriefsQuery {
    /// Include soft-archived briefs in the returned list (defaults to `false`).
    #[serde(default)]
    pub include_archived: bool,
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
    /// 1-based `/grill-with-docs` Q&A round within `round`.
    pub grill_round: u32,
    /// Active `/grill-with-docs` questions waiting for the Commander, when in `WaitGrillAnswer`.
    pub grill_questions: Vec<panel_protocol::domain::OpenQuestion>,
    /// Accumulated exposed files, Q&A history, and notes across grill rounds.
    pub grill_ledger: Option<panel_protocol::domain::Stage2GrillLedger>,
    /// Optional `/grill-with-docs` domain doc updates (`GLOSSARY.md` + `docs/adr/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_doc_draft: Option<DomainDocDraft>,
    /// Chronological Stage 2 persistent `/grill-with-docs` conversation turns (`ADR-0020`).
    #[serde(default)]
    pub chat_turns: Vec<panel_protocol::domain::Stage2ChatTurn>,
    /// Read-only Stage 2 wrap-up snapshot (`spec.md`, `issues/*.md`, domain doc diff).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_snapshot: Option<panel_protocol::domain::Stage2SpecSnapshot>,
}

/// Lifecycle outcome of one Stage 2 proposal round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundOutcome {
    /// The brief's current active round, still in progress.
    InFlight,
    /// The active round whose specification was frozen into Stage 3+.
    Frozen,
    /// A historical round replaced by a newer round (`round < active_round`).
    Superseded,
    /// The active round of a brief that was cancelled before `SpecFrozen`.
    Cancelled,
}

/// Summary row for one Stage 2 proposal round (`GET /api/v1/briefs/{brief_id}/rounds`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoundSummary {
    /// The 1-based round number.
    pub round: u32,
    /// The commit the exploration ran at, if recorded.
    pub head_commit_sha: Option<String>,
    /// 1-based `/grill-with-docs` Q&A round within `round`.
    pub grill_rounds: u32,
    /// Number of Q&A entries recorded in `grill_ledger.qa_history`.
    pub qa_count: u32,
    /// Whether a Stage 2.3 comparison report was persisted for this round.
    pub has_comparison_report: bool,
    /// Lifecycle outcome of this round.
    pub outcome: RoundOutcome,
    /// `chosen_option_id` from the round's `Stage2SpecGate` resolution, if any.
    pub decision: Option<String>,
}

/// `GET /api/v1/briefs/{brief_id}/rounds`: all Stage 2 rounds of a brief in ascending order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoundListResponse {
    /// Rounds ordered by `round` ascending.
    pub rounds: Vec<RoundSummary>,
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

/// `POST /api/v1/projects/{project_id}/inspect`: queue a deterministic health inspection & baseline scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InspectProjectReply {
    /// The inspected project identifier.
    pub project_id: String,
    /// The bound Worker that will run the inspection.
    pub worker_id: String,
    /// Whether `HubCommand::ScanBaseline` was enqueued.
    pub queued: bool,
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
    /// Latest Stage 3 `/pi-matt-implement-flow` ledger snapshot, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implement_flow_ledger: Option<ImplementFlowLedgerSnapshot>,
    /// Persisted read-only `SpecQuery` Q&A history for this brief, oldest first.
    #[serde(default)]
    pub spec_queries: Vec<SpecQueryResult>,
}

/// `POST /api/v1/briefs/{brief_id}/spec-query`: run a fresh read-only `pi` session over
/// `.scratch/<brief_id>/`, `GLOSSARY.md`, and `docs/adr/`.
#[derive(Debug, Clone, Deserialize)]
pub struct PostSpecQueryRequest {
    /// Optional 1-based Stage 2 round for UI correlation.
    #[serde(default)]
    pub proposal_round: Option<u32>,
    /// Commander's question or prompt.
    pub question: String,
}

/// What `POST /api/v1/briefs/{brief_id}/spec-query` returns once the command is enqueued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpecQueryAcceptedReply {
    /// Stable query identifier echoed in `SpecQueryAnswered`.
    pub query_id: String,
    /// The brief queried.
    pub brief_id: String,
    /// Enqueued outbox command identifier.
    pub cmd_id: String,
}

/// What [`ImplementFlowScheduler::record_resolutions`] did with one Commander gesture.
struct RecordedResolutions {
    /// How many of the gesture's cards were still open and are now resolved.
    resolved: u64,
    /// Cold-resume `DispatchImplementFlow` directives enqueued for resolved `Stage3BlockedQuestion` cards.
    frames: Vec<HubEvent>,
}

/// The Stage 3 `/pi-matt-implement-flow` scheduler and the Stage 4 acceptance pipeline.
///
/// Holds the Hub's [`Db`] and the *same* [`WorkerGateway`] the long poll answers from, so
/// `PrepareImplementFlowBranch`, `DispatchImplementFlow`, `ReworkStage4`, and `FinalizeAcceptance`
/// wake a suspended Worker long poll exactly like any other directive. Returns [`HubEvent`]s
/// instead of publishing them, so the caller decides what a state change means for the console
/// (see [`WebRuntime::apply_event`]).
#[derive(Debug, Clone)]
pub struct ImplementFlowScheduler {
    db: Db,
    gateway: Arc<WorkerGateway>,
    config: SchedulerConfig,
}

impl ImplementFlowScheduler {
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

    /// Apply the Stage 3/4 (and `SpecQueryAnswered`) side effects of one ingested Worker event.
    ///
    /// Stage 2 events are [`crate::workflow_engine`]'s and are ignored here rather than rejected,
    /// so one stream can be routed through both services.
    pub async fn apply_event(&self, event: &WorkerEvent) -> Result<Vec<HubEvent>, HubError> {
        match event {
            WorkerEvent::PreFlightDirtyTree(event) => self.on_pre_flight_dirty_tree(event).await,
            WorkerEvent::SpecQueryAnswered(event) => self.on_spec_query_answered(event).await,
            WorkerEvent::ImplementFlowLedgerUpdated(event) => {
                self.on_implement_flow_ledger_updated(event).await
            }
            WorkerEvent::ImplementFlowCompleted(event) => {
                self.on_implement_flow_completed(event).await
            }
            WorkerEvent::ImplementFlowFailed(event) => self.on_implement_flow_failed(event).await,
            WorkerEvent::HumanDecisionRequested(event) => {
                self.on_human_decision_requested(event).await
            }
            WorkerEvent::UnmanagedNotificationRequested(event) => {
                self.on_unmanaged_notification(event).await
            }
            WorkerEvent::UnmanagedInteractiveIdleReported(event) => {
                self.on_unmanaged_interactive_idle(event).await
            }
            WorkerEvent::UnmanagedLongToolDetected(event) => {
                self.on_unmanaged_long_tool(event).await
            }
            WorkerEvent::UnmanagedToolCompleted(event) => {
                self.on_unmanaged_tool_completed(event).await
            }
            WorkerEvent::UnmanagedUnexpectedStopDetected(event) => {
                self.on_unmanaged_unexpected_stop(event).await
            }
            WorkerEvent::AcceptanceBundleReady(event) => {
                self.on_acceptance_bundle(&event.bundle).await
            }
            WorkerEvent::AcceptanceFinalizeFailed(event) => {
                self.on_acceptance_finalize_failed(event).await
            }
            WorkerEvent::AcceptanceFinalized(event) => self.on_acceptance_finalized(event).await,
            WorkerEvent::WorktreeCleanupFailed(event) => {
                self.on_worktree_cleanup_failed(event).await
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
        let brief_id = card_brief_id(card)?;
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let round = card
            .proposal_round
            .ok_or_else(|| missing_artifact(brief_id, 0, "proposal_round"))?;
        let stage2_round = self
            .db
            .stage2_round(brief_id, round)
            .await?
            .ok_or_else(|| missing_artifact(brief_id, round, "stage2_rounds row"))?;

        if let Some(snapshot) = stage2_round.spec_snapshot.clone() {
            brief
                .stage2_substate
                .can_transition_to(Stage2SubState::SpecFrozen, brief.fast_track)
                .map_err(HubError::Transition)?;
            brief
                .stage
                .can_transition_to(WorkflowStage::Implement)
                .map_err(HubError::Transition)?;
            let worker_id = self.project_worker(&brief.project_id).await?;
            let target_branch = self.project_target_branch(&brief.project_id).await?;

            let frozen = self
                .db
                .freeze_stage2_spec_snapshot(
                    &brief.brief_id,
                    round,
                    resolution,
                    resolution.resolved_at_ms,
                )
                .await?;
            if !frozen {
                return Err(HubError::StaleRound {
                    brief_id: brief.brief_id.clone(),
                    round,
                    active_round: brief.active_round,
                });
            }
            let _ = self
                .db
                .transition_brief_stage(&brief.brief_id, brief.stage, WorkflowStage::Implement)
                .await?;
            self.gateway
                .enqueue_command(
                    &worker_id,
                    Some(&brief.project_id),
                    HubCommand::DispatchImplementFlow(DispatchImplementFlowCommand {
                        brief_id: brief.brief_id.clone(),
                        spec_path: snapshot.spec_path,
                        integration_branch: snapshot.integration_branch,
                        target_branch,
                        resume: None,
                    }),
                )
                .await?;
            return Ok(vec![
                HubEvent::AttentionCardResolved {
                    card_id: card.card_id.clone(),
                    card_kind: card.kind,
                    resolution: resolution.clone(),
                },
                HubEvent::ProjectStageChanged {
                    project_id: brief.project_id.clone(),
                    brief_id: Some(brief.brief_id.clone()),
                    from: brief.stage,
                    to: WorkflowStage::Implement,
                },
            ]);
        }

        let report = stage2_round
            .comparison_report
            .clone()
            .ok_or_else(|| missing_artifact(brief_id, round, "comparison_report"))?;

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

        // ADR-0011: `WorkflowStage` belongs to each `RequirementBrief` (`briefs.stage`), not
        // `projects.current_stage`, so concurrent briefs on the same project freeze independently.
        brief
            .stage
            .can_transition_to(WorkflowStage::Implement)
            .map_err(HubError::Transition)?;

        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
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
        self.db
            .transition_brief_stage(&brief.brief_id, brief.stage, WorkflowStage::Implement)
            .await?;

        let mut events = vec![
            HubEvent::AttentionCardResolved {
                card_id: card.card_id.clone(),
                card_kind: card.kind,
                resolution: resolution.clone(),
            },
            HubEvent::ProjectStageChanged {
                project_id: brief.project_id.clone(),
                brief_id: Some(brief.brief_id.clone()),
                from: brief.stage,
                to: WorkflowStage::Implement,
            },
        ];
        let worker_id = self.project_worker(&brief.project_id).await?;
        let target_branch = self.project_target_branch(&brief.project_id).await?;
        let domain_doc_draft = report
            .domain_doc_draft
            .clone()
            .or_else(|| stage2_round.domain_doc_draft.clone());
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::PrepareImplementFlowBranch(PrepareImplementFlowBranchCommand {
                    project_id: brief.project_id.clone(),
                    brief_id: brief.brief_id.clone(),
                    integration_branch,
                    target_branch,
                    execution_plan: draft,
                    resolution: None,
                    domain_doc_draft,
                    base_commit_sha: None,
                }),
            )
            .await?;
        let _ = &mut events;
        Ok(events)
    }

    // -- Stage 2 / Stage 3: SpecQuery, PreFlightDirtyTree, ImplementFlow ----

    /// Stage 2->3 pre-flight found unrelated dirty files in `repo_root` and paused.
    async fn on_pre_flight_dirty_tree(
        &self,
        event: &PreFlightDirtyTreeEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&event.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(event.brief_id.clone()))?;
        let card = preflight_dirty_tree_card(&brief, event);
        self.db.insert_attention_card(&card).await?;
        Ok(vec![HubEvent::AttentionCardCreated { card }])
    }

    /// Resolve a `PreFlightDirtyTree` card and re-dispatch `PrepareImplementFlowBranch` with
    /// the Commander's chosen resolution.
    pub async fn resolve_preflight_dirty_tree(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief_id = card_brief_id(card)?;
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let worker_id = self.project_worker(&brief.project_id).await?;
        let (execution_plan, domain_doc_draft) =
            if let Some(frozen) = self.db.frozen_spec(&brief.brief_id).await? {
                let round = card.proposal_round.unwrap_or(brief.active_round);
                let draft_docs = self
                    .db
                    .stage2_round(&brief.brief_id, round)
                    .await?
                    .and_then(|r| {
                        r.comparison_report
                            .and_then(|rep| rep.domain_doc_draft)
                            .or(r.domain_doc_draft)
                    });
                (frozen, draft_docs)
            } else {
                let round = card.proposal_round.unwrap_or(brief.active_round);
                let stage2_round = self
                    .db
                    .stage2_round(&brief.brief_id, round)
                    .await?
                    .ok_or_else(|| missing_artifact(&brief.brief_id, round, "stage2_rounds row"))?;
                let draft_docs = stage2_round
                    .comparison_report
                    .as_ref()
                    .and_then(|r| r.domain_doc_draft.clone())
                    .or(stage2_round.domain_doc_draft);
                let plan = stage2_round
                    .comparison_report
                    .map(|r| r.execution_plan)
                    .ok_or_else(|| missing_artifact(&brief.brief_id, round, "comparison_report"))?;
                (plan, draft_docs)
            };

        let target_branch = self.project_target_branch(&brief.project_id).await?;
        self.record_resolution(card, resolution).await?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::PrepareImplementFlowBranch(PrepareImplementFlowBranchCommand {
                    project_id: brief.project_id.clone(),
                    brief_id: brief.brief_id.clone(),
                    integration_branch: integration_branch(&brief.brief_id),
                    target_branch,
                    execution_plan,
                    resolution: Some(resolution.clone()),
                    domain_doc_draft,
                    base_commit_sha: None,
                }),
            )
            .await?;

        Ok(vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }])
    }

    /// Persist a `SpecQueryResult` and broadcast `HubEvent::SpecQueryAnswered`.
    async fn on_spec_query_answered(
        &self,
        event: &SpecQueryAnsweredEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&event.result.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(event.result.brief_id.clone()))?;
        if brief.project_id != event.project_id {
            return Err(HubError::BundleMismatch {
                brief_id: event.result.brief_id.clone(),
                project_id: event.project_id.clone(),
            });
        }
        self.db.upsert_spec_query_result(&event.result).await?;
        Ok(vec![HubEvent::SpecQueryAnswered {
            project_id: event.project_id.clone(),
            result: event.result.clone(),
        }])
    }

    /// Persist `ImplementFlowLedgerSnapshot` and broadcast SSE update.
    async fn on_implement_flow_ledger_updated(
        &self,
        event: &ImplementFlowLedgerUpdatedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&event.snapshot.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(event.snapshot.brief_id.clone()))?;
        if brief.project_id != event.project_id {
            return Err(HubError::BundleMismatch {
                brief_id: event.snapshot.brief_id.clone(),
                project_id: event.project_id.clone(),
            });
        }
        self.db
            .save_implement_flow_ledger(&event.snapshot.brief_id, &event.snapshot)
            .await?;
        let mut events = vec![HubEvent::ImplementFlowLedgerUpdated {
            project_id: event.project_id.clone(),
            snapshot: event.snapshot.clone(),
        }];
        // Ticket 04: a sealed ledger proves the brief's stale `stage3_cold_resume` recovery
        // cards wrong — close them in the same event sequence as the SSE update (`ADR-0002`).
        // Fallback pause cards stay open: the Stage 3 session survives the seal and may still
        // carry a live question (parent spec §2 decision 5).
        if event.snapshot.state == ImplementFlowRunState::Complete {
            events.extend(
                self.supersede_stale_stage3_recovery_cards(
                    &event.snapshot.brief_id,
                    event.snapshot.updated_at_ms,
                )
                .await,
            );
        }
        Ok(events)
    }

    /// Persist final `ImplementFlowLedgerSnapshot` on completion and broadcast SSE update.
    async fn on_implement_flow_completed(
        &self,
        event: &ImplementFlowCompletedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&event.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(event.brief_id.clone()))?;
        if brief.project_id != event.project_id {
            return Err(HubError::BundleMismatch {
                brief_id: event.brief_id.clone(),
                project_id: event.project_id.clone(),
            });
        }
        self.db
            .save_implement_flow_ledger(&event.brief_id, &event.snapshot)
            .await?;
        let mut events = vec![HubEvent::ImplementFlowCompleted {
            project_id: event.project_id.clone(),
            brief_id: event.brief_id.clone(),
            integration_branch: event.integration_branch.clone(),
            head_commit_sha: event.head_commit_sha.clone(),
            snapshot: event.snapshot.clone(),
        }];
        // Ticket 04: completion closes the brief's stale `stage3_cold_resume` recovery cards
        // in the same event sequence as the completion itself (`ADR-0002`). Fallback pause
        // cards close only at manual sign-off (parent spec §2 decision 5).
        events.extend(
            self.supersede_stale_stage3_recovery_cards(
                &event.brief_id,
                event.snapshot.updated_at_ms,
            )
            .await,
        );
        Ok(events)
    }

    /// Stage 3 `/pi-matt-implement-flow` exited or crashed unexpectedly: open a recovery
    /// `AttentionCard` offering `Cold Resume` or `CancelBrief` (`ADR-0017`).
    async fn on_implement_flow_failed(
        &self,
        event: &ImplementFlowFailedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&event.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(event.brief_id.clone()))?;
        if brief.project_id != event.project_id {
            return Err(HubError::BundleMismatch {
                brief_id: event.brief_id.clone(),
                project_id: event.project_id.clone(),
            });
        }
        self.open_stage3_recovery_card(&brief, &event.integration_branch, &event.error)
            .await
    }

    /// Reconcile discovered that an in-flight Stage 3 session disappeared after Worker crash/reboot:
    /// open a recovery `AttentionCard` (`Cold Resume` or `CancelBrief`) if the brief is still in
    /// `Implement` and has no open recovery card yet.
    pub async fn on_stage3_session_lost(&self, brief_id: &str) -> Result<Vec<HubEvent>, HubError> {
        let Some(brief) = self.db.brief(brief_id).await? else {
            return Ok(Vec::new());
        };
        if brief.stage != WorkflowStage::Implement {
            return Ok(Vec::new());
        }
        let branch = integration_branch(brief_id);
        self.open_stage3_recovery_card(
            &brief,
            &branch,
            "Worker restarted before Stage 3 completed (session no longer running)",
        )
        .await
    }

    async fn open_stage3_recovery_card(
        &self,
        brief: &BriefRow,
        integration_branch_name: &str,
        reason: &str,
    ) -> Result<Vec<HubEvent>, HubError> {
        if brief.stage == WorkflowStage::Cancelled {
            return Ok(Vec::new());
        }
        let already_open = self
            .db
            .brief_attention_cards(&brief.brief_id)
            .await?
            .into_iter()
            .any(|card| {
                card.status == AttentionStatus::Open
                    && card.kind == AttentionKind::DegradedRecovery
                    && card
                        .options
                        .iter()
                        .any(|opt| opt.option_id == CARD_OPTION_STAGE3_COLD_RESUME)
            });
        if already_open {
            return Ok(Vec::new());
        }
        let tickets = tickets_for_brief(&self.db, &brief.brief_id).await?;
        let card =
            stage3_recovery_card(brief, tickets.len() as u32, integration_branch_name, reason);
        self.db.insert_attention_card(&card).await?;
        Ok(vec![HubEvent::AttentionCardCreated { card }])
    }

    /// Resolve a Stage 3 recovery card via `CARD_OPTION_STAGE3_COLD_RESUME`.
    pub async fn cold_resume_stage3(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief_id = card_brief_id(card)?;
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        if brief.stage != WorkflowStage::Implement {
            // Ticket 05: the brief already left `Implement` (manual sign-off, completion, or
            // cancel), so this recovery card is stale: supersede it and report success instead
            // of a permanent `InvalidRequest` that would leave the Commander stuck with an
            // un-clickable card. `resolve_card` emits the `AttentionCardSuperseded` frame from
            // its before/after diff, so this branch returns no events of its own.
            let superseded = self
                .db
                .supersede_open_attention_card(&card.card_id, resolution.resolved_at_ms)
                .await?;
            if !superseded {
                eprintln!(
                    "panel-hub: cold resume for brief `{}`: card `{}` was already closed",
                    brief.brief_id, card.card_id
                );
            }
            return Ok(Vec::new());
        }
        let worker_id = self.project_worker(&brief.project_id).await?;
        let target_branch = self.project_target_branch(&brief.project_id).await?;
        let (resolved, _) = self
            .db
            .resolve_attention_cards_resuming_tickets(
                std::slice::from_ref(resolution),
                resolution.resolved_at_ms,
                &[],
            )
            .await?;
        if resolved == 0 {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(card.status),
            });
        }
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::DispatchImplementFlow(DispatchImplementFlowCommand {
                    brief_id: brief.brief_id.clone(),
                    spec_path: format!(".scratch/{}/spec.md", brief.brief_id),
                    integration_branch: integration_branch(&brief.brief_id),
                    target_branch,
                    resume: Some(resolution.clone()),
                }),
            )
            .await?;
        Ok(vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }])
    }

    /// Resolve `project_id` for an unmanaged session event, provisioning `AnonymousProject` if needed.
    async fn resolve_unmanaged_project_id(
        &self,
        explicit_project_id: Option<&str>,
        session_id: &str,
    ) -> Result<String, HubError> {
        if let Some(pid) = explicit_project_id.filter(|p| !p.is_empty()) {
            if let Some(worker_id) = pid.strip_prefix("anon:") {
                self.db.ensure_anonymous_project(worker_id).await?;
                return Ok(pid.to_string());
            }
            if self.db.project(pid).await?.is_some() {
                return Ok(pid.to_string());
            }
        }
        if let Some(session) = self.db.agent_session(session_id).await? {
            return Ok(self.db.ensure_anonymous_project(&session.worker_id).await?);
        }
        Ok(self.db.ensure_anonymous_project("worker-local").await?)
    }

    /// A Stage 3 or unmanaged agent asked the Commander a structured question.
    async fn on_human_decision_requested(
        &self,
        event: &HumanDecisionRequestedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief_id = match event.brief_id.as_deref() {
            Some(id) if !id.is_empty() => Some(id.to_string()),
            _ if !event.ticket_id.is_empty() => self
                .db
                .tickets_by_id(&event.ticket_id)
                .await?
                .into_iter()
                .next()
                .map(|row| row.brief_id),
            _ => None,
        };

        let Some(brief_id) = brief_id else {
            let project_id = self
                .resolve_unmanaged_project_id(event.project_id.as_deref(), &event.session_id)
                .await?;
            let options: Vec<AttentionOption> = event
                .options
                .iter()
                .map(|option| AttentionOption {
                    option_id: option.clone(),
                    label: option.clone(),
                    description: format!("Answer `{option}` and let the session continue."),
                })
                .collect();
            if options.is_empty() {
                return Ok(Vec::new());
            }
            let card = unmanaged_human_question_card(&project_id, event, options);
            self.db.insert_attention_card(&card).await?;
            return Ok(vec![HubEvent::AttentionCardCreated { card }]);
        };

        let brief = self
            .db
            .brief(&brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.clone()))?;

        let options: Vec<AttentionOption> = if event.options.is_empty() {
            vec![AttentionOption {
                option_id: "continue".to_string(),
                label: "Acknowledge & Resume".to_string(),
                description: "Send your response and resume /pi-matt-implement-flow.".to_string(),
            }]
        } else {
            event
                .options
                .iter()
                .map(|option| AttentionOption {
                    option_id: option.clone(),
                    label: option.clone(),
                    description: format!("Answer `{option}` and let the orchestrator continue."),
                })
                .collect()
        };

        let tickets = tickets_for_brief(&self.db, &brief.brief_id).await?;
        let downstream = if event.ticket_id.is_empty() {
            tickets.len() as u32
        } else {
            let graph = ticket_graph(&tickets);
            let d = graph.transitive_downstream(&event.ticket_id);
            if d == 0 && tickets.iter().all(|t| t.ticket_id != event.ticket_id) {
                tickets.len() as u32
            } else {
                d
            }
        };
        let ticket_title = tickets
            .iter()
            .find(|t| t.ticket_id == event.ticket_id)
            .map(|t| t.spec.title.as_str());

        let card = stage3_question_card(&brief, ticket_title, downstream, event, options);
        self.db.insert_attention_card(&card).await?;
        Ok(vec![HubEvent::AttentionCardCreated { card }])
    }

    async fn on_unmanaged_notification(
        &self,
        event: &UnmanagedNotificationRequestedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let project_id = self
            .resolve_unmanaged_project_id(event.project_id.as_deref(), &event.session_id)
            .await?;
        let card = unmanaged_notification_card(&project_id, event);
        self.db.insert_attention_card(&card).await?;
        Ok(vec![HubEvent::AttentionCardCreated { card }])
    }

    async fn on_unmanaged_interactive_idle(
        &self,
        event: &UnmanagedInteractiveIdleReportedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let project_id = self
            .resolve_unmanaged_project_id(event.project_id.as_deref(), &event.session_id)
            .await?;
        let mut out = Vec::new();
        let superseded = self
            .db
            .supersede_session_cards(
                &event.session_id,
                &[AttentionKind::UnmanagedInteractiveIdle],
                event.reported_at_ms,
            )
            .await?;
        for card_id in superseded {
            out.push(HubEvent::AttentionCardSuperseded {
                card_id,
                brief_id: None,
                proposal_round: None,
                superseded_at_ms: event.reported_at_ms,
            });
        }
        let card = unmanaged_interactive_idle_card(&project_id, event);
        self.db.insert_attention_card(&card).await?;
        out.push(HubEvent::AttentionCardCreated { card });
        Ok(out)
    }

    async fn on_unmanaged_long_tool(
        &self,
        event: &UnmanagedLongToolDetectedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let already_open = self
            .db
            .open_cards_for_session(&event.session_id, &[AttentionKind::UnmanagedLongTool])
            .await?;
        if !already_open.is_empty() {
            return Ok(Vec::new());
        }
        let project_id = self
            .resolve_unmanaged_project_id(event.project_id.as_deref(), &event.session_id)
            .await?;
        let card = unmanaged_long_tool_card(&project_id, event);
        self.db.insert_attention_card(&card).await?;
        Ok(vec![HubEvent::AttentionCardCreated { card }])
    }

    async fn on_unmanaged_tool_completed(
        &self,
        event: &UnmanagedToolCompletedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let superseded = self
            .db
            .supersede_session_cards(
                &event.session_id,
                &[AttentionKind::UnmanagedLongTool],
                event.completed_at_ms,
            )
            .await?;
        Ok(superseded
            .into_iter()
            .map(|card_id| HubEvent::AttentionCardSuperseded {
                card_id,
                brief_id: None,
                proposal_round: None,
                superseded_at_ms: event.completed_at_ms,
            })
            .collect())
    }

    async fn on_unmanaged_unexpected_stop(
        &self,
        event: &UnmanagedUnexpectedStopDetectedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let project_id = self
            .resolve_unmanaged_project_id(event.project_id.as_deref(), &event.session_id)
            .await?;
        let mut out = Vec::new();
        let superseded = self
            .db
            .supersede_session_cards(
                &event.session_id,
                &[
                    AttentionKind::UnmanagedHumanQuestion,
                    AttentionKind::UnmanagedInteractiveIdle,
                    AttentionKind::UnmanagedLongTool,
                ],
                event.detected_at_ms,
            )
            .await?;
        for card_id in superseded {
            out.push(HubEvent::AttentionCardSuperseded {
                card_id,
                brief_id: None,
                proposal_round: None,
                superseded_at_ms: event.detected_at_ms,
            });
        }
        let card = unmanaged_unexpected_stop_card(&project_id, event);
        self.db.insert_attention_card(&card).await?;
        out.push(HubEvent::AttentionCardCreated { card });
        Ok(out)
    }

    // -- Stage 4: acceptance & rework ---------------------------------------

    /// The Worker uploaded its sanitized `AcceptanceBundle`.
    ///
    /// A bundle for a brief that already reached `Accept` is **absorbed**, not an error, so
    /// re-delivered batches or restarts remain idempotent.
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

        // ADR-0011: acceptance is gated on `briefs.stage`, never `projects.current_stage`, so two
        // concurrent briefs on the same project can both enter Stage 4 independently.
        if brief.stage == WorkflowStage::Accept {
            if let Some(accepted) = self.db.acceptance_bundle(&bundle.brief_id).await? {
                if accepted.head_commit_sha == bundle.head_commit_sha {
                    // Same head: a re-delivered batch or restart replay stays idempotent.
                    return Ok(Vec::new());
                }
                // Ticket 02 re-sign-off: the integration head moved after a sign-off was already
                // offered, so the new bundle replaces the stored one and the Commander signs a
                // fresh card instead of the head the Worker's `SignedOffCommitMismatch` would
                // otherwise reject.
                return self.replace_resign_bundle(&accepted, bundle).await;
            }
            return Ok(Vec::new());
        }

        if bundle.head_commit_sha.trim().is_empty() {
            return Err(HubError::BundleMismatch {
                brief_id: bundle.brief_id.clone(),
                project_id: bundle.project_id.clone(),
            });
        }

        brief
            .stage
            .can_transition_to(WorkflowStage::Accept)
            .map_err(HubError::Transition)?;
        if self.db.project(&bundle.project_id).await?.is_none() {
            return Err(HubError::UnknownProject(bundle.project_id.clone()));
        }

        // Per-brief CAS: exactly one writer transitions this brief `Implement -> Accept`.
        let moved = self
            .db
            .transition_brief_stage(&brief.brief_id, brief.stage, WorkflowStage::Accept)
            .await?;
        if !moved {
            return Ok(Vec::new());
        }

        let card = stage4_sign_off_card(bundle);
        // `db::enter_accept_stage` uses `projects.current_stage` as its CAS column, which another
        // concurrent brief on the same project may have moved to `Accept` or `Implement`. Because
        // we already won the per-brief `briefs.stage` CAS above, retry reading the project's
        // display stage so the bundle and sign-off card always land cleanly.
        let mut entered = false;
        for _ in 0..5 {
            let project = self
                .db
                .project(&bundle.project_id)
                .await?
                .ok_or_else(|| HubError::UnknownProject(bundle.project_id.clone()))?;
            if self
                .db
                .enter_accept_stage(EnterAcceptStage {
                    project_id: &bundle.project_id,
                    brief_id: &bundle.brief_id,
                    expected: project.current_stage,
                    next: WorkflowStage::Accept,
                    bundle,
                    card: &card,
                })
                .await?
            {
                entered = true;
                break;
            }
        }
        if !entered {
            return Ok(Vec::new());
        }

        let mut events = vec![
            HubEvent::ProjectStageChanged {
                project_id: bundle.project_id.clone(),
                brief_id: Some(bundle.brief_id.clone()),
                from: brief.stage,
                to: WorkflowStage::Accept,
            },
            HubEvent::AttentionCardCreated { card },
        ];
        // Ticket 04: after the CAS won, manual sign-off ends Stage 3 for this brief — close
        // every stale Stage 3 card (recovery + pause, homogeneous cards together) in the same
        // event sequence as the stage change (`ADR-0002`, parent spec §2 decision 5).
        events.extend(
            self.supersede_stale_stage3_cards(&bundle.brief_id, now_ms(), true)
                .await,
        );
        Ok(events)
    }

    /// Ticket 04: supersede stale Stage 3 cards of one brief and emit an
    /// `AttentionCardSuperseded` event for each card that actually left the inbox. Already
    /// resolved cards keep their resolution and other briefs are untouched. A failure here must
    /// not roll back the stage change that made the cards stale, so it is logged, not raised.
    ///
    /// `full_closure` picks the scope from the parent spec §2 decision 5: the ledger seal and
    /// the completion event only retire the `stage3_cold_resume` recovery cards (the session
    /// stays alive and a pause card may still be a live question), while manual sign-off
    /// (`Accept`) closes every Stage 3 card at once.
    async fn supersede_stale_stage3_recovery_cards(
        &self,
        brief_id: &str,
        superseded_at_ms: i64,
    ) -> Vec<HubEvent> {
        self.supersede_stale_stage3_cards(brief_id, superseded_at_ms, false)
            .await
    }

    async fn supersede_stale_stage3_cards(
        &self,
        brief_id: &str,
        superseded_at_ms: i64,
        full_closure: bool,
    ) -> Vec<HubEvent> {
        let card_ids = match if full_closure {
            self.db
                .supersede_brief_stage3_stale_cards(brief_id, superseded_at_ms)
                .await
        } else {
            self.db
                .supersede_brief_stage3_recovery_cards(brief_id, superseded_at_ms)
                .await
        } {
            Ok(card_ids) => card_ids,
            Err(err) => {
                eprintln!(
                    "panel-hub: failed to supersede the stale Stage 3 cards of {brief_id}: {err}"
                );
                return Vec::new();
            }
        };
        card_ids
            .into_iter()
            .map(|card_id| HubEvent::AttentionCardSuperseded {
                card_id,
                brief_id: Some(brief_id.to_string()),
                proposal_round: None,
                superseded_at_ms,
            })
            .collect()
    }

    /// Ticket 02 re-sign-off: the Worker re-offered a bundle whose head differs from the
    /// signed-off one. In one transaction the stored bundle is replaced, every `Open`
    /// `Stage4SignOff` card of the brief is superseded, and a new sign-off card opens showing
    /// `old head → new head`. A same-head re-offer never reaches this path.
    async fn replace_resign_bundle(
        &self,
        accepted: &AcceptanceBundle,
        bundle: &AcceptanceBundle,
    ) -> Result<Vec<HubEvent>, HubError> {
        let superseded_at_ms = now_ms();
        let card = stage4_resign_off_card(accepted, bundle);
        let superseded = self
            .db
            .replace_acceptance_bundle(bundle, &card, superseded_at_ms)
            .await?;
        eprintln!(
            "panel-hub: {} re-offered acceptance at {} (was {}); {} sign-off card(s) superseded",
            bundle.brief_id,
            bundle.head_commit_sha,
            accepted.head_commit_sha,
            superseded.len(),
        );
        let mut events: Vec<HubEvent> = superseded
            .into_iter()
            .map(|card_id| HubEvent::AttentionCardSuperseded {
                card_id,
                brief_id: Some(bundle.brief_id.clone()),
                proposal_round: None,
                superseded_at_ms,
            })
            .collect();
        events.push(HubEvent::AttentionCardCreated { card });
        Ok(events)
    }

    /// Stage 4 finalization could not land the integration branch cleanly (ticket-01 preflight
    /// conflict or a ticket-02/03 reconcile conflict). Open a high-priority recovery card
    /// carrying the conflict diagnostic (files, both heads) so the Commander can choose the
    /// conflict-resolution agent, retry after a manual resolution, or `Accept & Tag`.
    async fn on_acceptance_finalize_failed(
        &self,
        event: &AcceptanceFinalizeFailedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&event.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(event.brief_id.clone()))?;
        // Ticket 01 preflight conflicts fire before any `AcceptanceBundle` exists, so the branch
        // always comes from the brief id (a stored bundle, when present, names the same branch).
        let integration_branch = integration_branch(&event.brief_id);
        let shape = Stage4FailureShape::for_event(event);
        let card = stage4_finalize_failed_card(&brief, event, &integration_branch, shape);
        let superseded_at_ms = now_ms();
        let superseded = self
            .db
            .replace_stage4_sign_off_card(&brief.brief_id, &card, superseded_at_ms)
            .await?;
        let mut events: Vec<HubEvent> = superseded
            .into_iter()
            .map(|card_id| HubEvent::AttentionCardSuperseded {
                card_id,
                brief_id: Some(brief.brief_id.clone()),
                proposal_round: None,
                superseded_at_ms,
            })
            .collect();
        events.push(HubEvent::AttentionCardCreated { card });
        Ok(events)
    }

    /// Stage 4 finalization completed (`LocalMerge` or `TagArchive`): record acceptance and
    /// auto-archive the brief (`ADR-0024`).
    async fn on_acceptance_finalized(
        &self,
        event: &AcceptanceFinalizedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief = self
            .db
            .brief(&event.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(event.brief_id.clone()))?;
        if brief.project_id != event.project_id {
            return Err(HubError::BundleMismatch {
                brief_id: event.brief_id.clone(),
                project_id: event.project_id.clone(),
            });
        }
        let accepted_at_ms = now_ms();
        let accepted_mode = event.mode;
        let newly_archived = self
            .db
            .mark_brief_accepted_and_archive(&brief.brief_id, accepted_at_ms, accepted_mode)
            .await?;
        if newly_archived {
            Ok(vec![HubEvent::BriefArchived {
                project_id: brief.project_id,
                brief_id: brief.brief_id,
                archived_at_ms: accepted_at_ms,
                accepted_mode: Some(accepted_mode),
            }])
        } else {
            Ok(Vec::new())
        }
    }

    /// Open (or refresh per `(project_id, brief_id)`) a `TierOne` `WorktreeCleanupFailed` alert
    /// card persisting the exact failed paths and branches for retry dispatch (`ADR-0024`).
    async fn on_worktree_cleanup_failed(
        &self,
        event: &WorktreeCleanupFailedEvent,
    ) -> Result<Vec<HubEvent>, HubError> {
        let created_at_ms = now_ms();
        let card = worktree_cleanup_failed_card(event, created_at_ms);
        let targets = WorktreeCleanupTargets {
            target_paths: event.failed_paths.clone(),
            target_branches: event.failed_branches.clone(),
        };
        let superseded = self
            .db
            .replace_worktree_cleanup_failed_card(
                &event.project_id,
                event.brief_id.as_deref(),
                &card,
                &targets,
                created_at_ms,
            )
            .await?;
        let mut events: Vec<HubEvent> = superseded
            .into_iter()
            .map(|card_id| HubEvent::AttentionCardSuperseded {
                card_id,
                brief_id: event.brief_id.clone(),
                proposal_round: None,
                superseded_at_ms: created_at_ms,
            })
            .collect();
        events.push(HubEvent::AttentionCardCreated { card });
        Ok(events)
    }

    /// The Commander signed off the `Stage4SignOff` card: land the integration branch.
    pub async fn finalize_acceptance(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
        mode: FinalizeAcceptanceMode,
        target_branch: Option<String>,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief_id = card_brief_id(card)?;
        let bundle = self.db.acceptance_bundle(brief_id).await?;
        // Ticket 01 preflight conflicts open the conflict card before any bundle exists: fall
        // back to the integration branch derived from the brief id and the event head the card
        // carries, so `Accept & Tag` still tags the conflicting integration head.
        let integration_branch = bundle
            .as_ref()
            .map(|bundle| bundle.integration_branch.clone())
            .unwrap_or_else(|| integration_branch(brief_id));
        let integration_commit_sha = card
            .integration_head_commit_sha
            .clone()
            .or_else(|| bundle.as_ref().map(|bundle| bundle.head_commit_sha.clone()))
            .ok_or_else(|| HubError::MissingAcceptanceBundle(brief_id.to_string()))?;
        let worker_id = self.project_worker(&card.project_id).await?;

        let resolved_target_branch = match target_branch {
            Some(branch) if !branch.trim().is_empty() => branch,
            _ => self.project_target_branch(&card.project_id).await?,
        };
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&card.project_id),
                HubCommand::FinalizeAcceptance(FinalizeAcceptanceCommand {
                    project_id: card.project_id.clone(),
                    brief_id: brief_id.to_string(),
                    integration_branch,
                    integration_commit_sha,
                    target_branch: resolved_target_branch,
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

    /// Ticket 03, option (b): the Commander resolved the conflict on the integration branch by
    /// hand. Dispatch `ReconcileIntegration` naming the signed-off head, so the Worker re-runs
    /// the acceptance commands on the new head and re-offers the bundle for a fresh sign-off —
    /// or reports a failure (conflict still present, head unchanged, red acceptance) that reopens
    /// an actionable conflict card.
    pub async fn conflict_resolved_retry(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        self.dispatch_conflict_resolution(card, resolution, false)
            .await
    }

    /// Ticket 03, option (a): run the policy-driven conflict-resolution agent inside the
    /// integration worktree (`HubCommand::ResolveConflictWithAgent`). Whitelist documents are
    /// unioned and committed; anything else opens a question card; the acceptance commands are
    /// re-run and the bundle re-offered only on a passing verdict.
    pub async fn resolve_conflict_with_agent(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        self.dispatch_conflict_resolution(card, resolution, true)
            .await
    }

    /// Shared dispatch of the two ticket-03 conflict resolution paths: the stored bundle (when
    /// one exists) supplies the integration branch and the signed-off head; a preflight conflict
    /// before any bundle falls back to the branch derived from the brief id, with no
    /// `expected_previous_head` check. The Hub does not carry the acceptance commands on the
    /// directive; the Worker falls back to its own project configuration when the list is empty.
    async fn dispatch_conflict_resolution(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
        with_agent: bool,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief_id = card_brief_id(card)?;
        let bundle = self.db.acceptance_bundle(brief_id).await?;
        let worker_id = self.project_worker(&card.project_id).await?;
        let target_branch = self.project_target_branch(&card.project_id).await?;
        let integration_branch = bundle
            .as_ref()
            .map(|bundle| bundle.integration_branch.clone())
            .unwrap_or_else(|| integration_branch(brief_id));
        let command = if with_agent {
            HubCommand::ResolveConflictWithAgent(ResolveConflictWithAgentCommand {
                project_id: card.project_id.clone(),
                brief_id: brief_id.to_string(),
                integration_branch,
                target_branch,
                global_acceptance_cmds: Vec::new(),
            })
        } else {
            HubCommand::ReconcileIntegration(ReconcileIntegrationCommand {
                project_id: card.project_id.clone(),
                brief_id: brief_id.to_string(),
                integration_branch,
                target_branch,
                global_acceptance_cmds: Vec::new(),
                // With a stored bundle the Worker must move the head past the signed-off SHA
                // before re-offering; a no-bundle preflight conflict omits the check.
                expected_previous_head: bundle
                    .as_ref()
                    .map(|bundle| bundle.head_commit_sha.clone()),
            })
        };
        self.gateway
            .enqueue_command(&worker_id, Some(&card.project_id), command)
            .await?;

        self.record_resolution(card, resolution).await?;
        Ok(vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }])
    }

    /// The Commander rejected Stage 4 acceptance: transition `briefs.stage` from `Accept` back
    /// to `Implement` and dispatch `HubCommand::ReworkStage4` with Commander feedback.
    pub async fn rework_stage4(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let brief_id = card_brief_id(card)?;
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        brief
            .stage
            .can_transition_to(WorkflowStage::Implement)
            .map_err(HubError::Transition)?;
        let worker_id = self.project_worker(&brief.project_id).await?;
        let bundle = self.db.acceptance_bundle(&brief.brief_id).await?;
        let branch = bundle
            .map(|b| b.integration_branch)
            .unwrap_or_else(|| integration_branch(&brief.brief_id));

        let target_branch = self.project_target_branch(&brief.project_id).await?;
        self.record_resolution(card, resolution).await?;
        self.db
            .transition_brief_stage(&brief.brief_id, brief.stage, WorkflowStage::Implement)
            .await?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::ReworkStage4(ReworkStage4Command {
                    project_id: brief.project_id.clone(),
                    brief_id: brief.brief_id.clone(),
                    spec_path: format!(".scratch/{}/spec.md", brief.brief_id),
                    integration_branch: branch,
                    target_branch,
                    feedback: resolution.note.clone(),
                }),
            )
            .await?;

        Ok(vec![
            HubEvent::AttentionCardResolved {
                card_id: card.card_id.clone(),
                card_kind: card.kind,
                resolution: resolution.clone(),
            },
            HubEvent::ProjectStageChanged {
                project_id: brief.project_id,
                brief_id: Some(brief.brief_id),
                from: brief.stage,
                to: WorkflowStage::Implement,
            },
        ])
    }

    // -- internals ---------------------------------------------------------

    /// Record `resolution` on `card` and Cold-Resume `DispatchImplementFlow` if `card` is a
    /// `Stage3BlockedQuestion`.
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

    /// Record one Commander gesture's resolutions and, for any `Stage3BlockedQuestion` card whose
    /// asking session is no longer live, re-dispatch `DispatchImplementFlow` with
    /// `resume: Some(resolution)` (Cold Resume). When the asking session is still live in
    /// `agent_sessions` (`ended_at_ms == None`), `DecisionReply` wakes it in place without a
    /// duplicate `DispatchImplementFlow` (`ADR-0017`).
    ///
    /// Exception (ticket 03): a conflict question's session id starts with
    /// `conflict-resolution-` and has no live Stage 3 flow behind it — cold-resuming the sealed
    /// brief's implement flow would ignore the Commander's choice and respawn a Stage 3 session.
    /// The Worker owns the continuation: `DecisionReply` reaches its conflict-answer handler,
    /// which applies the chosen side (or defers to the manual conflict-card path).
    async fn record_resolutions(
        &self,
        gesture: &[(&AttentionCard, &AttentionResolution)],
        resolved_at_ms: i64,
    ) -> Result<RecordedResolutions, HubError> {
        for (card, resolution) in gesture {
            if card.kind == AttentionKind::Stage3BlockedQuestion {
                let is_conflict_question = card.answer_to.as_ref().is_some_and(|ask| {
                    ask.session_id
                        .starts_with(panel_protocol::CONFLICT_RESOLUTION_SESSION_PREFIX)
                });
                if is_conflict_question {
                    // The Worker's DecisionReply handler applies the choice (ticket 03).
                    continue;
                }
                let session_live = match card.answer_to.as_ref() {
                    Some(ask) if !ask.session_id.is_empty() => self
                        .db
                        .agent_session(&ask.session_id)
                        .await?
                        .is_some_and(|row| row.ended_at_ms.is_none()),
                    _ => false,
                };
                if session_live {
                    continue;
                }
                let worker_id = self.project_worker(&card.project_id).await?;
                let target_branch = self.project_target_branch(&card.project_id).await?;
                let brief_id = card_brief_id(card)?;
                self.gateway
                    .enqueue_command(
                        &worker_id,
                        Some(&card.project_id),
                        HubCommand::DispatchImplementFlow(DispatchImplementFlowCommand {
                            brief_id: brief_id.to_string(),
                            spec_path: format!(".scratch/{brief_id}/spec.md"),
                            integration_branch: integration_branch(brief_id),
                            target_branch,
                            resume: Some((*resolution).clone()),
                        }),
                    )
                    .await?;
            }
        }
        let resolutions: Vec<AttentionResolution> = gesture
            .iter()
            .map(|(_, resolution)| (*resolution).clone())
            .collect();
        let empty: Vec<TicketTransition<'_>> = Vec::new();
        let (resolved, _) = self
            .db
            .resolve_attention_cards_resuming_tickets(&resolutions, resolved_at_ms, &empty)
            .await?;
        Ok(RecordedResolutions {
            resolved,
            frames: Vec::new(),
        })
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

    /// The configured target branch for `project_id`, falling back to `self.config.target_branch`
    /// only if the project's `default_target_branch` is empty.
    async fn project_target_branch(&self, project_id: &str) -> Result<String, HubError> {
        let project = self
            .db
            .project(project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.to_string()))?;
        let trimmed = project.default_target_branch.trim();
        if trimmed.is_empty() {
            Ok(self.config.target_branch.clone())
        } else {
            Ok(trimmed.to_string())
        }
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

fn card_brief_id(card: &AttentionCard) -> Result<&str, HubError> {
    card.brief_id
        .as_deref()
        .ok_or_else(|| HubError::UnknownBrief(String::new()))
}

/// The wire name of an attention status, for error messages.
fn status_name(status: AttentionStatus) -> &'static str {
    match status {
        AttentionStatus::Open => "open",
        AttentionStatus::Resolved => "resolved",
        AttentionStatus::Superseded => "superseded",
    }
}

/// The card a Stage 3 agent's question (or turn-end pause fallback) opens.
///
/// `Tier 1` when the agent offered a fixed enum of answers — that is exactly the homogeneous
/// binary/enum confirmation Quick Batch exists for.
fn stage3_question_card(
    brief: &BriefRow,
    ticket_title: Option<&str>,
    downstream_blocked_count: u32,
    event: &HumanDecisionRequestedEvent,
    options: Vec<AttentionOption>,
) -> AttentionCard {
    let tier = if options.len() >= 2 {
        AttentionTier::TierOne
    } else {
        AttentionTier::TierTwo
    };
    let answer_to = if event.session_id.is_empty() && event.ask_id.is_empty() {
        None
    } else {
        Some(HumanAskIdentity {
            session_id: event.session_id.clone(),
            ask_id: (!event.ask_id.is_empty()).then(|| event.ask_id.clone()),
        })
    };
    let subject = ticket_title
        .filter(|t| !t.is_empty())
        .or_else(|| (!event.ticket_id.is_empty()).then_some(event.ticket_id.as_str()))
        .unwrap_or(brief.requirement.title.as_str());
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: None,
        ticket_id: (!event.ticket_id.is_empty()).then(|| event.ticket_id.clone()),
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::Stage3BlockedQuestion,
        tier,
        status: AttentionStatus::Open,
        title: format!("{subject} is blocked on a decision"),
        question: if event.recommended_option.is_empty() {
            format!("{} (context: {})", event.question, event.context)
        } else {
            format!(
                "{} (agent recommends `{}`; context: {})",
                event.question, event.recommended_option, event.context
            )
        },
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

/// The `PreFlightDirtyTree` card opened when Stage 2->3 pre-flight finds unrelated dirty files.
fn preflight_dirty_tree_card(brief: &BriefRow, event: &PreFlightDirtyTreeEvent) -> AttentionCard {
    let dirty_list = if event.dirty_paths.is_empty() {
        String::new()
    } else {
        format!("\nDirty paths: {}", event.dirty_paths.join(", "))
    };
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: Some(brief.active_round),
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::PreFlightDirtyTree,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!("Pre-flight dirty tree on `{}`", event.integration_branch),
        question: format!("{}{}", event.summary, dirty_list),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_PREFLIGHT_COMMIT_ALL.to_string(),
                label: "Commit All Dirty Files".to_string(),
                description: format!(
                    "Commit all uncommitted changes onto `{}` before opening Stage 3 worktrees.",
                    event.integration_branch
                ),
            },
            AttentionOption {
                option_id: CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS.to_string(),
                label: "Stash Unrelated & Commit Docs".to_string(),
                description: "Stash unrelated dirty files and commit only brief domain docs."
                    .to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP.to_string(),
                label: "Retry After Manual Cleanup".to_string(),
                description: "Re-run the pre-flight clean-tree check after cleaning up manually."
                    .to_string(),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 2.0,
            quick_win_speed: 0.8,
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
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: bundle.project_id.clone(),
        brief_id: Some(bundle.brief_id.clone()),
        proposal_round: None,
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::Stage4SignOff,
        // A sign-off is never batched: it lands a branch.
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!("Stage 4 sign-off: {}", bundle.integration_branch),
        question: format!(
            "{} ticket(s) verified at {}: {} changed file(s), {} public contract change(s). Merge \
             the integration branch locally, archive it as a tag, or reject and rework?",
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
            AttentionOption {
                option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK.to_string(),
                label: "Reject & Rework".to_string(),
                description: format!(
                    "Return {} to Stage 3 and resume /pi-matt-implement-flow with your feedback.",
                    bundle.integration_branch
                ),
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

/// The ticket-02 re-sign-off `Stage4SignOff` card: the integration head moved after a sign-off
/// was already offered, so the Commander signs the new head — the card names both heads, the
/// files that changed between them (annotated when the change is documentation-only), and the
/// fresh global acceptance verdict.
fn stage4_resign_off_card(previous: &AcceptanceBundle, bundle: &AcceptanceBundle) -> AttentionCard {
    let mut card = stage4_sign_off_card(bundle);
    let changed_files: Vec<&str> = bundle
        .head_change_files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    let change = if changed_files.is_empty() {
        "no file-level diff between the two heads".to_string()
    } else if changed_files.iter().all(|path| is_documentation_path(path)) {
        format!("documentation-only change(s): {}", changed_files.join(", "))
    } else {
        format!(
            "{} changed file(s): {}",
            changed_files.len(),
            changed_files.join(", ")
        )
    };
    card.title = format!(
        "Stage 4 re-sign-off: {} ({} → {})",
        bundle.integration_branch, previous.head_commit_sha, bundle.head_commit_sha
    );
    card.question = format!(
        "The integration head moved from {} to {}: {}. Global acceptance: {}. Re-sign to merge \
         the updated integration branch locally, archive it as a tag, or reject and rework?",
        previous.head_commit_sha,
        bundle.head_commit_sha,
        change,
        if bundle.global_verify_report.passed {
            "passed"
        } else {
            "failed"
        },
    );
    card
}

/// Whether a sanitized bundle path is documentation: the ticket-02 re-sign-off card annotates
/// an old→new head diff made only of such paths as documentation-only.
fn is_documentation_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.ends_with(".md") || path.starts_with(&format!("{REPO_ROOT_PLACEHOLDER}/docs/"))
}

/// How a Stage 4 finalization failure renders: a real merge conflict with its conflicted
/// `<REPO_ROOT>`-relative paths, or a no-conflict failure (red acceptance verdict, unchanged
/// head, agent give-up) whose `reason` is the whole diagnostic.
enum Stage4FailureShape<'a> {
    /// The event carried conflicted paths; render the merge-conflict template.
    Conflict { files: &'a [String] },
    /// No conflicted paths (`conflict_files` is empty): render an acceptance/finalize failure
    /// instead of claiming a conflict in "see the diagnostic".
    NoConflictFiles,
}

impl<'a> Stage4FailureShape<'a> {
    /// Pick the card shape from the structured event: a non-empty `conflict_files` list is a
    /// merge conflict, an empty one is a gated/unchanged-head/other finalize failure.
    fn for_event(event: &'a AcceptanceFinalizeFailedEvent) -> Self {
        if event.conflict_files.is_empty() {
            Self::NoConflictFiles
        } else {
            Self::Conflict {
                files: &event.conflict_files,
            }
        }
    }
}

/// High-priority Stage 4 recovery card opened when a Stage 4 merge cannot land (ticket 01
/// preflight conflict or ticket 02/03 reconcile conflict, ADR-0011). The card names
/// `target_branch`, the integration branch, the integration head, and the conflicted files, and
/// offers the three conflict resolution paths (ticket 03): the policy-driven conflict-resolution
/// agent, a retry after a manual resolution, or `Accept & Tag`. The unconditional
/// `Retry Accept & Merge` is gone: retrying an unchanged branch fails identically (the incident
/// that motivated ticket 03), so both resolution options re-run acceptance on a changed head
/// instead.
fn stage4_finalize_failed_card(
    brief: &crate::db::BriefRow,
    event: &AcceptanceFinalizeFailedEvent,
    integration_branch: &str,
    shape: Stage4FailureShape<'_>,
) -> AttentionCard {
    let (title, question) = match shape {
        Stage4FailureShape::Conflict { files } => {
            let file_list = files
                .iter()
                .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
                .collect::<Vec<_>>()
                .join(", ");
            (
                format!(
                    "Stage 4 merge conflict: `{}` × {integration_branch} @ {} ({})",
                    event.target_branch, event.head_commit_sha, brief.requirement.title
                ),
                format!(
                    "Merging {} into `{}` conflicts in {file_list}: {}. Resolve the conflict on \
                     {integration_branch} — with the agent (whitelist documents per \
                     `docs/merge-conflict-policy.md`, code conflicts ask you first) or by hand — \
                     then re-run acceptance and re-sign, or archive a tag without touching `{}`.",
                    event.head_commit_sha, event.target_branch, event.reason, event.target_branch
                ),
            )
        }
        Stage4FailureShape::NoConflictFiles => (
            format!(
                "Stage 4 finalize failed: `{}` × {integration_branch} @ {} ({})",
                event.target_branch, event.head_commit_sha, brief.requirement.title
            ),
            format!(
                "Stage 4 finalization failed for {} against `{}` on {integration_branch}: {}. \
                 Resolve the failure on {integration_branch} — with the agent (whitelist \
                 documents per `docs/merge-conflict-policy.md`, code conflicts ask you first) or \
                 by hand — then re-run acceptance and re-sign, or archive a tag without touching \
                 `{}`.",
                event.head_commit_sha, event.target_branch, event.reason, event.target_branch
            ),
        ),
    };
    AttentionCard {
        integration_head_commit_sha: Some(event.head_commit_sha.clone()),
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: None,
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::Stage4SignOff,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title,
        question,
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT.to_string(),
                label: "Resolve with Agent".to_string(),
                description: format!(
                    "Run the conflict-resolution agent on {integration_branch}: union whitelist \
                     documents (`.gitignore`, `GLOSSARY.md`, `docs/STATUS.md`), re-run \
                     acceptance, and re-offer the bundle; non-documentation conflicts open a \
                     question card."
                ),
            },
            AttentionOption {
                option_id: CARD_OPTION_CONFLICT_RESOLVED_RETRY.to_string(),
                label: "I Resolved It Manually".to_string(),
                description: format!(
                    "Re-run acceptance on the new head of {integration_branch} after your manual \
                     resolution commit and re-offer the bundle for a fresh sign-off."
                ),
            },
            AttentionOption {
                option_id: CARD_OPTION_ACCEPT_AND_TAG.to_string(),
                label: "Accept & Tag".to_string(),
                description: format!(
                    "Archive {} as a tag without modifying `{}`.",
                    event.head_commit_sha, event.target_branch
                ),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 3.0,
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

/// High-priority Stage 3 recovery card opened on `ImplementFlowFailed` or lost Stage 3 session
/// during Worker crash/reboot reconcile (`ADR-0017`).
fn stage3_recovery_card(
    brief: &crate::db::BriefRow,
    downstream_blocked_count: u32,
    integration_branch_name: &str,
    reason: &str,
) -> AttentionCard {
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: brief.project_id.clone(),
        brief_id: Some(brief.brief_id.clone()),
        proposal_round: None,
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::DegradedRecovery,
        tier: AttentionTier::TierTwo,
        status: AttentionStatus::Open,
        title: format!("Stage 3 recovery required: {}", brief.requirement.title),
        question: format!(
            "Stage 3 execution on `{integration_branch_name}` stopped: {reason}. Cold-resume \
             from saved ledger/worktree state or cancel this requirement?"
        ),
        options: vec![
            AttentionOption {
                option_id: CARD_OPTION_STAGE3_COLD_RESUME.to_string(),
                label: "Cold Resume Stage 3".to_string(),
                description: format!(
                    "Re-attach the isolated IntegrationWorktree on `{integration_branch_name}` \
                     and resume /pi-matt-implement-flow."
                ),
            },
            AttentionOption {
                option_id: CARD_OPTION_CANCEL_BRIEF.to_string(),
                label: "Cancel Requirement".to_string(),
                description: format!(
                    "Abort sessions, remove worktrees and `{integration_branch_name}`, and mark \
                     brief cancelled."
                ),
            },
        ],
        priority: AttentionPriorityFactors {
            downstream_blocked_count,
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

/// Default Worker poll-timeout threshold (seconds) before opening a single `WorkerOffline` card.
pub const DEFAULT_WORKER_OFFLINE_THRESHOLD_SECS: u64 = 90;

fn unmanaged_human_question_card(
    project_id: &str,
    event: &HumanDecisionRequestedEvent,
    options: Vec<AttentionOption>,
) -> AttentionCard {
    let tier = if options.len() >= 2 {
        AttentionTier::TierOne
    } else {
        AttentionTier::TierTwo
    };
    let label = event
        .session_label
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&event.session_id);
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: Some(HumanAskIdentity {
            session_id: event.session_id.clone(),
            ask_id: (!event.ask_id.is_empty()).then(|| event.ask_id.clone()),
        }),
        tier2_approval: None,
        project_id: project_id.to_string(),
        brief_id: None,
        proposal_round: None,
        ticket_id: None,
        session_id: Some(event.session_id.clone()),
        agent_kind: event.agent_kind,
        session_cwd: event.session_cwd.clone(),
        session_label: event.session_label.clone(),
        kind: AttentionKind::UnmanagedHumanQuestion,
        tier,
        status: AttentionStatus::Open,
        title: format!("{label} asks for a decision"),
        question: if event.recommended_option.is_empty() {
            format!("{} (context: {})", event.question, event.context)
        } else {
            format!(
                "{} (agent recommends `{}`; context: {})",
                event.question, event.recommended_option, event.context
            )
        },
        options,
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 1.5,
            quick_win_speed: 0.6,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: now_ms(),
        resolved_at_ms: None,
    }
}

fn unmanaged_notification_card(
    project_id: &str,
    event: &UnmanagedNotificationRequestedEvent,
) -> AttentionCard {
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: project_id.to_string(),
        brief_id: None,
        proposal_round: None,
        ticket_id: None,
        session_id: Some(event.session_id.clone()),
        agent_kind: event.agent_kind,
        session_cwd: event.session_cwd.clone(),
        session_label: event.session_label.clone(),
        kind: AttentionKind::UnmanagedNotification,
        tier: AttentionTier::TierOne,
        status: AttentionStatus::Open,
        title: event.title.clone(),
        question: event.message.clone(),
        options: vec![AttentionOption {
            option_id: CARD_OPTION_DISMISS_NOTICE.to_string(),
            label: "Dismiss".to_string(),
            description: "Acknowledge and dismiss this notification.".to_string(),
        }],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 0.1,
            quick_win_speed: 0.2,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: event.reported_at_ms,
        resolved_at_ms: None,
    }
}

fn unmanaged_interactive_idle_card(
    project_id: &str,
    event: &UnmanagedInteractiveIdleReportedEvent,
) -> AttentionCard {
    let label = event
        .session_label
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&event.session_id);
    let secs = event.last_turn_duration_ms / 1000;
    let summary = event
        .turn_summary
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Turn finished; session is now idle.");
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: project_id.to_string(),
        brief_id: None,
        proposal_round: None,
        ticket_id: None,
        session_id: Some(event.session_id.clone()),
        agent_kind: event.agent_kind,
        session_cwd: event.session_cwd.clone(),
        session_label: event.session_label.clone(),
        kind: AttentionKind::UnmanagedInteractiveIdle,
        tier: AttentionTier::TierOne,
        status: AttentionStatus::Open,
        title: format!("{label} finished turn ({secs}s) and is idle"),
        question: summary.to_string(),
        options: if event.agent_kind == Some(AgentRuntimeKind::Pi) {
            vec![
                AttentionOption {
                    option_id: CARD_OPTION_REPLY_UNMANAGED_PI.to_string(),
                    label: "Reply & Continue".to_string(),
                    description:
                        "Send your reply as the next user message to this local pi session."
                            .to_string(),
                },
                AttentionOption {
                    option_id: CARD_OPTION_DISMISS_NOTICE.to_string(),
                    label: "Dismiss".to_string(),
                    description: "Acknowledge and dismiss this interactive idle notice."
                        .to_string(),
                },
            ]
        } else {
            vec![AttentionOption {
                option_id: CARD_OPTION_DISMISS_NOTICE.to_string(),
                label: "Dismiss".to_string(),
                description: "Acknowledge and dismiss this interactive idle notice.".to_string(),
            }]
        },
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 0.1,
            quick_win_speed: 0.2,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: event.reported_at_ms,
        resolved_at_ms: None,
    }
}

fn unmanaged_long_tool_card(
    project_id: &str,
    event: &UnmanagedLongToolDetectedEvent,
) -> AttentionCard {
    let label = event
        .session_label
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&event.session_id);
    let mins = event.elapsed_secs / 60;
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: Some(HumanAskIdentity {
            session_id: event.session_id.clone(),
            ask_id: None,
        }),
        tier2_approval: None,
        project_id: project_id.to_string(),
        brief_id: None,
        proposal_round: None,
        ticket_id: None,
        session_id: Some(event.session_id.clone()),
        agent_kind: event.agent_kind,
        session_cwd: event.session_cwd.clone(),
        session_label: event.session_label.clone(),
        kind: AttentionKind::UnmanagedLongTool,
        tier: AttentionTier::TierOne,
        status: AttentionStatus::Open,
        title: format!("{label}: `{}` running for {mins}m", event.tool_name),
        question: format!(
            "Tool `{}` has been running for {}s while the local process remains alive.",
            event.tool_name, event.elapsed_secs
        ),
        options: vec![AttentionOption {
            option_id: CARD_OPTION_SNOOZE_LONG_TOOL.to_string(),
            label: "Snooze".to_string(),
            description: "Keep waiting and defer the next reminder by one interval.".to_string(),
        }],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 0.6,
            quick_win_speed: 0.4,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: event.detected_at_ms,
        resolved_at_ms: None,
    }
}

fn unmanaged_unexpected_stop_card(
    project_id: &str,
    event: &UnmanagedUnexpectedStopDetectedEvent,
) -> AttentionCard {
    let label = event
        .session_label
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&event.session_id);
    let question = match event.pending_question.as_deref().filter(|q| !q.is_empty()) {
        Some(q) => format!(
            "The local agent process exited unexpectedly without graceful shutdown. Pending question was: {q}"
        ),
        None => "The local agent process exited unexpectedly without graceful shutdown.".to_string(),
    };
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: project_id.to_string(),
        brief_id: None,
        proposal_round: None,
        ticket_id: None,
        session_id: Some(event.session_id.clone()),
        agent_kind: event.agent_kind,
        session_cwd: event.session_cwd.clone(),
        session_label: event.session_label.clone(),
        kind: AttentionKind::UnmanagedUnexpectedStop,
        tier: AttentionTier::TierOne,
        status: AttentionStatus::Open,
        title: format!("{label} stopped unexpectedly"),
        question,
        options: vec![AttentionOption {
            option_id: CARD_OPTION_ACK_UNEXPECTED_STOP.to_string(),
            label: "Acknowledge".to_string(),
            description: "Acknowledge the unexpected stop alert.".to_string(),
        }],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 1.8,
            quick_win_speed: 0.5,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: event.detected_at_ms,
        resolved_at_ms: None,
    }
}

fn worker_offline_card(
    project_id: &str,
    worker_id: &str,
    live_count: usize,
    detected_at_ms: i64,
) -> AttentionCard {
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        answer_to: None,
        tier2_approval: None,
        project_id: project_id.to_string(),
        brief_id: None,
        proposal_round: None,
        ticket_id: None,
        session_id: Some(format!("worker_offline:{worker_id}")),
        agent_kind: None,
        session_cwd: None,
        session_label: Some(worker_id.to_string()),
        kind: AttentionKind::WorkerOffline,
        tier: AttentionTier::TierOne,
        status: AttentionStatus::Open,
        title: format!("Worker `{worker_id}` is offline ({live_count} live session(s))"),
        question: format!(
            "Worker `{worker_id}` stopped polling panel-hub while owning {live_count} live session(s). \
             Check workstation connectivity or panel-worker daemon health."
        ),
        options: vec![AttentionOption {
            option_id: CARD_OPTION_ACK_WORKER_OFFLINE.to_string(),
            label: "Acknowledge".to_string(),
            description: "Acknowledge the Worker offline alert.".to_string(),
        }],
        priority: AttentionPriorityFactors {
            downstream_blocked_count: 0,
            stage_weight: 1.8,
            quick_win_speed: 0.5,
            business_priority: 0.0,
            wait_age_ms: 0,
        },
        priority_score: 0.0,
        batch_group_id: None,
        created_at_ms: detected_at_ms,
        resolved_at_ms: None,
    }
}

/// Build an archive-exempt `TierOne` alert card for a `WorktreeCleanupFailed` event (`ADR-0024`).
fn worktree_cleanup_failed_card(
    event: &WorktreeCleanupFailedEvent,
    created_at_ms: i64,
) -> AttentionCard {
    let target_label = event
        .brief_id
        .as_deref()
        .unwrap_or(event.project_id.as_str());
    let path_count = event.failed_paths.len();
    let branch_count = event.failed_branches.len();
    let mut details = vec![format!("Reason: {}", event.reason)];
    if !event.failed_paths.is_empty() {
        details.push(format!("Paths:\n{}", event.failed_paths.join("\n")));
    }
    if !event.failed_branches.is_empty() {
        details.push(format!("Branches:\n{}", event.failed_branches.join("\n")));
    }
    let options = worktree_cleanup_failed_options()
        .into_iter()
        .map(|option_id| match option_id.as_str() {
            CARD_OPTION_RETRY_WORKTREE_CLEANUP => AttentionOption {
                option_id,
                label: "Retry Cleanup".to_string(),
                description: "Re-run forced removal on the residual worktree paths and branches."
                    .to_string(),
            },
            CARD_OPTION_DISMISS_WORKTREE_CLEANUP => AttentionOption {
                option_id,
                label: "Dismiss".to_string(),
                description: "Close this alert without retrying worktree cleanup.".to_string(),
            },
            _ => AttentionOption {
                option_id: option_id.clone(),
                label: option_id,
                description: String::new(),
            },
        })
        .collect();
    AttentionCard {
        integration_head_commit_sha: None,
        card_id: format!("card_{}", random_hex(8)),
        project_id: event.project_id.clone(),
        brief_id: event.brief_id.clone(),
        answer_to: None,
        tier2_approval: None,
        proposal_round: None,
        ticket_id: None,
        session_id: None,
        agent_kind: None,
        session_cwd: None,
        session_label: None,
        kind: AttentionKind::WorktreeCleanupFailed,
        tier: AttentionTier::TierOne,
        status: AttentionStatus::Open,
        title: format!(
            "Worktree cleanup failed for `{target_label}` ({path_count} path(s), {branch_count} branch(es))"
        ),
        question: details.join("\n\n"),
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
        created_at_ms,
        resolved_at_ms: None,
    }
}

// ---------------------------------------------------------------------------
// Web runtime: decisions, the inbox and the event stream
// ---------------------------------------------------------------------------

/// Which service owns a card's chosen option; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveRoute {
    /// `approve_and_freeze` on a `Stage2SpecGate`: freeze the spec and run Stage 3 pre-flight.
    FreezeSpec,
    /// `PreFlightDirtyTree` resolution: re-dispatch `PrepareImplementFlowBranch`.
    PreFlightDirtyTree,
    /// A Stage 2 decision the [`WorkflowEngine`] applies.
    Stage2,
    /// A `Stage4SignOff` choice: land the integration branch.
    Finalize,
    /// `stage4_reject_and_rework` on a `Stage4SignOff`: transition `Accept -> Implement` and
    /// dispatch `HubCommand::ReworkStage4`.
    Stage4Rework,
    /// `conflict_resolved_retry` on a Stage 4 conflict card: dispatch
    /// `HubCommand::ReconcileIntegration` with the signed-off head (ticket 03 option b).
    ConflictResolvedRetry,
    /// `resolve_conflict_with_agent` on a Stage 4 conflict card: dispatch
    /// `HubCommand::ResolveConflictWithAgent` (ticket 03 option a).
    ResolveConflictWithAgent,
    /// `stage3_cold_resume` on a Stage 3 `DegradedRecovery` card: cold-resume `DispatchImplementFlow`.
    Stage3ColdResume,
    /// `cancel_brief` on a recovery card: cancel the requirement and tear down worktrees.
    CancelBrief,
    /// `reply_unmanaged_pi` on an `UnmanagedInteractiveIdle` card: send a remote reply via `InjectFeedback`.
    ReplyUnmanagedPi,
    /// `retry_worktree_cleanup` on a `WorktreeCleanupFailed` card: dispatch `RetryWorktreeCleanup`.
    RetryWorktreeCleanup,
    /// `dismiss_worktree_cleanup` on a `WorktreeCleanupFailed` card: resolve without dispatching.
    DismissWorktreeCleanup,
    /// Anything else: record the answer — and reply to the Worker when the card carries an ask,
    /// and/or cold-resume `DispatchImplementFlow` for `Stage3BlockedQuestion`.
    DecisionReply,
}

/// The owner of `option_id` on `card`.
fn resolve_route(card: &AttentionCard, option_id: &str) -> ResolveRoute {
    if option_id == CARD_OPTION_CANCEL_BRIEF {
        return ResolveRoute::CancelBrief;
    }
    if card.kind == AttentionKind::UnmanagedInteractiveIdle
        && option_id == CARD_OPTION_REPLY_UNMANAGED_PI
    {
        return ResolveRoute::ReplyUnmanagedPi;
    }
    if card.kind == AttentionKind::WorktreeCleanupFailed {
        if option_id == CARD_OPTION_RETRY_WORKTREE_CLEANUP {
            return ResolveRoute::RetryWorktreeCleanup;
        }
        if option_id == CARD_OPTION_DISMISS_WORKTREE_CLEANUP {
            return ResolveRoute::DismissWorktreeCleanup;
        }
    }
    if card.kind == AttentionKind::DegradedRecovery && option_id == CARD_OPTION_STAGE3_COLD_RESUME {
        return ResolveRoute::Stage3ColdResume;
    }
    if card.kind == AttentionKind::Stage2SpecGate && option_id == CARD_OPTION_APPROVE_AND_FREEZE {
        return ResolveRoute::FreezeSpec;
    }
    if card.kind == AttentionKind::PreFlightDirtyTree
        && matches!(
            option_id,
            CARD_OPTION_PREFLIGHT_COMMIT_ALL
                | CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS
                | CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP
        )
    {
        return ResolveRoute::PreFlightDirtyTree;
    }
    if card.kind == AttentionKind::Stage4SignOff {
        if matches!(
            option_id,
            CARD_OPTION_ACCEPT_AND_MERGE | CARD_OPTION_ACCEPT_AND_TAG
        ) {
            return ResolveRoute::Finalize;
        }
        if option_id == CARD_OPTION_STAGE4_REJECT_AND_REWORK {
            return ResolveRoute::Stage4Rework;
        }
        if option_id == CARD_OPTION_CONFLICT_RESOLVED_RETRY {
            return ResolveRoute::ConflictResolvedRetry;
        }
        if option_id == CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT {
            return ResolveRoute::ResolveConflictWithAgent;
        }
    }
    match Stage2Decision::from_option_id(option_id) {
        Some(_) => ResolveRoute::Stage2,
        None => ResolveRoute::DecisionReply,
    }
}

/// Pure predicate for cards eligible for notice-only bulk dismissal (`ADR-0025`).
///
/// Only open `UnmanagedNotification` cards and read-only `UnmanagedInteractiveIdle` cards
/// (without `CARD_OPTION_REPLY_UNMANAGED_PI`) carrying `CARD_OPTION_DISMISS_NOTICE` qualify.
/// Alerts (`UnmanagedLongTool`, `WorkerOffline`, `UnmanagedUnexpectedStop`, `WorktreeCleanupFailed`),
/// `pi` reply cards, and all workflow/question cards are strictly excluded.
pub fn is_pure_dismissable_notice(card: &AttentionCard) -> bool {
    card.status == AttentionStatus::Open
        && card
            .options
            .iter()
            .any(|option| option.option_id == CARD_OPTION_DISMISS_NOTICE)
        && (card.kind == AttentionKind::UnmanagedNotification
            || (card.kind == AttentionKind::UnmanagedInteractiveIdle
                && !card
                    .options
                    .iter()
                    .any(|option| option.option_id == CARD_OPTION_REPLY_UNMANAGED_PI)))
}

/// Whether `card` is eligible for Quick Batch grouping and batch resolution (`ADR-0025`).
///
/// Quick Batches are restricted to pure dismissable notices whose options all route to
/// `ResolveRoute::DecisionReply`.
fn is_batchable(card: &AttentionCard) -> bool {
    is_pure_dismissable_notice(card)
        && card
            .options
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

/// Reply for deleting a card from the Attention Inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteCardReply {
    /// The card that was deleted.
    pub card_id: String,
    /// Always `true` when the request succeeded.
    pub deleted: bool,
}

/// Optional query parameters for `DELETE /api/v1/attention-inbox/{card_id}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeleteCardQuery {
    /// When `true`, cancelling the card also cancels its owning requirement brief.
    #[serde(default)]
    pub cancel_brief: bool,
}

/// Reply for `POST /api/v1/briefs/{brief_id}/cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CancelBriefReply {
    /// The requirement cancelled.
    pub brief_id: String,
    /// The terminal stage (`"cancelled"`).
    pub stage: WorkflowStage,
    /// Open cards closed as part of cancelling the brief.
    pub closed_card_ids: Vec<String>,
}

/// Reply to `POST /api/v1/briefs/{brief_id}/archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveBriefReply {
    /// The requirement archived.
    pub brief_id: String,
    /// When it was archived, in Unix milliseconds.
    pub archived_at_ms: i64,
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

/// Optional filters for `POST /api/v1/attention-inbox/dismiss-notices`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DismissNoticesRequest {
    /// Restrict dismissal to this project; `None` spans all projects (including anonymous).
    #[serde(default)]
    pub project_id: Option<String>,
    /// Restrict dismissal to these card ids; `None` dismisses every matching notice.
    #[serde(default)]
    pub card_ids: Option<Vec<String>>,
}

/// Reply for `POST /api/v1/attention-inbox/dismiss-notices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DismissNoticesReply {
    /// The notice card ids closed by this request.
    pub resolved_card_ids: Vec<String>,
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
    engine: Arc<WorkflowEngine>,
    scheduler: ImplementFlowScheduler,
    ranker: AttentionRanker,
}

impl std::fmt::Debug for WebRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebRuntime")
            .field("scheduler", &self.scheduler)
            .field("ranker", &self.ranker)
            .field("stage2_engine_attached", &self.engine.has_mcp())
            .finish_non_exhaustive()
    }
}

impl WebRuntime {
    /// Build the runtime over `db`, delivering directives through `gateway` and publishing
    /// [`HubEvent`]s on `events`.
    pub fn new(db: Db, gateway: Arc<WorkerGateway>, events: Arc<EventBus>) -> Self {
        let engine = WorkflowEngine::without_mcp(db.clone(), Arc::clone(&gateway))
            .with_events(Arc::clone(&events));
        Self {
            scheduler: ImplementFlowScheduler::new(db.clone(), Arc::clone(&gateway)),
            db,
            gateway,
            events,
            engine: Arc::new(engine),
            ranker: AttentionRanker::default().with_batch_filter(is_batchable),
        }
    }

    /// Attach the Stage 2 engine from a client, sharing this runtime's `Db`, gateway, and SSE bus.
    pub fn attach_stage2_engine(mut self, mcp: crate::mcp_client::BlindMcpClient) -> Self {
        let engine = WorkflowEngine::new(self.db.clone(), Arc::clone(&self.gateway), mcp)
            .with_events(Arc::clone(&self.events));
        self.engine = Arc::new(engine);
        self
    }

    /// Replace the scheduler's policy.
    pub fn with_scheduler_config(mut self, config: SchedulerConfig) -> Self {
        self.scheduler = self.scheduler.with_config(config);
        self
    }

    /// The Stage 2 engine, when a `solution-mcp` client is attached.
    pub fn stage2_engine(&self) -> Option<&Arc<WorkflowEngine>> {
        self.engine.has_mcp().then_some(&self.engine)
    }

    /// On Hub startup, recover any brief left in `Stage2SubState::McpSolving`: re-spawn its
    /// background polling driver when `solution-mcp` and `mcp_task_id` are available, or degrade
    /// cleanly to `FailedDegraded` with a `DegradedRecovery` card otherwise (P1-5).
    ///
    /// Returns `(resumed_count, degraded_count)`.
    pub async fn recover_stage2_drivers(&self) -> Result<(usize, usize), HubError> {
        let mut resumed = 0;
        let mut degraded = 0;
        for project in self.db.projects().await? {
            for brief in self.db.briefs(&project.project_id).await? {
                if brief.stage2_substate != Stage2SubState::McpSolving {
                    continue;
                }
                let task_id = self
                    .db
                    .stage2_round(&brief.brief_id, brief.active_round)
                    .await?
                    .and_then(|round| round.mcp_task_id);
                if self.engine.has_mcp() {
                    if let Some(task_id) = task_id {
                        self.engine.spawn_driver(Stage2Step::AwaitingBlindSolution {
                            brief_id: brief.brief_id.clone(),
                            proposal_round: brief.active_round,
                            ticket: McpJobTicket::new(task_id),
                        });
                        resumed += 1;
                        continue;
                    }
                }
                let reason = if !self.engine.has_mcp() {
                    "solution-mcp is unavailable after Hub restart"
                } else {
                    "solution-mcp job id was not persisted before Hub restart"
                };
                if let Some(card) = self
                    .engine
                    .degrade_on_boot(&brief.brief_id, brief.active_round, reason)
                    .await?
                {
                    self.publish(vec![
                        HubEvent::AttentionCardCreated { card },
                        HubEvent::Stage2SubstateChanged {
                            brief_id: brief.brief_id,
                            project_id: brief.project_id,
                            proposal_round: brief.active_round,
                            from: Stage2SubState::McpSolving,
                            to: Stage2SubState::FailedDegraded,
                        },
                    ])
                    .await;
                    degraded += 1;
                }
            }
        }
        Ok((resumed, degraded))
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
    /// Permanent errors (`UnknownBrief`, `UnknownProject`, `ReportMismatch`,
    /// `ReportValidationError`, `AcceptanceNotReady`, `BundleMismatch`, illegal `Transition`, …)
    /// are logged once and dead-lettered so poison events never retry forever on every heartbeat
    /// (P0-6, P1-3). Transient errors (e.g. `Stage2EngineUnavailable` or storage faults) stay in
    /// the ledger for the next replay.
    pub async fn apply_pending(&self, gateway: &WorkerGateway) -> Result<Vec<u64>, HubError> {
        let pending = gateway.all_pending_events().await?;
        let mut applied = Vec::new();
        let mut first_error: Option<HubError> = None;
        for envelope in pending {
            match self.apply_envelope(&envelope).await {
                Ok(()) => {
                    gateway
                        .mark_events_applied(&envelope.worker_id, &[envelope.seq_id])
                        .await?;
                    applied.push(envelope.seq_id);
                }
                Err(error) if is_permanent_apply_error(&error) => {
                    eprintln!(
                        "panel-hub: dead-lettering worker event `{}` seq {} of {} after permanent \
                         error: {error}",
                        envelope.event.event_kind(),
                        envelope.seq_id,
                        envelope.worker_id
                    );
                    self.db
                        .dead_letter_worker_event(
                            &envelope.worker_id,
                            envelope.seq_id,
                            &error.to_string(),
                        )
                        .await?;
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

    /// Apply one ingested Worker envelope (with its owning `worker_id` and timestamp), publishing
    /// every SSE frame the console needs.
    pub async fn apply_envelope(&self, envelope: &WorkerEventEnvelope) -> Result<(), HubError> {
        match &envelope.event {
            WorkerEvent::BaselineScanned(event) => {
                self.engine.record_repo_baseline(&event.facts).await?;
                self.events.publish(HubEvent::BaselineScanned {
                    project_id: event.facts.project_id.clone(),
                    facts: event.facts.clone(),
                });
                Ok(())
            }
            WorkerEvent::ProjectSync(event) => {
                for descriptor in &event.projects {
                    self.db
                        .upsert_worker_project(
                            &envelope.worker_id,
                            &descriptor.project_id,
                            &descriptor.name,
                            &descriptor.default_target_branch,
                        )
                        .await?;
                    if let Some(row) = self.db.project(&descriptor.project_id).await? {
                        self.events.publish(HubEvent::ProjectSynced {
                            project: ProjectResponse::from(&row),
                        });
                    }
                }
                Ok(())
            }
            WorkerEvent::WslMountWarning(warning) => {
                self.events.publish(HubEvent::WorkerWarning {
                    worker_id: envelope.worker_id.clone(),
                    warning: warning.clone(),
                });
                Ok(())
            }
            WorkerEvent::AgentHeartbeat(heartbeat) => {
                self.db
                    .upsert_agent_session(AgentSessionUpsert {
                        session_id: &heartbeat.session_id,
                        worker_id: &envelope.worker_id,
                        managed: heartbeat.managed,
                        state: heartbeat.state,
                        active_tool: heartbeat.active_tool.as_deref(),
                        cwd: heartbeat.cwd.as_deref(),
                        reported_at_ms: heartbeat.reported_at_ms,
                        agent_kind: heartbeat.agent_kind,
                        session_label: heartbeat.session_label.as_deref(),
                        tool_started_at_ms: heartbeat.tool_started_at_ms,
                    })
                    .await?;
                if !heartbeat.managed {
                    let mut kinds_to_supersede = Vec::new();
                    if heartbeat.state == AgentRunState::Running {
                        kinds_to_supersede.push(AttentionKind::UnmanagedInteractiveIdle);
                    }
                    if heartbeat.active_tool.is_none() {
                        kinds_to_supersede.push(AttentionKind::UnmanagedLongTool);
                    }
                    if !kinds_to_supersede.is_empty() {
                        let superseded = self
                            .db
                            .supersede_session_cards(
                                &heartbeat.session_id,
                                &kinds_to_supersede,
                                heartbeat.reported_at_ms,
                            )
                            .await?;
                        for card_id in superseded {
                            self.events.publish(HubEvent::AttentionCardSuperseded {
                                card_id,
                                brief_id: None,
                                proposal_round: None,
                                superseded_at_ms: heartbeat.reported_at_ms,
                            });
                        }
                    }
                }
                self.events.publish(HubEvent::AgentTelemetry {
                    heartbeat: heartbeat.clone(),
                });
                Ok(())
            }
            WorkerEvent::SessionEnded(event) => {
                self.db
                    .end_agent_session(
                        &envelope.worker_id,
                        &event.session_id,
                        envelope.emitted_at_ms,
                    )
                    .await?;
                if !event.managed {
                    let superseded = self
                        .db
                        .supersede_session_cards(
                            &event.session_id,
                            &[
                                AttentionKind::UnmanagedHumanQuestion,
                                AttentionKind::UnmanagedInteractiveIdle,
                                AttentionKind::UnmanagedLongTool,
                            ],
                            envelope.emitted_at_ms,
                        )
                        .await?;
                    for card_id in superseded {
                        self.events.publish(HubEvent::AttentionCardSuperseded {
                            card_id,
                            brief_id: None,
                            proposal_round: None,
                            superseded_at_ms: envelope.emitted_at_ms,
                        });
                    }
                }
                self.events.publish(HubEvent::SessionEnded {
                    event: event.clone(),
                });
                Ok(())
            }
            other => self.apply_event(other).await,
        }
    }

    /// Apply one ingested Worker event, publishing the frames the console needs.
    ///
    /// Stage 2 events go to the [`WorkflowEngine`] (which may leave a `solution-mcp` job in flight,
    /// handed to its background driver); Stage 3/4 events go to the [`ImplementFlowScheduler`]; agent
    /// telemetry is forwarded to the event bus unchanged.
    pub async fn apply_event(&self, event: &WorkerEvent) -> Result<(), HubError> {
        match event {
            WorkerEvent::BaselineScanned(event) => {
                self.engine.record_repo_baseline(&event.facts).await?;
                self.events.publish(HubEvent::BaselineScanned {
                    project_id: event.facts.project_id.clone(),
                    facts: event.facts.clone(),
                });
                Ok(())
            }
            WorkerEvent::Stage2ExploreCompleted(_)
            | WorkerEvent::Stage2GrillTurnCompleted(_)
            | WorkerEvent::Stage2WrapUpCompleted(_)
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
            WorkerEvent::WslMountWarning(warning) => {
                self.events.publish(HubEvent::WorkerWarning {
                    worker_id: String::new(),
                    warning: warning.clone(),
                });
                Ok(())
            }
            other => {
                self.publish(self.scheduler.apply_event(other).await?).await;
                Ok(())
            }
        }
    }

    // -- Stage 1 surface ---------------------------------------------------

    /// Bind a repository to `worker_id` (or to no Worker), enqueue `ScanBaseline` when bound,
    /// publish `ProjectCreated`, and return the new project row.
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
        if let Some(worker_id) = worker_id {
            self.gateway
                .enqueue_command(
                    worker_id,
                    Some(&project_id),
                    HubCommand::ScanBaseline(ScanBaselineCommand {
                        project_id: project_id.clone(),
                    }),
                )
                .await?;
        }
        let row = self
            .db
            .project(&project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.clone()))?;
        let response = ProjectResponse::from(&row);
        self.events.publish(HubEvent::ProjectCreated {
            project: response.clone(),
        });
        Ok(response)
    }

    /// Rebind an existing project to another live Worker (`PATCH /api/v1/projects/{project_id}`),
    /// enqueuing `ScanBaseline` on the newly bound Worker and publishing `ProjectSynced`.
    pub async fn rebind_project(
        &self,
        project_id: &str,
        worker_id: &str,
    ) -> Result<ProjectResponse, HubError> {
        let worker_id = worker_id.trim();
        if worker_id.is_empty() {
            return Err(HubError::InvalidRequest(
                "worker_id must not be empty".to_string(),
            ));
        }
        if self.db.worker_by_id(worker_id).await?.is_none() {
            return Err(HubError::UnknownWorker(worker_id.to_string()));
        }
        let moved = self.db.update_project_worker(project_id, worker_id).await?;
        if !moved {
            return Err(HubError::UnknownProject(project_id.to_string()));
        }
        self.gateway
            .enqueue_command(
                worker_id,
                Some(project_id),
                HubCommand::ScanBaseline(ScanBaselineCommand {
                    project_id: project_id.to_string(),
                }),
            )
            .await?;
        let row = self
            .db
            .project(project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.to_string()))?;
        let response = ProjectResponse::from(&row);
        self.events.publish(HubEvent::ProjectSynced {
            project: response.clone(),
        });
        Ok(response)
    }

    /// Trigger a deterministic project health inspection & baseline rescan
    /// (`POST /api/v1/projects/{project_id}/inspect`).
    pub async fn inspect_project(&self, project_id: &str) -> Result<InspectProjectReply, HubError> {
        let project = self
            .db
            .project(project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.to_string()))?;
        if project.is_anonymous {
            return Err(HubError::AnonymousProject(project_id.to_string()));
        }
        let worker_id = project
            .worker_id
            .ok_or_else(|| HubError::UnboundProject(project_id.to_string()))?;
        self.gateway
            .enqueue_command(
                &worker_id,
                Some(project_id),
                HubCommand::ScanBaseline(ScanBaselineCommand {
                    project_id: project_id.to_string(),
                }),
            )
            .await?;
        Ok(InspectProjectReply {
            project_id: project_id.to_string(),
            worker_id,
            queued: true,
        })
    }

    /// Live (non-ended) agent sessions from `agent_sessions` (`GET /api/v1/sessions`).
    pub async fn sessions(
        &self,
        worker_id: Option<&str>,
    ) -> Result<Vec<AgentSessionResponse>, HubError> {
        Ok(self
            .db
            .active_agent_sessions(worker_id)
            .await?
            .iter()
            .map(AgentSessionResponse::from)
            .collect())
    }

    /// Enqueue `HubCommand::AbortSession` for a live managed session
    /// (`POST /api/v1/sessions/{session_id}/abort`).
    pub async fn abort_session(
        &self,
        session_id: &str,
        reason: Option<&str>,
    ) -> Result<SessionActionReply, HubError> {
        let session = self
            .db
            .agent_session(session_id)
            .await?
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))?;
        self.ensure_session_brief_not_archived(&session.session_id)
            .await?;
        if session.ended_at_ms.is_some() {
            return Err(HubError::SessionEnded(session.session_id));
        }
        if !session.managed {
            return Err(HubError::SessionNotManaged(session.session_id));
        }
        let reason = reason
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or("aborted by Commander")
            .to_string();
        let envelope = self
            .gateway
            .enqueue_command(
                &session.worker_id,
                None,
                HubCommand::AbortSession(AbortSessionCommand {
                    session_id: session.session_id.clone(),
                    reason,
                }),
            )
            .await?;
        Ok(SessionActionReply {
            session_id: session.session_id,
            worker_id: session.worker_id,
            cmd_id: envelope.cmd_id,
        })
    }

    /// Enqueue `HubCommand::InjectFeedback` for a live managed session
    /// (`POST /api/v1/sessions/{session_id}/feedback`, D-H8).
    pub async fn inject_feedback(
        &self,
        session_id: &str,
        message: &str,
    ) -> Result<SessionActionReply, HubError> {
        let message = message.trim();
        if message.is_empty() {
            return Err(HubError::InvalidRequest(
                "feedback message must not be empty".to_string(),
            ));
        }
        let session = self
            .db
            .agent_session(session_id)
            .await?
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))?;
        self.ensure_session_brief_not_archived(&session.session_id)
            .await?;
        if session.ended_at_ms.is_some() {
            return Err(HubError::SessionEnded(session.session_id));
        }
        if !session.managed && session.agent_kind != Some(AgentRuntimeKind::Pi) {
            return Err(HubError::SessionNotManaged(session.session_id));
        }
        let envelope = self
            .gateway
            .enqueue_command(
                &session.worker_id,
                None,
                HubCommand::InjectFeedback(InjectFeedbackCommand {
                    session_id: session.session_id.clone(),
                    message: message.to_string(),
                }),
            )
            .await?;
        Ok(SessionActionReply {
            session_id: session.session_id,
            worker_id: session.worker_id,
            cmd_id: envelope.cmd_id,
        })
    }

    /// Check for Workers owning live sessions whose poll/upload timestamp exceeded `threshold_secs`.
    pub async fn check_worker_offline(
        &self,
        threshold_secs: u64,
    ) -> Result<Vec<HubEvent>, HubError> {
        let now = now_ms();
        let threshold_ms = i64::try_from(threshold_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let summary = self.db.live_worker_sessions_summary().await?;
        let mut created = Vec::new();
        for (worker_id, live_count, max_reported_at_ms) in summary {
            if live_count == 0 {
                continue;
            }
            let last_seen = self
                .gateway
                .worker_last_seen_ms(&worker_id)
                .unwrap_or(max_reported_at_ms);
            if now.saturating_sub(last_seen) <= threshold_ms {
                continue;
            }
            let marker = format!("worker_offline:{worker_id}");
            let open = self
                .db
                .open_cards_for_session(&marker, &[AttentionKind::WorkerOffline])
                .await?;
            if !open.is_empty() {
                continue;
            }
            let project_id = match self
                .db
                .projects()
                .await?
                .into_iter()
                .find(|p| p.worker_id.as_deref() == Some(worker_id.as_str()))
            {
                Some(p) => p.project_id,
                None => self.db.ensure_anonymous_project(&worker_id).await?,
            };
            let card = worker_offline_card(&project_id, &worker_id, live_count, now);
            self.db.insert_attention_card(&card).await?;
            created.push(HubEvent::AttentionCardCreated { card });
        }
        if !created.is_empty() {
            self.publish(created.clone()).await;
        }
        Ok(created)
    }

    /// Supersede any open `WorkerOffline` card for `worker_id` upon reconnect/poll.
    pub async fn supersede_worker_offline(&self, worker_id: &str, resolved_at_ms: i64) {
        let marker = format!("worker_offline:{worker_id}");
        if let Ok(superseded) = self
            .db
            .supersede_session_cards(&marker, &[AttentionKind::WorkerOffline], resolved_at_ms)
            .await
        {
            for card_id in superseded {
                self.events.publish(HubEvent::AttentionCardSuperseded {
                    card_id,
                    brief_id: None,
                    proposal_round: None,
                    superseded_at_ms: resolved_at_ms,
                });
            }
        }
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

    /// One project with its active (unarchived) briefs.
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

    /// Briefs of `project_id`; archived briefs are included only when `include_archived` is `true`.
    pub async fn project_briefs(
        &self,
        project_id: &str,
        include_archived: bool,
    ) -> Result<Vec<BriefSummary>, HubError> {
        let _row = self
            .db
            .project(project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(project_id.to_string()))?;
        Ok(self
            .db
            .briefs_with_options(project_id, include_archived)
            .await?
            .iter()
            .map(BriefSummary::from)
            .collect())
    }

    /// Freeze a Stage 1 brief and open Stage 2, returning the brief and the queued directive.
    ///
    /// `fast_track = true` works even when `solution-mcp` is not configured (P1-9); standard mode
    /// requires a configured `solution-mcp` client (`Stage2EngineUnavailable`).
    pub async fn freeze_brief(
        &self,
        brief: &RequirementBrief,
        head_commit_sha: &str,
    ) -> Result<CreateBriefReply, HubError> {
        let before_project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        let command = self.engine.freeze_brief(brief, head_commit_sha).await?;
        let row = self
            .db
            .brief(&brief.brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief.brief_id.clone()))?;
        let summary = BriefSummary::from(&row);
        self.events.publish(HubEvent::BriefCreated {
            brief: summary.clone(),
        });
        if before_project.current_stage == WorkflowStage::Discuss {
            self.events.publish(HubEvent::ProjectStageChanged {
                project_id: brief.project_id.clone(),
                brief_id: Some(brief.brief_id.clone()),
                from: WorkflowStage::Discuss,
                to: WorkflowStage::Specify,
            });
        }
        Ok(CreateBriefReply {
            brief: summary,
            command,
        })
    }

    /// One brief with its round, its DAG and its open cards — the Spec Studio read model.
    /// Archived briefs are returned read-only with `brief.archived_at_ms` populated.
    pub async fn brief_detail(&self, brief_id: &str) -> Result<BriefDetailResponse, HubError> {
        let row = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let round = self.db.stage2_round(brief_id, row.active_round).await?;
        let implement_flow_ledger = self.db.implement_flow_ledger(brief_id).await?;
        let stored_tickets = self.db.tickets(brief_id).await?;
        // Briefs frozen through the conversational Stage 2 (`ADR-0020`) persist the parsed issue
        // list in `stage2_rounds.spec_snapshot_json` but never instantiated rows in `tickets`
        // (that insert only exists on the legacy `execution_plan` freeze path). Project them from
        // the persisted snapshot + the implement-flow ledger so the console's DAG is not empty for
        // those briefs and the history stays visible after the run ends.
        let tickets: Vec<TicketResponse> = if stored_tickets.is_empty() {
            tickets_from_spec_snapshot(brief_id, round.as_ref(), implement_flow_ledger.as_ref())
        } else {
            stored_tickets
                .into_iter()
                .map(TicketResponse::from)
                .collect()
        };
        let open_cards = self
            .db
            .brief_attention_cards(brief_id)
            .await?
            .into_iter()
            .filter(|card| card.status == AttentionStatus::Open)
            .collect();
        let spec_queries = self.db.spec_queries(brief_id).await?;
        Ok(BriefDetailResponse {
            brief: BriefSummary::from(&row),
            round: round.map(round_response_from_row),
            tickets,
            open_cards,
            implement_flow_ledger,
            spec_queries,
        })
    }

    /// List all Stage 2 proposal rounds for `brief_id` in ascending round order
    /// (`GET /api/v1/briefs/{brief_id}/rounds`).
    pub async fn brief_rounds(&self, brief_id: &str) -> Result<RoundListResponse, HubError> {
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        let rows = self.db.stage2_rounds_for_brief(brief_id).await?;
        let decisions = self.db.stage2_round_decisions(brief_id).await?;
        let rounds = rows
            .into_iter()
            .map(|row| {
                let outcome = round_outcome(&brief, row.round);
                let qa_count = row
                    .grill_ledger
                    .as_ref()
                    .map(|ledger| u32::try_from(ledger.qa_history.len()).unwrap_or(u32::MAX))
                    .unwrap_or(0);
                RoundSummary {
                    round: row.round,
                    head_commit_sha: row.head_commit_sha,
                    grill_rounds: row.grill_round,
                    qa_count,
                    has_comparison_report: row.comparison_report.is_some(),
                    outcome,
                    decision: decisions.get(&row.round).cloned(),
                }
            })
            .collect();
        Ok(RoundListResponse { rounds })
    }

    /// Load one Stage 2 proposal round for `brief_id` (`GET /api/v1/briefs/{brief_id}/rounds/{round}`).
    pub async fn brief_round(
        &self,
        brief_id: &str,
        round: u32,
    ) -> Result<Option<RoundResponse>, HubError> {
        let _brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        Ok(self
            .db
            .stage2_round(brief_id, round)
            .await?
            .map(round_response_from_row))
    }

    /// Dispatch a fresh read-only `SpecQuery` `pi` session over `.scratch/<brief_id>/`,
    /// `GLOSSARY.md`, and `docs/adr/` (`POST /api/v1/briefs/{brief_id}/spec-query`).
    pub async fn run_spec_query(
        &self,
        brief_id: &str,
        request: &PostSpecQueryRequest,
    ) -> Result<SpecQueryAcceptedReply, HubError> {
        let question = request.question.trim();
        if question.is_empty() {
            return Err(HubError::InvalidRequest(
                "question must not be empty".to_string(),
            ));
        }
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        ensure_brief_not_archived(&brief)?;
        let project = self
            .db
            .project(&brief.project_id)
            .await?
            .ok_or_else(|| HubError::UnknownProject(brief.project_id.clone()))?;
        let worker_id = project
            .worker_id
            .ok_or_else(|| HubError::UnboundProject(brief.project_id.clone()))?;
        let query_id = format!("sq_{}", random_hex(8));
        let envelope = self
            .gateway
            .enqueue_command(
                &worker_id,
                Some(&brief.project_id),
                HubCommand::RunSpecQuery(RunSpecQueryCommand {
                    project_id: brief.project_id.clone(),
                    query_id: query_id.clone(),
                    request: SpecQueryRequest {
                        brief_id: brief.brief_id.clone(),
                        proposal_round: request.proposal_round.or(Some(brief.active_round)),
                        question: question.to_string(),
                    },
                }),
            )
            .await?;
        Ok(SpecQueryAcceptedReply {
            query_id,
            brief_id: brief.brief_id,
            cmd_id: envelope.cmd_id,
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
        self.ensure_card_brief_not_archived(&card).await?;
        if card.status != AttentionStatus::Open {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(card.status),
            });
        }
        let resolution = self.resolution_for(&card, request, commander)?;

        let (before_brief, before_cards) = match card.brief_id.as_deref() {
            Some(brief_id) => (
                self.db.brief(brief_id).await?,
                self.db.brief_attention_cards(brief_id).await?,
            ),
            None => (None, Vec::new()),
        };

        let option_id = resolution.chosen_option_id.clone().unwrap_or_default();
        let route = resolve_route(&card, &option_id);
        let is_cancel_brief = matches!(route, ResolveRoute::CancelBrief);
        let mut events = match route {
            ResolveRoute::FreezeSpec => {
                self.scheduler
                    .freeze_spec(&card, request.ticket_dag.clone(), &resolution)
                    .await?
            }
            ResolveRoute::PreFlightDirtyTree => {
                self.scheduler
                    .resolve_preflight_dirty_tree(&card, &resolution)
                    .await?
            }
            ResolveRoute::Finalize => {
                let mode = finalize_mode(&card, &resolution)?;
                self.scheduler
                    .finalize_acceptance(&card, &resolution, mode, request.target_branch.clone())
                    .await?
            }
            ResolveRoute::Stage4Rework => self.scheduler.rework_stage4(&card, &resolution).await?,
            ResolveRoute::ConflictResolvedRetry => {
                self.scheduler
                    .conflict_resolved_retry(&card, &resolution)
                    .await?
            }
            ResolveRoute::ResolveConflictWithAgent => {
                self.scheduler
                    .resolve_conflict_with_agent(&card, &resolution)
                    .await?
            }
            ResolveRoute::Stage3ColdResume => {
                self.scheduler
                    .cold_resume_stage3(&card, &resolution)
                    .await?
            }
            ResolveRoute::CancelBrief => {
                let brief_id = card_brief_id(&card)?;
                let (_, cancel_events) = self.cancel_brief_inner(brief_id).await?;
                cancel_events
            }
            ResolveRoute::Stage2 => self.decide_stage2(&card, &resolution).await?,
            ResolveRoute::ReplyUnmanagedPi => self.reply_unmanaged_pi(&card, &resolution).await?,
            ResolveRoute::RetryWorktreeCleanup => {
                self.retry_worktree_cleanup(&card, &resolution).await?
            }
            ResolveRoute::DismissWorktreeCleanup => {
                self.dismiss_worktree_cleanup(&card, &resolution).await?
            }
            ResolveRoute::DecisionReply => self.reply(&card, &resolution).await?,
        };

        if let Some(brief_id) = card.brief_id.as_deref() {
            events.extend(self.substate_change(before_brief, brief_id).await?);
            if !is_cancel_brief {
                let after_cards = self.db.brief_attention_cards(brief_id).await?;
                events.extend(superseded_frames(&before_cards, &after_cards));
            }
        }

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
        self.publish(events).await;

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

    /// Delete one card from the Attention Inbox (`DELETE /api/v1/attention-inbox/{card_id}`).
    pub async fn delete_card(&self, card_id: &str) -> Result<DeleteCardReply, HubError> {
        let card = self
            .db
            .attention_card(card_id)
            .await?
            .ok_or_else(|| HubError::UnknownCard(card_id.to_string()))?;
        self.ensure_card_brief_not_archived(&card).await?;
        let deleted = self.db.delete_attention_card(card_id).await?;
        if !deleted {
            return Err(HubError::UnknownCard(card_id.to_string()));
        }
        self.publish(vec![HubEvent::AttentionCardSuperseded {
            card_id: card.card_id.clone(),
            brief_id: card.brief_id,
            proposal_round: card.proposal_round,
            superseded_at_ms: now_ms(),
        }])
        .await;
        Ok(DeleteCardReply {
            card_id: card.card_id,
            deleted: true,
        })
    }

    /// Surface a Stage 3 recovery card after Worker crash/reboot reconciliation.
    pub async fn on_stage3_session_lost(&self, brief_id: &str) -> Result<(), HubError> {
        let events = self.scheduler.on_stage3_session_lost(brief_id).await?;
        self.publish(events).await;
        Ok(())
    }

    /// Recover any Stage 2 conversational grill briefs left in `WorkerExploring` or `WrappingUp`
    /// when a Worker reconnects without an active `stage2-grill-*` session (`ADR-0020`).
    pub async fn recover_lost_stage2_grill_sessions(
        &self,
        worker_id: &str,
        active_sessions: &[panel_protocol::wire::ActiveSessionReport],
        already_reenqueued: &[panel_protocol::wire::HubCommandEnvelope],
    ) -> Result<Vec<panel_protocol::wire::HubCommandEnvelope>, HubError> {
        self.engine
            .recover_lost_stage2_grill_sessions(worker_id, active_sessions, already_reenqueued)
            .await
    }

    /// Cancel an in-flight requirement (`POST /api/v1/briefs/{brief_id}/cancel`): transition
    /// `briefs.stage` to `Cancelled`, archive (`archived_at_ms`), close open workflow cards
    /// (keeping any open `WorktreeCleanupFailed` alert open), abort active sessions, and enqueue
    /// `HubCommand::CancelBrief`. Idempotent when already cancelled/archived.
    pub async fn cancel_brief(&self, brief_id: &str) -> Result<CancelBriefReply, HubError> {
        let (reply, events) = self.cancel_brief_inner(brief_id).await?;
        self.publish(events).await;
        Ok(reply)
    }

    async fn cancel_brief_inner(
        &self,
        brief_id: &str,
    ) -> Result<(CancelBriefReply, Vec<HubEvent>), HubError> {
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        ensure_brief_not_archived(&brief)?;
        let was_cancelled = brief.stage == WorkflowStage::Cancelled;
        if !was_cancelled {
            brief
                .stage
                .can_transition_to(WorkflowStage::Cancelled)
                .map_err(HubError::Transition)?;
        }

        let cancelled_at_ms = now_ms();
        let (closed_cards, newly_archived) = self
            .db
            .cancel_brief(&brief.brief_id, cancelled_at_ms)
            .await?;
        let closed_card_ids: Vec<String> = closed_cards
            .iter()
            .map(|card| card.card_id.clone())
            .collect();

        if let Some(project) = self.db.project(&brief.project_id).await? {
            if let Some(worker_id) = project.worker_id {
                self.abort_active_card_sessions(
                    &worker_id,
                    &brief.project_id,
                    &brief.brief_id,
                    &closed_cards,
                )
                .await?;
                self.gateway
                    .enqueue_command(
                        &worker_id,
                        Some(&brief.project_id),
                        HubCommand::CancelBrief(CancelBriefCommand {
                            project_id: brief.project_id.clone(),
                            brief_id: brief.brief_id.clone(),
                            integration_branch: integration_branch(&brief.brief_id),
                        }),
                    )
                    .await?;
            }
        }

        let mut events = Vec::new();
        if !was_cancelled {
            events.push(HubEvent::ProjectStageChanged {
                project_id: brief.project_id.clone(),
                brief_id: Some(brief.brief_id.clone()),
                from: brief.stage,
                to: WorkflowStage::Cancelled,
            });
        }
        for card in closed_cards {
            events.push(HubEvent::AttentionCardSuperseded {
                card_id: card.card_id,
                brief_id: card.brief_id,
                proposal_round: card.proposal_round,
                superseded_at_ms: cancelled_at_ms,
            });
        }
        if newly_archived {
            events.push(HubEvent::BriefArchived {
                project_id: brief.project_id,
                brief_id: brief.brief_id.clone(),
                archived_at_ms: cancelled_at_ms,
                accepted_mode: None,
            });
        }
        Ok((
            CancelBriefReply {
                brief_id: brief.brief_id,
                stage: WorkflowStage::Cancelled,
                closed_card_ids,
            },
            events,
        ))
    }

    async fn abort_active_card_sessions(
        &self,
        worker_id: &str,
        project_id: &str,
        brief_id: &str,
        closed_cards: &[AttentionCard],
    ) -> Result<(), HubError> {
        let mut aborted_sessions = BTreeSet::new();
        for card in closed_cards {
            if let Some(ask) = &card.answer_to {
                if !ask.session_id.is_empty() && aborted_sessions.insert(ask.session_id.clone()) {
                    if let Some(session) = self.db.agent_session(&ask.session_id).await? {
                        if session.ended_at_ms.is_none() {
                            self.gateway
                                .enqueue_command(
                                    worker_id,
                                    Some(project_id),
                                    HubCommand::AbortSession(AbortSessionCommand {
                                        session_id: ask.session_id.clone(),
                                        reason: format!("requirement `{brief_id}` archived"),
                                    }),
                                )
                                .await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Unified archive-driven worktree reclamation (`POST /api/v1/briefs/{brief_id}/archive`, `ADR-0024`).
    ///
    /// - If already archived, returns `BriefNotArchivable("already archived")`.
    /// - If Stage 4 `AcceptanceFinalized` was received (`accepted_at_ms.is_some()`), sets
    ///   `archived_at_ms`, enqueues `HubCommand::ArchiveBrief { already_accepted: true }`, and
    ///   broadcasts `HubEvent::BriefArchived`.
    /// - Otherwise, supersedes all open workflow cards (keeping any open `WorktreeCleanupFailed`
    ///   card open), aborts active sessions, transitions `stage` to `WorkflowStage::Cancelled`,
    ///   sets `archived_at_ms`, enqueues `HubCommand::ArchiveBrief { already_accepted: false }`,
    ///   and broadcasts state changes + `HubEvent::BriefArchived`.
    pub async fn archive_brief(&self, brief_id: &str) -> Result<ArchiveBriefReply, HubError> {
        let brief = self
            .db
            .brief(brief_id)
            .await?
            .ok_or_else(|| HubError::UnknownBrief(brief_id.to_string()))?;
        if brief.archived_at_ms.is_some() {
            return Err(HubError::BriefNotArchivable {
                brief_id: brief.brief_id,
                reason: "already archived",
            });
        }

        let archived_at_ms = now_ms();
        let already_accepted = brief.accepted_at_ms.is_some();

        if already_accepted {
            let updated = self
                .db
                .archive_brief(&brief.brief_id, archived_at_ms)
                .await?;
            if !updated {
                return Err(HubError::BriefNotArchivable {
                    brief_id: brief.brief_id,
                    reason: "already archived",
                });
            }
            if let Some(project) = self.db.project(&brief.project_id).await? {
                if let Some(worker_id) = project.worker_id {
                    self.gateway
                        .enqueue_command(
                            &worker_id,
                            Some(&brief.project_id),
                            HubCommand::ArchiveBrief(ArchiveBriefCommand {
                                project_id: brief.project_id.clone(),
                                brief_id: brief.brief_id.clone(),
                                already_accepted: true,
                            }),
                        )
                        .await?;
                }
            }
            self.publish(vec![HubEvent::BriefArchived {
                project_id: brief.project_id,
                brief_id: brief.brief_id.clone(),
                archived_at_ms,
                accepted_mode: brief.accepted_mode,
            }])
            .await;
            return Ok(ArchiveBriefReply {
                brief_id: brief.brief_id,
                archived_at_ms,
            });
        }

        let was_cancelled = brief.stage == WorkflowStage::Cancelled;
        let (closed_cards, newly_archived) = self
            .db
            .cancel_brief(&brief.brief_id, archived_at_ms)
            .await?;
        if let Some(project) = self.db.project(&brief.project_id).await? {
            if let Some(worker_id) = project.worker_id {
                self.abort_active_card_sessions(
                    &worker_id,
                    &brief.project_id,
                    &brief.brief_id,
                    &closed_cards,
                )
                .await?;
                self.gateway
                    .enqueue_command(
                        &worker_id,
                        Some(&brief.project_id),
                        HubCommand::ArchiveBrief(ArchiveBriefCommand {
                            project_id: brief.project_id.clone(),
                            brief_id: brief.brief_id.clone(),
                            already_accepted: false,
                        }),
                    )
                    .await?;
            }
        }

        let mut events = Vec::new();
        if !was_cancelled {
            events.push(HubEvent::ProjectStageChanged {
                project_id: brief.project_id.clone(),
                brief_id: Some(brief.brief_id.clone()),
                from: brief.stage,
                to: WorkflowStage::Cancelled,
            });
        }
        for card in closed_cards {
            events.push(HubEvent::AttentionCardSuperseded {
                card_id: card.card_id,
                brief_id: card.brief_id,
                proposal_round: card.proposal_round,
                superseded_at_ms: archived_at_ms,
            });
        }
        if newly_archived {
            events.push(HubEvent::BriefArchived {
                project_id: brief.project_id,
                brief_id: brief.brief_id.clone(),
                archived_at_ms,
                accepted_mode: None,
            });
        }
        self.publish(events).await;
        Ok(ArchiveBriefReply {
            brief_id: brief.brief_id,
            archived_at_ms,
        })
    }

    async fn retry_worktree_cleanup(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let targets = self.db.worktree_cleanup_targets(&card.card_id).await?;
        let resolved_at_ms = now_ms();
        let resolved = self
            .db
            .resolve_attention_card(resolution, resolved_at_ms)
            .await?;
        if !resolved {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(AttentionStatus::Resolved),
            });
        }
        if let Some(project) = self.db.project(&card.project_id).await? {
            if let Some(worker_id) = project.worker_id {
                self.gateway
                    .enqueue_command(
                        &worker_id,
                        Some(&card.project_id),
                        HubCommand::RetryWorktreeCleanup(RetryWorktreeCleanupCommand {
                            project_id: card.project_id.clone(),
                            brief_id: card.brief_id.clone(),
                            target_paths: targets.target_paths,
                            target_branches: targets.target_branches,
                        }),
                    )
                    .await?;
            }
        }
        Ok(vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }])
    }

    async fn dismiss_worktree_cleanup(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let resolved_at_ms = now_ms();
        let resolved = self
            .db
            .resolve_attention_card(resolution, resolved_at_ms)
            .await?;
        if !resolved {
            return Err(HubError::CardNotOpen {
                card_id: card.card_id.clone(),
                status: status_name(AttentionStatus::Resolved),
            });
        }
        Ok(vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }])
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
            self.ensure_card_brief_not_archived(&card).await?;
            if card.status != AttentionStatus::Open {
                // Another driver resolved it between the inbox read and this one: skip, don't fail.
                continue;
            }
            let resolution = self.resolution_for(&card, &single, commander)?;
            let option_id = resolution.chosen_option_id.clone().unwrap_or_default();
            if !is_batchable(&card) || option_id == CARD_OPTION_REPLY_UNMANAGED_PI {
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
                if card.answer_to.is_some() {
                    self.reply_to_worker(card, resolution).await?;
                }
                events.push(HubEvent::AttentionCardResolved {
                    card_id: card.card_id.clone(),
                    card_kind: card.kind,
                    resolution: resolution.clone(),
                });
            }
            events.extend(recorded.frames);
            self.publish(events).await;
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

    /// Atomically dismiss all open pure notice cards matching `request` across projects.
    ///
    /// Only cards passing [`is_pure_dismissable_notice`] are ever resolved; alerts, `pi` reply
    /// cards, and all workflow/question cards are strictly skipped even when listed in `card_ids`.
    pub async fn dismiss_notices(
        &self,
        request: &DismissNoticesRequest,
        commander: &str,
    ) -> Result<DismissNoticesReply, HubError> {
        let resolved_at_ms = now_ms();
        let open_cards = self.db.open_attention_cards().await?;
        let targets: Vec<(AttentionCard, AttentionResolution)> = open_cards
            .into_iter()
            .filter(is_pure_dismissable_notice)
            .filter(|card| match request.project_id.as_deref() {
                Some(project_id) => card.project_id == project_id,
                None => true,
            })
            .filter(|card| match request.card_ids.as_deref() {
                Some(card_ids) => card_ids.iter().any(|id| id == &card.card_id),
                None => true,
            })
            .map(|card| {
                let resolution = AttentionResolution {
                    card_id: card.card_id.clone(),
                    answer_to: card.answer_to.clone(),
                    tier2_approval: None,
                    resolution_kind: AttentionResolutionKind::Resolved,
                    chosen_option_id: Some(CARD_OPTION_DISMISS_NOTICE.to_string()),
                    open_question_answers: Vec::new(),
                    note: String::new(),
                    resolved_by: commander.to_string(),
                    resolved_at_ms,
                };
                (card, resolution)
            })
            .collect();

        if targets.is_empty() {
            return Ok(DismissNoticesReply {
                resolved_card_ids: Vec::new(),
            });
        }

        let resolutions: Vec<AttentionResolution> = targets
            .iter()
            .map(|(_, resolution)| resolution.clone())
            .collect();
        let empty: Vec<TicketTransition<'_>> = Vec::new();
        self.db
            .resolve_attention_cards_resuming_tickets(&resolutions, resolved_at_ms, &empty)
            .await?;

        let mut events = Vec::with_capacity(targets.len());
        let mut resolved_card_ids = Vec::with_capacity(targets.len());
        for (card, resolution) in &targets {
            resolved_card_ids.push(card.card_id.clone());
            events.push(HubEvent::AttentionCardResolved {
                card_id: card.card_id.clone(),
                card_kind: card.kind,
                resolution: resolution.clone(),
            });
        }
        self.publish(events).await;

        Ok(DismissNoticesReply { resolved_card_ids })
    }

    // -- internals ---------------------------------------------------------

    /// A [`WorkflowEngine`] step, plus the frames it implies.
    async fn decide_stage2(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let reply = self.engine.decide(resolution).await?;

        // `RejectAndReExplore` and `RefineMcpSolution` supersede the card (`AttentionStatus::Superseded`)
        // via `advance_stage2_round`; `resolve_card` emits `AttentionCardSuperseded` for them, so
        // do not emit a duplicate `AttentionCardResolved` for the same card.
        let mut events = Vec::new();
        if !matches!(
            reply.decision,
            Some(Stage2Decision::RejectAndReExplore | Stage2Decision::RefineMcpSolution)
        ) {
            events.push(HubEvent::AttentionCardResolved {
                card_id: card.card_id.clone(),
                card_kind: card.kind,
                resolution: resolution.clone(),
            });
        }
        if let Some(opened) = reply.card {
            events.push(HubEvent::AttentionCardCreated { card: opened });
        }
        // A Stage 2.2 refinement or MCP retry leaves a `solution-mcp` job in flight.
        self.engine.spawn_driver(reply.step);
        Ok(events)
    }

    /// The Hub records the Commander's answer and hands it to the Worker.
    async fn reply(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let resumed = self.scheduler.record_resolution(card, resolution).await?;
        if card.answer_to.is_some() {
            self.reply_to_worker(card, resolution).await?;
        }
        let mut events = vec![HubEvent::AttentionCardResolved {
            card_id: card.card_id.clone(),
            card_kind: card.kind,
            resolution: resolution.clone(),
        }];
        events.extend(resumed);
        Ok(events)
    }

    /// Resolve an `UnmanagedInteractiveIdle` card for `pi` by enqueuing `InjectFeedback`.
    async fn reply_unmanaged_pi(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<Vec<HubEvent>, HubError> {
        let message = resolution.note.trim();
        if message.is_empty() {
            return Err(HubError::InvalidRequest(
                "reply note must not be empty".to_string(),
            ));
        }
        let session_id = card.session_id.as_deref().ok_or_else(|| {
            HubError::InvalidRequest("idle card is missing session_id".to_string())
        })?;
        let session = self
            .db
            .agent_session(session_id)
            .await?
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))?;
        if session.ended_at_ms.is_some() {
            return Err(HubError::SessionEnded(session.session_id));
        }
        if session.agent_kind != Some(AgentRuntimeKind::Pi) {
            return Err(HubError::SessionNotManaged(session.session_id));
        }
        let resumed = self.scheduler.record_resolution(card, resolution).await?;
        self.gateway
            .enqueue_command(
                &session.worker_id,
                None,
                HubCommand::InjectFeedback(InjectFeedbackCommand {
                    session_id: session.session_id,
                    message: message.to_string(),
                }),
            )
            .await?;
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
    /// ADR-0013: a `Tier2ApprovalGate` card carrying `answer_to.ask_id = Some(gate_id)` receives a
    /// `DecisionReply` addressed to that exact `gate_id`, waking the held `/ipc/v1/tier2/gate-check`
    /// request in place (while Escalation Resume remains the fallback if `gate-check` timed out or
    /// the Worker restarted). A legacy `Tier2ApprovalGate` without an `ask_id` skips
    /// `DecisionReply` so it can never misdeliver into an unrelated `/ipc/v1/human/ask`.
    async fn reply_to_worker(
        &self,
        card: &AttentionCard,
        resolution: &AttentionResolution,
    ) -> Result<(), HubError> {
        let _ = (card, resolution);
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
        let is_custom_decision_question = option_id == CARD_OPTION_CUSTOM_DECISION
            && matches!(
                card.kind,
                AttentionKind::Stage3BlockedQuestion | AttentionKind::UnmanagedHumanQuestion
            );
        let note = if is_custom_decision_question {
            let trimmed = request.note.trim();
            if trimmed.is_empty() {
                return Err(HubError::InvalidRequest(
                    "custom_decision requires a non-empty note".to_string(),
                ));
            }
            trimmed.to_string()
        } else {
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
            request.note.clone()
        };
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
            note,
            resolved_by: commander.to_string(),
            resolved_at_ms: now_ms(),
        })
    }

    /// Reject mutating/dispatching actions on cards bound to a soft-archived brief,
    /// keeping `WorktreeCleanupFailed` archive-exempt (`ADR-0024`).
    async fn ensure_card_brief_not_archived(&self, card: &AttentionCard) -> Result<(), HubError> {
        if card.kind == AttentionKind::WorktreeCleanupFailed {
            return Ok(());
        }
        if let Some(brief_id) = card.brief_id.as_deref() {
            if let Some(brief) = self.db.brief(brief_id).await? {
                ensure_brief_not_archived(&brief)?;
            }
        }
        Ok(())
    }

    /// Reject mutating/dispatching actions on sessions linked to a soft-archived brief.
    async fn ensure_session_brief_not_archived(&self, session_id: &str) -> Result<(), HubError> {
        let brief_id = match self.db.brief_id_for_session(session_id).await? {
            Some(id) => Some(id),
            None => managed_session_brief_id(session_id).map(str::to_string),
        };
        if let Some(brief_id) = brief_id {
            if let Some(brief) = self.db.brief(&brief_id).await? {
                ensure_brief_not_archived(&brief)?;
            }
        }
        Ok(())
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
        let brief_id = stage2_brief_id(event);
        let before = match brief_id {
            Some(brief_id) => self.db.brief(brief_id).await?,
            None => None,
        };

        let reply = self.engine.apply_event(event).await?;
        let mut events = Vec::new();
        if let Some(card) = reply.card {
            events.push(HubEvent::AttentionCardCreated { card });
        }
        if let Some(brief_id) = brief_id {
            events.extend(self.substate_change(before, brief_id).await?);
        }
        self.publish(events).await;
        self.engine.spawn_driver(reply.step);
        Ok(())
    }

    /// The frozen ticket graph of every brief the open cards belong to.
    async fn ticket_graphs(
        &self,
        cards: &[AttentionCard],
    ) -> Result<BTreeMap<String, TicketGraph>, HubError> {
        let briefs: BTreeSet<&str> = cards
            .iter()
            .filter_map(|card| card.brief_id.as_deref())
            .collect();
        let mut graphs = BTreeMap::new();
        for brief_id in briefs {
            let tickets = tickets_for_brief(&self.db, brief_id).await?;
            if tickets.is_empty() {
                continue;
            }
            graphs.insert(brief_id.to_string(), ticket_graph(&tickets));
        }
        Ok(graphs)
    }

    /// Score any newly created cards with [`AttentionRanker`] and publish every frame of `events`.
    async fn publish(&self, events: Vec<HubEvent>) {
        let created_cards: Vec<AttentionCard> = events
            .iter()
            .filter_map(|event| match event {
                HubEvent::AttentionCardCreated { card } => Some(card.clone()),
                _ => None,
            })
            .collect();
        let graphs = if created_cards.is_empty() {
            BTreeMap::new()
        } else {
            self.ticket_graphs(&created_cards).await.unwrap_or_default()
        };
        let scored_at_ms = now_ms();

        for event in events {
            let event = match event {
                HubEvent::AttentionCardCreated { card } => HubEvent::AttentionCardCreated {
                    card: self.ranker.score_card(card, &graphs, scored_at_ms),
                },
                other => other,
            };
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

/// Whether an error encountered while applying an ingested Worker event is permanent (poison)
/// and should be dead-lettered after logging once instead of retried forever on every heartbeat.
fn is_permanent_apply_error(err: &HubError) -> bool {
    matches!(
        err,
        HubError::UnknownBrief(_)
            | HubError::UnknownProject(_)
            | HubError::ReportMismatch { .. }
            | HubError::Report(_)
            | HubError::AcceptanceNotReady { .. }
            | HubError::BundleMismatch { .. }
            | HubError::Transition(_)
            | HubError::Stage2(_)
            | HubError::Dag(_)
            | HubError::UnknownTicket(_)
    )
}

/// The requirement a Stage 2 event names, when it names one.
fn stage2_brief_id(event: &WorkerEvent) -> Option<&str> {
    match event {
        WorkerEvent::Stage2ExploreCompleted(event) => Some(event.brief_id.as_str()),
        WorkerEvent::Stage2GrillTurnCompleted(event) => Some(event.brief_id.as_str()),
        WorkerEvent::Stage2WrapUpCompleted(event) => Some(event.brief_id.as_str()),
        WorkerEvent::Stage2CompareCompleted(event) => Some(event.brief_id.as_str()),
        WorkerEvent::Stage2Failed(event) => Some(event.brief_id.as_str()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Unauthenticated `GET /health`: liveness/readiness check for proxies, containers, and operators.
pub async fn health_route(State(state): State<AppState>) -> Response {
    match state.db.journal_mode().await {
        Ok(_) => (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response(),
        Err(error) => {
            eprintln!("panel-hub: /health db check failed: {error}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "unhealthy" })),
            )
                .into_response()
        }
    }
}

fn round_outcome(brief: &BriefRow, round: u32) -> RoundOutcome {
    if round < brief.active_round {
        RoundOutcome::Superseded
    } else if brief.stage2_substate == Stage2SubState::SpecFrozen {
        RoundOutcome::Frozen
    } else if brief.stage == WorkflowStage::Cancelled {
        RoundOutcome::Cancelled
    } else {
        RoundOutcome::InFlight
    }
}

fn round_response_from_row(round: Stage2RoundRow) -> RoundResponse {
    let domain_doc_draft = round.domain_doc_draft.or_else(|| {
        round
            .comparison_report
            .as_ref()
            .and_then(|r| r.domain_doc_draft.clone())
    });
    RoundResponse {
        round: round.round,
        head_commit_sha: round.head_commit_sha,
        has_worker_proposal: round.worker_proposal.is_some(),
        mcp_task_id: round.mcp_task_id,
        has_mcp_proposal: round.mcp_proposal.is_some(),
        comparison_report: round.comparison_report,
        grill_round: round.grill_round,
        grill_questions: round.grill_questions,
        grill_ledger: round.grill_ledger,
        domain_doc_draft,
        chat_turns: round.chat_turns,
        spec_snapshot: round.spec_snapshot,
    }
}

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

/// `PATCH /api/v1/projects/{project_id}`: rebind an existing project to another live Worker.
pub async fn update_project_route(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    _session: WebSession,
    Json(request): Json<UpdateProjectRequest>,
) -> Result<Json<ProjectResponse>, WebError> {
    let project = state
        .web
        .rebind_project(&project_id, &request.worker_id)
        .await?;
    Ok(Json(project))
}

/// `GET /api/v1/sessions`: live agent sessions snapshot from `agent_sessions`.
pub async fn list_sessions_route(
    State(state): State<AppState>,
    Query(query): Query<SessionListQuery>,
    _session: WebSession,
) -> Result<Json<SessionListResponse>, WebError> {
    let sessions = state.web.sessions(query.worker_id.as_deref()).await?;
    Ok(Json(SessionListResponse { sessions }))
}

/// `POST /api/v1/sessions/{session_id}/abort`: enqueue `HubCommand::AbortSession` for a managed session.
pub async fn abort_session_route(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    _session: WebSession,
    body: Option<Json<AbortSessionRequest>>,
) -> Result<Json<SessionActionReply>, WebError> {
    let reason = body.and_then(|Json(req)| req.reason);
    let reply = state
        .web
        .abort_session(&session_id, reason.as_deref())
        .await?;
    Ok(Json(reply))
}

/// `POST /api/v1/sessions/{session_id}/feedback`: enqueue `HubCommand::InjectFeedback` for a
/// managed session; rejects unmanaged sessions with `409`.
pub async fn inject_feedback_route(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    _session: WebSession,
    Json(request): Json<InjectFeedbackRequest>,
) -> Result<Json<SessionActionReply>, WebError> {
    let reply = state
        .web
        .inject_feedback(&session_id, &request.message)
        .await?;
    Ok(Json(reply))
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

/// `POST /api/v1/projects/{project_id}/inspect`: trigger a project health inspection & baseline scan.
pub async fn inspect_project_route(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    _session: WebSession,
) -> Result<(StatusCode, Json<InspectProjectReply>), WebError> {
    let reply = state.web.inspect_project(&project_id).await?;
    Ok((StatusCode::ACCEPTED, Json(reply)))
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
    if let Some(project) = state
        .db
        .project(&project_id)
        .await
        .map_err(HubError::from)?
    {
        if project.is_anonymous {
            return Err(WebError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "anonymous_project_cannot_host_briefs",
                "Anonymous Project cannot host RequirementBrief workflows",
            ));
        }
    }
    let reply = state
        .web
        .freeze_brief(&request.brief, &request.head_commit_sha)
        .await?;
    Ok((StatusCode::CREATED, Json(reply)))
}

/// `GET /api/v1/projects/{project_id}/briefs`: the project's briefs (unarchived by default;
/// pass `?include_archived=true` to include soft-archived briefs).
pub async fn list_briefs_route(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    Query(query): Query<ListBriefsQuery>,
    _session: WebSession,
) -> Result<Json<Vec<BriefSummary>>, WebError> {
    let briefs = state
        .web
        .project_briefs(&project_id, query.include_archived)
        .await?;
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

/// `GET /api/v1/briefs/{brief_id}/rounds`: all Stage 2 proposal rounds of one brief.
pub async fn brief_rounds_route(
    State(state): State<AppState>,
    Path(brief_id): Path<String>,
    _session: WebSession,
) -> Result<Json<RoundListResponse>, WebError> {
    Ok(Json(state.web.brief_rounds(&brief_id).await?))
}

/// `GET /api/v1/briefs/{brief_id}/rounds/{round}`: one historical or active Stage 2 round.
pub async fn brief_round_detail_route(
    State(state): State<AppState>,
    Path((brief_id, round)): Path<(String, u32)>,
    _session: WebSession,
) -> Result<Json<RoundResponse>, WebError> {
    match state.web.brief_round(&brief_id, round).await? {
        Some(row) => Ok(Json(row)),
        None => Err(WebError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("round {round} not found for brief {brief_id}"),
        )),
    }
}

/// `POST /api/v1/briefs/{brief_id}/spec-query`: dispatch a read-only `SpecQuery` `pi` session.
pub async fn spec_query_route(
    State(state): State<AppState>,
    Path(brief_id): Path<String>,
    _session: WebSession,
    Json(request): Json<PostSpecQueryRequest>,
) -> Result<(StatusCode, Json<SpecQueryAcceptedReply>), WebError> {
    let reply = state.web.run_spec_query(&brief_id, &request).await?;
    Ok((StatusCode::ACCEPTED, Json(reply)))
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

/// `DELETE /api/v1/attention-inbox/{card_id}`: remove a card from the Attention Inbox (and
/// optionally cancel its owning brief when `?cancel_brief=true`).
pub async fn delete_card_route(
    State(state): State<AppState>,
    Path(card_id): Path<String>,
    Query(query): Query<DeleteCardQuery>,
    _session: WebSession,
) -> Result<Json<DeleteCardReply>, WebError> {
    if query.cancel_brief {
        let card = state
            .db
            .attention_card(&card_id)
            .await
            .map_err(HubError::from)?
            .ok_or_else(|| HubError::UnknownCard(card_id.clone()))?;
        if let Some(brief_id) = card.brief_id.as_deref() {
            let _ = state.web.cancel_brief(brief_id).await?;
            return Ok(Json(DeleteCardReply {
                card_id,
                deleted: true,
            }));
        }
    }
    Ok(Json(state.web.delete_card(&card_id).await?))
}

/// `POST /api/v1/briefs/{brief_id}/cancel`: cancel an active requirement and tear down its
/// Worker worktrees/branch.
pub async fn cancel_brief_route(
    State(state): State<AppState>,
    Path(brief_id): Path<String>,
    _session: WebSession,
) -> Result<Json<CancelBriefReply>, WebError> {
    Ok(Json(state.web.cancel_brief(&brief_id).await?))
}

/// `POST /api/v1/briefs/{brief_id}/archive`: soft-archive a stopped requirement.
pub async fn archive_brief_route(
    State(state): State<AppState>,
    Path(brief_id): Path<String>,
    _session: WebSession,
) -> Result<Json<ArchiveBriefReply>, WebError> {
    Ok(Json(state.web.archive_brief(&brief_id).await?))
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

/// `POST /api/v1/attention-inbox/dismiss-notices`: bulk-dismiss pure notice cards across projects.
pub async fn dismiss_notices_route(
    State(state): State<AppState>,
    session: WebSession,
    body: Option<Json<DismissNoticesRequest>>,
) -> Result<Json<DismissNoticesReply>, WebError> {
    let request = body.map(|Json(req)| req).unwrap_or_default();
    Ok(Json(
        state
            .web
            .dismiss_notices(&request, &session.username)
            .await?,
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
            HubError::InvalidRequest(_) => {
                Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
            }
            HubError::UnknownCard(_)
            | HubError::UnknownBrief(_)
            | HubError::UnknownProject(_)
            | HubError::UnknownWorker(_)
            | HubError::UnknownTicket(_)
            | HubError::UnknownSession(_)
            | HubError::UnknownBatch(_)
            | HubError::MissingAcceptanceBundle(_)
            | HubError::MissingRoundArtifact { .. } => {
                Self::new(StatusCode::NOT_FOUND, "not_found", message)
            }
            HubError::BriefArchived { .. } => {
                Self::new(StatusCode::CONFLICT, "brief_archived", message)
            }
            HubError::CardNotOpen { .. }
            | HubError::StaleRound { .. }
            | HubError::AcceptanceNotReady { .. }
            | HubError::DecisionNotOwned { .. }
            | HubError::UnboundProject(_)
            | HubError::AnonymousProject(_)
            | HubError::Stage2SessionNotRetryable { .. }
            | HubError::DuplicateBrief(_)
            | HubError::BriefNotArchivable { .. }
            | HubError::SessionNotManaged(_)
            | HubError::SessionEnded(_) => Self::new(StatusCode::CONFLICT, "conflict", message),
            HubError::Db(DbError::WorkerRevoked { .. }) => {
                Self::new(StatusCode::CONFLICT, "worker_revoked", message)
            }
            HubError::Db(DbError::Sql(sql_err))
                if sql_err
                    .as_database_error()
                    .is_some_and(|db_err| db_err.message().contains("briefs.brief_id")) =>
            {
                Self::new(
                    StatusCode::CONFLICT,
                    "duplicate_brief",
                    "brief already exists",
                )
            }
            HubError::Stage2EngineUnavailable => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "stage2_engine_unavailable",
                message,
            ),
            HubError::UnknownCardOption { .. }
            | HubError::UnansweredOpenQuestions { .. }
            | HubError::MissingDecisionNote { .. }
            | HubError::ReportMismatch { .. }
            | HubError::BundleMismatch { .. }
            | HubError::Dag(_)
            | HubError::Stage2(_)
            | HubError::Transition(_)
            | HubError::Report(_) => {
                Self::new(StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", message)
            }
            // Storage and transport faults stay server-side: their text can name tables and paths.
            HubError::Db(_)
            | HubError::Gateway(_)
            | HubError::McpTransport { .. }
            | HubError::McpRefused { .. }
            | HubError::McpJobFailed { .. }
            | HubError::McpTimeout { .. } => Self::internal(err),
        }
    }
}

impl From<crate::db::TicketRow> for TicketResponse {
    fn from(row: crate::db::TicketRow) -> Self {
        TicketResponse {
            ticket_id: row.ticket_id,
            status: row.status,
            depends_on: row.depends_on,
            spec: row.spec,
            retry_count: row.retry_count,
            integration_commit_sha: row.integration_commit_sha,
        }
    }
}

/// The dependency graph of a brief's projected tickets (`tickets_for_brief`), shared by the
/// Stage 3 question path and the inbox ranker so both read the same `(ticket_id, depends_on)`
/// edges.
fn ticket_graph(tickets: &[TicketResponse]) -> TicketGraph {
    TicketGraph::from_dependencies(
        tickets
            .iter()
            .map(|ticket| (ticket.ticket_id.clone(), ticket.depends_on.clone())),
    )
}

/// The Stage 3 ticket projection of one brief: its `tickets` rows when the freeze path
/// instantiated them, else — for grill-frozen briefs (ADR-0020) — the `spec_snapshot` +
/// implement-flow ledger synthesis. Every read path that needs "the tickets of this brief"
/// goes through here, so both freeze paths stay indistinguishable downstream.
async fn tickets_for_brief(
    db: &crate::db::Db,
    brief_id: &str,
) -> Result<Vec<TicketResponse>, HubError> {
    let stored = db.tickets(brief_id).await?;
    if !stored.is_empty() {
        return Ok(stored.into_iter().map(TicketResponse::from).collect());
    }
    let active_round = db
        .brief(brief_id)
        .await?
        .map(|brief| brief.active_round)
        .unwrap_or(1);
    let round = db.stage2_round(brief_id, active_round).await?;
    let ledger = db.implement_flow_ledger(brief_id).await?;
    Ok(tickets_from_spec_snapshot(
        brief_id,
        round.as_ref(),
        ledger.as_ref(),
    ))
}

/// Reject mutating/dispatching operations targeting a soft-archived brief.
fn ensure_brief_not_archived(brief: &BriefRow) -> Result<(), HubError> {
    if brief.archived_at_ms.is_some() {
        return Err(HubError::BriefArchived {
            brief_id: brief.brief_id.clone(),
        });
    }
    Ok(())
}

/// Extract a candidate `brief_id` from a managed session id convention.
fn managed_session_brief_id(session_id: &str) -> Option<&str> {
    if let Some(brief_id) = session_id
        .strip_prefix("implement-flow-")
        .or_else(|| session_id.strip_prefix("conflict-resolution-"))
    {
        return (!brief_id.is_empty()).then_some(brief_id);
    }
    if let Some(rest) = session_id
        .strip_prefix("stage2-grill-")
        .or_else(|| session_id.strip_prefix("stage2-explore-"))
        .or_else(|| session_id.strip_prefix("stage2-compare-"))
    {
        if let Some((brief_id, round)) = rest.rsplit_once("-r") {
            if !brief_id.is_empty()
                && !round.is_empty()
                && round.bytes().all(|b| b.is_ascii_digit())
            {
                return Some(brief_id);
            }
        }
    }
    None
}

/// Normalize a ticket identifier (`"#01"` / `" 01 "` -> `"01"`) for snapshot/ledger matching.
fn normalize_ticket_id(raw: &str) -> &str {
    raw.trim().trim_start_matches('#')
}

/// Synthesizes the Stage 3 ticket projection for a brief frozen through the conversational
/// Stage 2 (`ADR-0020`): the snapshot carries the parsed issue summaries (titles, `blocked_by`)
/// and the implement-flow ledger carries live status per ticket id.
fn tickets_from_spec_snapshot(
    brief_id: &str,
    round: Option<&Stage2RoundRow>,
    ledger: Option<&ImplementFlowLedgerSnapshot>,
) -> Vec<TicketResponse> {
    let Some(snapshot) = round.and_then(|row| row.spec_snapshot.as_ref()) else {
        return Vec::new();
    };
    let ledger_statuses: BTreeMap<&str, &str> = ledger
        .map(|ledger| {
            ledger
                .tickets
                .iter()
                .map(|ticket| {
                    (
                        normalize_ticket_id(&ticket.ticket_id),
                        ticket.status.as_str(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    snapshot
        .tickets
        .iter()
        .map(|ticket| {
            let depends_on: Vec<String> = ticket
                .blocked_by
                .iter()
                .map(|token| normalize_ticket_id(token).to_string())
                .filter(|token| {
                    !token.is_empty()
                        && token != "无"
                        && token != "—"
                        && token != "-"
                        && !token.eq_ignore_ascii_case("none")
                })
                .collect();
            let status = ledger_statuses
                .get(normalize_ticket_id(&ticket.number))
                .copied()
                .map(ticket_status_from_ledger)
                .unwrap_or(TicketStatus::Pending);
            TicketResponse {
                ticket_id: ticket.number.clone(),
                status,
                depends_on: depends_on.clone(),
                spec: TicketSpec {
                    brief_id: brief_id.to_string(),
                    ticket_id: ticket.number.clone(),
                    title: ticket.title.clone(),
                    objective: ticket.title.clone(),
                    depends_on,
                    owned_paths: Vec::new(),
                    shared_readonly_paths: Vec::new(),
                    verify_cmds: Vec::new(),
                    acceptance_criteria: Vec::new(),
                    integration_branch: snapshot.integration_branch.clone(),
                    max_verify_retries: 0,
                },
                retry_count: 0,
                integration_commit_sha: None,
            }
        })
        .collect()
}

/// Maps an implement-flow ledger ticket status string onto the Stage 3 ticket lifecycle.
fn ticket_status_from_ledger(status: &str) -> TicketStatus {
    match status.trim().to_ascii_lowercase().as_str() {
        "done" | "resolved" | "succeeded" => TicketStatus::Succeeded,
        "running" | "claimed" | "in_progress" => TicketStatus::Running,
        "blocked" | "paused" | "escalated" => TicketStatus::Blocked,
        "failed" | "cancelled" => TicketStatus::Failed,
        _ => TicketStatus::Pending,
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
        state: AppState,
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
            state,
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

    fn question(brief_id: &str, ticket_id: &str, options: &[&str]) -> WorkerEvent {
        WorkerEvent::HumanDecisionRequested(HumanDecisionRequestedEvent {
            project_id: None,
            brief_id: Some(brief_id.to_string()),
            session_id: format!("sess-{ticket_id}"),
            ask_id: format!("ask-{ticket_id}"),
            ticket_id: ticket_id.to_string(),
            agent_kind: None,
            session_cwd: None,
            session_label: None,
            question: "Should the next ticket reuse the existing glob helper?".to_string(),
            options: options.iter().map(ToString::to_string).collect(),
            recommended_option: options.first().copied().unwrap_or_default().to_string(),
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

        async fn delete_json(&self, uri: &str) -> (StatusCode, Value) {
            let request = with_csrf(
                with_session(empty_request("DELETE", uri), &self.cookie),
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

        fn resumed(commands: &[HubCommand]) -> Vec<(String, Option<AttentionResolution>)> {
            commands
                .iter()
                .filter_map(|command| match command {
                    HubCommand::DispatchImplementFlow(command) => {
                        Some((command.brief_id.clone(), command.resume.clone()))
                    }
                    _ => None,
                })
                .collect()
        }

        /// Poll and return only the prepared branches.
        async fn polled_prepared_branches(
            &self,
        ) -> Vec<(String, String, Option<AttentionResolution>)> {
            Self::prepared_branches(&self.poll().await)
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
            self.reconcile_with(Vec::new()).await
        }

        /// [`Self::reconcile`] with the Worker's restart-reconcile sealed-brief report.
        async fn reconcile_with(&self, sealed: Vec<String>) -> (StatusCode, Value) {
            let snapshot = panel_protocol::wire::ReconcileSnapshot {
                worker_id: self.worker_id.clone(),
                reported_seq_id: self.seq.get(),
                last_ack_seq_id: 0,
                active_sessions: Vec::new(),
                implement_flow_sealed_briefs: sealed,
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

        fn prepared_branches(
            commands: &[HubCommand],
        ) -> Vec<(String, String, Option<AttentionResolution>)> {
            commands
                .iter()
                .filter_map(|command| match command {
                    HubCommand::PrepareImplementFlowBranch(c) => Some((
                        c.brief_id.clone(),
                        c.integration_branch.clone(),
                        c.resolution.clone(),
                    )),
                    _ => None,
                })
                .collect()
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
                    Some("dispatch_stage2_grill" | "dispatch_explore")
                ),
                "freezing queues the round-1 exploration: {body}"
            );

            let commands = self.poll().await;
            assert!(
                commands.iter().any(|command| matches!(
                    command,
                    HubCommand::DispatchStage2Grill(command)
                        if command.brief.brief_id == brief.brief_id && command.proposal_round == 1
                ) || matches!(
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
                    grill_questions: vec![],
                    exposed_files: vec![],
                    domain_doc_draft: None,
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
            report.execution_plan.brief_id = brief.brief_id.clone();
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

        /// A second connection to the harness's database, for asserting persisted state the
        /// API surface hides (e.g. a superseded card's status).
        async fn db(&self) -> Db {
            Db::open(self._dir.path().join("panel-hub.sqlite3"))
                .await
                .expect("open database")
        }

        /// Every open `stage4_sign_off` card id of `brief_id`, as the inbox shows them.
        async fn open_sign_offs(&self, brief_id: &str) -> Vec<String> {
            self.inbox().await["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .filter(|card| card["kind"] == "stage4_sign_off" && card["brief_id"] == brief_id)
                .filter_map(|card| card["card_id"].as_str().map(str::to_string))
                .collect()
        }

        /// The sanitized sign-off package a Worker uploads for `brief`.
        fn bundle(&self, brief: &RequirementBrief, head_commit_sha: &str) -> AcceptanceBundle {
            AcceptanceBundle {
                project_id: brief.project_id.clone(),
                brief_id: brief.brief_id.clone(),
                head_commit_sha: head_commit_sha.to_string(),
                integration_branch: integration_branch(&brief.brief_id),
                previous_head_commit_sha: None,
                head_change_files: Vec::new(),
                file_diffs: vec![FileDiffSummary {
                    path: "<REPO_ROOT>/crates/panel-hub/src/db.rs".to_string(),
                    additions: 320,
                    deletions: 4,
                }],
                contract_diffs: vec![],
                ticket_reports: ["T1", "T2", "T3", "T4"]
                    .into_iter()
                    .map(|id| verify_report(id, VerifyPhase::PhaseB))
                    .collect(),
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

        /// Emit a `Stage3BlockedQuestion` for `T1` of `self.brief`; the card it opens stays open.
        async fn t1_asks(&self, options: &[&str]) -> String {
            self.publish(vec![question(&self.brief.brief_id, "T1", options)])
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
    async fn approving_the_spec_gate_freezes_the_dag_and_dispatches_prepare_branch() {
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

        // The Worker's next poll carries `PrepareImplementFlowBranch` with the adjusted plan.
        let commands = h.poll().await;
        let prep = commands
            .iter()
            .find_map(|c| match c {
                HubCommand::PrepareImplementFlowBranch(p) => Some(p),
                _ => None,
            })
            .expect("freeze_spec enqueues PrepareImplementFlowBranch");
        assert_eq!(prep.project_id, h.project_id);
        assert_eq!(prep.brief_id, h.brief.brief_id);
        assert_eq!(prep.integration_branch, "panel/brief-stage2/integration");
        assert_eq!(prep.target_branch, DEFAULT_TARGET_BRANCH);
        assert_eq!(prep.execution_plan.tickets.len(), 3);
        assert!(prep.resolution.is_none());

        // The brief transitioned to `Implement` and persisted the adjusted 3-ticket DAG.
        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["brief"]["stage"], json!("implement"));
        assert_eq!(detail["tickets"].as_array().expect("tickets").len(), 3);

        // The gate is gone from the inbox: the decision was taken.
        assert!(
            !h.inbox().await["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .any(|card| card["card_id"] == json!(card_id)),
            "a resolved card leaves the inbox"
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

    // -- criterion 2: PreFlightDirtyTree & ImplementFlow -------------------

    #[tokio::test]
    async fn a_retried_event_batch_advances_a_stage_once() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        let snapshot = panel_protocol::domain::ImplementFlowLedgerSnapshot {
            brief_id: h.brief.brief_id.clone(),
            state: panel_protocol::domain::ImplementFlowRunState::Running,
            integration_branch: "panel/brief-stage2/integration".to_string(),
            final_review_status: Some("pending".to_string()),
            tickets: vec![],
            active_summary: "Running wave 1".to_string(),
            notes_excerpt: String::new(),
            acceptance_guide_excerpt: String::new(),
            acceptance_gate: None,
            updated_at_ms: now_ms(),
        };
        let walk: Vec<WorkerEventEnvelope> = vec![
            h.envelope(WorkerEvent::ImplementFlowLedgerUpdated(
                ImplementFlowLedgerUpdatedEvent {
                    project_id: h.project_id.clone(),
                    snapshot: snapshot.clone(),
                },
            )),
            h.envelope(WorkerEvent::ImplementFlowCompleted(
                ImplementFlowCompletedEvent {
                    project_id: h.project_id.clone(),
                    brief_id: h.brief.brief_id.clone(),
                    integration_branch: "panel/brief-stage2/integration".to_string(),
                    head_commit_sha: "land-t1".to_string(),
                    snapshot,
                },
            )),
        ];
        let first = h.post_batch(walk.clone()).await;
        assert_eq!(first.applied_seq_ids.len(), 2);
        let retried = h.post_batch(walk).await;
        assert!(retried.applied_seq_ids.is_empty(), "{retried:?}");
        assert_eq!(retried.ignored_seq_ids.len(), 2);
    }

    // -- criterion 3: Stage 4 ----------------------------------------------

    #[tokio::test]
    async fn the_acceptance_bundle_opens_the_stage4_sign_off_and_its_resolution_lands_the_branch() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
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
        let option_ids: Vec<&str> = sign_off["options"]
            .as_array()
            .expect("options")
            .iter()
            .filter_map(|o| o["option_id"].as_str())
            .collect();
        assert_eq!(
            option_ids,
            vec![
                CARD_OPTION_ACCEPT_AND_MERGE,
                CARD_OPTION_ACCEPT_AND_TAG,
                CARD_OPTION_STAGE4_REJECT_AND_REWORK,
            ]
        );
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

    /// Ticket 02: while the brief is in `Accept`, a re-offered bundle with a changed head
    /// replaces the stored bundle, supersedes the old sign-off card, and opens a fresh one
    /// showing `old head → new head`. A same-head replay stays idempotent (no new card).
    #[tokio::test]
    async fn a_new_head_bundle_in_accept_supersedes_the_old_sign_off_and_opens_a_new_one() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "old-head"),
            },
        )])
        .await;
        let old_card = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        let mut new_bundle = h.bundle(&h.brief, "new-head");
        new_bundle.previous_head_commit_sha = Some("old-head".to_string());
        new_bundle.head_change_files = vec![
            FileDiffSummary {
                path: "<REPO_ROOT>/crates/panel-worker/src/daemon.rs".to_string(),
                additions: 40,
                deletions: 6,
            },
            FileDiffSummary {
                path: "<REPO_ROOT>/docs/STATUS.md".to_string(),
                additions: 12,
                deletions: 2,
            },
        ];

        let re_offered = h
            .publish(vec![WorkerEvent::AcceptanceBundleReady(
                AcceptanceBundleReadyEvent {
                    bundle: new_bundle.clone(),
                },
            )])
            .await;
        assert_eq!(
            re_offered.applied_seq_ids.len(),
            1,
            "the re-offer is ingested like any other event: {re_offered:?}"
        );

        // The stored bundle is the new one.
        let (status, body) = h
            .get_json(&format!(
                "/api/v1/briefs/{}/acceptance-bundle",
                h.brief.brief_id
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["bundle"]["head_commit_sha"], "new-head", "{body}");

        // The old card is superseded — not resolved — so it left the inbox as stale evidence.
        let db = h.db().await;
        let old = db
            .attention_card(&old_card)
            .await
            .expect("read the old card")
            .expect("the old card still exists");
        assert_eq!(old.status, AttentionStatus::Superseded);

        let open = h.open_sign_offs(&h.brief.brief_id).await;
        assert_eq!(open.len(), 1, "exactly one sign-off card stays open");
        assert_ne!(open[0], old_card, "a new card replaced the old one");
        let db = h.db().await;
        let fresh = db
            .attention_card(&open[0])
            .await
            .expect("read the new card")
            .expect("the new card exists");
        assert!(
            fresh.question.contains("old-head") && fresh.question.contains("new-head"),
            "the card names both heads: {}",
            fresh.question
        );
        assert!(
            fresh.question.contains("2 changed file(s)"),
            "the card lists the old→new diff: {}",
            fresh.question
        );
        assert!(
            fresh.question.contains("daemon.rs") && fresh.question.contains("STATUS.md"),
            "the card lists the changed files: {}",
            fresh.question
        );
        assert!(
            fresh.question.contains("passed"),
            "the card carries the fresh acceptance verdict: {}",
            fresh.question
        );

        // The same head again: idempotent — no new card, bundle unchanged.
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent { bundle: new_bundle },
        )])
        .await;
        let still_open = h.open_sign_offs(&h.brief.brief_id).await;
        assert_eq!(
            still_open, open,
            "a same-head replay never opens a second sign-off card"
        );
    }

    /// Ticket 02: when everything that moved between the two heads is documentation, the
    /// re-sign-off card says so instead of listing a scary diff.
    #[tokio::test]
    async fn a_documentation_only_head_change_is_annotated_on_the_re_sign_off_card() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "old-head"),
            },
        )])
        .await;
        let _ = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        let mut new_bundle = h.bundle(&h.brief, "new-head");
        new_bundle.previous_head_commit_sha = Some("old-head".to_string());
        new_bundle.head_change_files = vec![FileDiffSummary {
            path: "<REPO_ROOT>/GLOSSARY.md".to_string(),
            additions: 5,
            deletions: 0,
        }];
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent { bundle: new_bundle },
        )])
        .await;

        let open = h.open_sign_offs(&h.brief.brief_id).await;
        assert_eq!(open.len(), 1);
        let db = h.db().await;
        let card = db
            .attention_card(&open[0])
            .await
            .expect("read the card")
            .expect("the card exists");
        assert!(
            card.question.contains("documentation-only"),
            "a docs-only diff is annotated: {}",
            card.question
        );
    }

    #[tokio::test]
    async fn a_sign_off_can_target_a_named_branch_and_archive_a_tag_instead_of_merging() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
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
        // Retired in ADR-0014 (`Tier2ApprovalRequested` removed); Ticket 03 refactors Stage 3.
        let _ = &h;

        // A Stage 4 sign-off is the slowest decision on the board, hence 0.2.
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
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
        // T2 and T3 each block only the sink. They are created milliseconds apart, so the wait-age
        // term is the only thing separating their scores.
        h.publish(vec![question(&h.brief.brief_id, "T2", &AGENT_OPTIONS)])
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        h.publish(vec![question(&h.brief.brief_id, "T3", &AGENT_OPTIONS)])
            .await;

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

        // Neither the Tier 2 gate nor the Stage 3 agent questions are pure notices, so ADR-0025
        // keeps every one of them out of Quick Batches.
        let batches = inbox["batches"].as_array().expect("batches");
        assert!(
            batches.is_empty(),
            "questions and gates are never grouped into a quick batch: {batches:?}"
        );
        for card in cards {
            assert!(
                card["batch_group_id"].is_null(),
                "non-notice card must never carry a batch_group_id: {card}"
            );
        }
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

        h.resolve_option(&card_id, AGENT_OPTIONS[0]).await;

        let commands = h.poll().await;
        let replies: Vec<AttentionResolution> = commands
            .iter()
            .filter_map(|command| match command {
                HubCommand::DecisionReply(command) => Some(command.resolutions.clone()),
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

        let resumed = Harness::resumed(&commands);
        assert_eq!(
            resumed.len(),
            1,
            "also enqueues Cold Resume DispatchImplementFlow"
        );
        assert_eq!(resumed[0].0, h.brief.brief_id);
        assert_eq!(
            resumed[0].1.as_ref().map(|r| r.card_id.as_str()),
            Some(card_id.as_str())
        );
    }

    /// An escalation answered after its orchestrator session ended or paused re-dispatches
    /// `DispatchImplementFlow` with `resume: Some(resolution)` (Cold Resume).
    #[tokio::test]
    async fn an_escalation_answered_after_its_session_ended_redispatches_implement_flow() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        assert_eq!(
            h.polled_prepared_branches().await,
            vec![(
                h.brief.brief_id.clone(),
                "panel/brief-stage2/integration".to_string(),
                None
            )],
        );

        // Turn-end pause fallback: empty session_id/ask_id and empty options.
        h.publish(vec![WorkerEvent::HumanDecisionRequested(
            HumanDecisionRequestedEvent {
                session_id: String::new(),
                ask_id: String::new(),
                project_id: None,
                brief_id: Some(h.brief.brief_id.clone()),
                ticket_id: String::new(),
                agent_kind: None,
                session_cwd: None,
                session_label: None,
                question: "How should we handle the auth edge case?".to_string(),
                options: vec![],
                recommended_option: String::new(),
                context: "ledger.md state=running, notes.md has blocker".to_string(),
            },
        )])
        .await;
        let card_id = h
            .open_card(&h.brief.brief_id, "stage3_blocked_question")
            .await;

        h.resolve_option(&card_id, "continue").await;
        let polled = h.poll().await;
        // No `answer_to` -> no `DecisionReply`, only Cold Resume `DispatchImplementFlow`.
        assert!(
            !polled
                .iter()
                .any(|c| matches!(c, HubCommand::DecisionReply(_))),
            "turn-end pause fallback without answer_to sends no DecisionReply: {polled:?}"
        );
        let resumed = Harness::resumed(&polled);
        assert_eq!(resumed.len(), 1, "{resumed:?}");
        assert_eq!(resumed[0].0, h.brief.brief_id);
        let answer = resumed[0]
            .1
            .as_ref()
            .expect("the resume re-dispatches with the Commander's answer");
        assert_eq!(answer.card_id, card_id);
        assert_eq!(answer.chosen_option_id.as_deref(), Some("continue"));
        assert_eq!(answer.note, "decided", "the note travels with the option");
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

        // Two more Stage 3 questions of the same shape must NOT form a Quick Batch (ADR-0025).
        h.publish(vec![question(&h.brief.brief_id, "T2", &AGENT_OPTIONS)])
            .await;
        h.publish(vec![question(&h.brief.brief_id, "T3", &AGENT_OPTIONS)])
            .await;
        let _ = h.post_batch(Vec::new()).await;
        assert!(
            h.inbox().await["batches"]
                .as_array()
                .expect("batches")
                .is_empty(),
            "Stage3BlockedQuestion cards must never be grouped into a Quick Batch"
        );

        // Two homogeneous pure notifications DO form one Quick Batch.
        for (idx, sess) in ["n1", "n2"].iter().enumerate() {
            h.publish(vec![WorkerEvent::UnmanagedNotificationRequested(
                UnmanagedNotificationRequestedEvent {
                    notification_id: format!("notif-{sess}"),
                    project_id: Some(h.project_id.clone()),
                    session_id: format!("sess-{sess}"),
                    agent_kind: Some(AgentRuntimeKind::OpenCode),
                    session_cwd: Some("/tmp/proj".to_string()),
                    session_label: Some((*sess).to_string()),
                    title: format!("Notice {idx}"),
                    message: "Background task finished".to_string(),
                    reported_at_ms: 1000 + idx as i64,
                },
            )])
            .await;
        }
        let inbox = h.inbox().await;
        let batch = inbox["batches"]
            .as_array()
            .expect("batches")
            .first()
            .expect("the two open notifications form one batch")
            .clone();
        let batch_group_id = batch["batch_group_id"]
            .as_str()
            .expect("group id")
            .to_string();
        assert_eq!(batch["kind"], "unmanaged_notification");
        let members: Vec<String> = batch["card_ids"]
            .as_array()
            .expect("ids")
            .iter()
            .filter_map(|id| id.as_str().map(str::to_string))
            .collect();
        assert_eq!(members.len(), 2, "two homogeneous notice cards: {batch}");
        let excluded = members[1].clone();

        // The Commander deselects the last notice and confirms the rest in one click.
        let (status, body) = h
            .post_json(
                "/api/v1/attention-inbox/batch-resolve",
                &json!({
                    "batch_group_id": batch_group_id,
                    "chosen_option_id": CARD_OPTION_DISMISS_NOTICE,
                    "exclude_card_ids": [excluded],
                    "note": "dismissed",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["resolved_card_ids"],
            json!([members[0]]),
            "the selected notice, and only it"
        );
        assert_eq!(body["excluded_card_ids"], json!([excluded]));

        // The deselected notice stays open; the resolved notice is gone.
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
            integration_head_commit_sha: None,
            card_id: card_id.to_string(),
            answer_to: None,
            tier2_approval: None,
            project_id: "project-1".to_string(),
            brief_id: Some("brief-1".to_string()),
            proposal_round: Some(round),
            ticket_id: None,
            session_id: None,
            agent_kind: None,
            session_cwd: None,
            session_label: None,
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

        let default_ranker = AttentionRanker::default().rank(cards, &BTreeMap::new(), 0);
        assert!(
            default_ranker.batches.is_empty(),
            "ADR-0025 excludes DegradedRecovery even without an external batch filter"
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
                grill_questions: vec![],
                exposed_files: vec![],
                domain_doc_draft: None,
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
            agent_kind: None,
            state: AgentRunState::Running,
            active_tool: Some("edit".to_string()),
            tool_started_at_ms: None,
            session_label: None,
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
        let created = frames
            .iter()
            .find(|(name, _)| name == "attention_card_created")
            .expect("a card created frame");
        assert!(
            created.1["data"]["card"]["priority_score"]
                .as_f64()
                .is_some_and(|score| score > 0.0),
            "SSE AttentionCardCreated must carry ranked priority_score: {}",
            created.1
        );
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
        let telemetry = frames
            .iter()
            .find(|(name, _)| name == "agent_telemetry")
            .expect("a telemetry frame");
        assert_eq!(telemetry.1["data"]["heartbeat"]["session_id"], "sess-t1");
    }

    /// Read SSE frames off the response body until `done` says the wanted frames all arrived.
    async fn collect_frames_while(
        body: &mut Body,
        what: &str,
        mut done: impl FnMut(&[(String, Value)]) -> bool,
    ) -> Vec<(String, Value)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut frames: Vec<(String, Value)> = Vec::new();
        while !done(&frames) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for {what}; saw {:?}",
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

    /// Read SSE frames off the response body until every `wanted` event name has arrived.
    async fn collect_frames(body: &mut Body, wanted: &[&str]) -> Vec<(String, Value)> {
        collect_frames_while(body, &format!("{wanted:?}"), |frames| {
            wanted
                .iter()
                .all(|want| frames.iter().any(|(name, _)| name == want))
        })
        .await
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

    /// The apply ledger closes the ack-before-apply window: an event that fails with a *transient*
    /// error (`Stage2EngineUnavailable` before `solution-mcp` is configured) stays owed and replays
    /// once the Hub boots with MCP attached, whereas *permanent* poison errors (`UnknownBrief`) are
    /// dead-lettered immediately so they never block subsequent events (P1-3).
    #[tokio::test]
    async fn an_acked_event_whose_effect_failed_is_replayed_until_it_lands() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open db");
        db.init().await.expect("init");
        bootstrap_admin_user(&db, USERNAME, PASSWORD)
            .await
            .expect("admin");

        // Boot 1: no `solution-mcp` attached yet.
        let state_without_mcp = AppState::new(db.clone(), AuthConfig::default());
        let app_without_mcp = router(state_without_mcp.clone());

        let worker_id = db
            .insert_worker("work-replay", &crate::db::sha256_hex("tok_replay"))
            .await
            .expect("worker");
        let project_id = db
            .insert_project("panel-replay", &worker_id)
            .await
            .expect("project");
        let mut brief = sample_brief(false);
        brief.brief_id = "brief-transient".to_string();
        brief.project_id = project_id.clone();
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, HEAD_COMMIT)
            .await
            .expect("insert standard brief");

        // Worker uploads Stage 2.1 completion while Hub has no MCP client (`Stage2EngineUnavailable`,
        // a transient error) plus a poison event for an unknown brief (`UnknownBrief`, permanent).
        let batch = WorkerEventBatch {
            worker_id: worker_id.clone(),
            ack_cmd_ids: Vec::new(),
            events: vec![
                WorkerEventEnvelope {
                    seq_id: 1,
                    worker_id: worker_id.clone(),
                    emitted_at_ms: now_ms(),
                    event: WorkerEvent::Stage2ExploreCompleted(Stage2ExploreCompletedEvent {
                        brief_id: "brief-unknown-poison".to_string(),
                        proposal_round: 1,
                        repo_facts: sample_repo_facts(),
                        worker_proposal: sample_worker_proposal(),
                        grill_questions: vec![],
                        exposed_files: vec![],
                        domain_doc_draft: None,
                    }),
                },
                WorkerEventEnvelope {
                    seq_id: 2,
                    worker_id: worker_id.clone(),
                    emitted_at_ms: now_ms(),
                    event: WorkerEvent::Stage2ExploreCompleted(Stage2ExploreCompletedEvent {
                        brief_id: brief.brief_id.clone(),
                        proposal_round: 1,
                        repo_facts: sample_repo_facts(),
                        worker_proposal: sample_worker_proposal(),
                        grill_questions: vec![],
                        exposed_files: vec![],
                        domain_doc_draft: None,
                    }),
                },
            ],
        };
        let resp = app_without_mcp
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/worker/events")
                    .header(header::AUTHORIZATION, "Bearer tok_replay")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_string(&batch).expect("json")))
                    .expect("req"),
            )
            .await
            .expect("route");
        assert_eq!(resp.status(), StatusCode::OK);

        // Reconcile shows seq 1 (UnknownBrief) was dead-lettered, while seq 2 (transient
        // Stage2EngineUnavailable) remains owed.
        let snapshot = panel_protocol::wire::ReconcileSnapshot {
            worker_id: worker_id.clone(),
            reported_seq_id: 2,
            last_ack_seq_id: 0,
            active_sessions: Vec::new(),
            implement_flow_sealed_briefs: Vec::new(),
            reported_at_ms: now_ms(),
        };
        let resp = app_without_mcp
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/worker/reconcile")
                    .header(header::AUTHORIZATION, "Bearer tok_replay")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_string(&snapshot).expect("json")))
                    .expect("req"),
            )
            .await
            .expect("route");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .expect("bytes");
        let directive: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(directive["last_ack_seq_id"], json!(2));
        assert_eq!(
            directive["replayed_seq_ids"],
            json!([]),
            "permanent UnknownBrief (seq 1) is dead-lettered; seq 2 landed in WaitGrillAnswer: {directive}"
        );

        let round = db
            .stage2_round(&brief.brief_id, 1)
            .await
            .expect("round")
            .expect("exists");
        assert!(round.worker_proposal.is_some());
        let _ = state_without_mcp;
    }

    // -- Ticket #24 hardening tests -----------------------------------------

    /// ADR-0011 + P0-7: two concurrent briefs on the same project run independently through
    /// Stage 2 -> Stage 3 (`freeze_spec`) -> Stage 4 (`on_acceptance_bundle`) without colliding
    /// on `projects.current_stage` or `brief_id`-scoped Stage 3 events.
    #[tokio::test]
    async fn two_concurrent_briefs_on_one_project_run_independently_through_stage4() {
        let h = harness().await;

        let mut brief_a = sample_brief(true);
        brief_a.brief_id = "brief-concurrent-a".to_string();
        brief_a.project_id = h.project_id.clone();

        let mut brief_b = sample_brief(true);
        brief_b.brief_id = "brief-concurrent-b".to_string();
        brief_b.project_id = h.project_id.clone();

        // Approve Brief A into Stage 3 (`Implement`).
        h.approve_diamond(&brief_a).await;
        let cmds_a = h.poll().await;
        let prep_a = cmds_a
            .iter()
            .find_map(|c| match c {
                HubCommand::PrepareImplementFlowBranch(p) if p.brief_id == brief_a.brief_id => {
                    Some(p)
                }
                _ => None,
            })
            .expect("brief A prepared");
        let _ = prep_a;

        // Approve Brief B on the SAME project while Brief A is already in `Implement`.
        h.approve_diamond(&brief_b).await;
        let cmds_b = h.poll().await;
        assert!(
            cmds_b.iter().any(|c| matches!(
                c,
                HubCommand::PrepareImplementFlowBranch(p) if p.brief_id == brief_b.brief_id
            )),
            "Brief B freezes and dispatches without 422 invalid state transition: {cmds_b:?}"
        );

        // Finish Brief A and land its Stage 4 AcceptanceBundle first.
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&brief_a, "a-t4"),
            },
        )])
        .await;
        let card_a = h.open_card(&brief_a.brief_id, "stage4_sign_off").await;
        assert!(!card_a.is_empty());

        // Now finish Brief B (projects.current_stage is ALREADY `Accept` from Brief A!).
        // Brief B must still enter Stage 4 and open its own `Stage4SignOff` card.
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&brief_b, "b-t4"),
            },
        )])
        .await;
        let card_b = h.open_card(&brief_b.brief_id, "stage4_sign_off").await;
        assert_ne!(card_a, card_b, "Brief B opens its own Stage4SignOff card");

        // Stage 4 finalize conflict recovery (ADR-0011, ticket 03 card rework): the card names
        // the conflict files and offers the three resolution paths — never an unconditional
        // retry.
        h.publish(vec![WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: brief_b.brief_id.clone(),
                target_branch: "main".to_string(),
                head_commit_sha: "b-t4".to_string(),
                reason: "CONFLICT (content): Merge conflict in crates/panel-hub/src/lib.rs"
                    .to_string(),
                conflict_files: vec!["crates/panel-hub/src/lib.rs".to_string()],
            },
        )])
        .await;
        let inbox = h.inbox().await;
        let recovery = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|card| {
                card["brief_id"] == json!(brief_b.brief_id)
                    && card["question"]
                        .as_str()
                        .is_some_and(|q| q.contains("Merge conflict"))
            })
            .expect("conflict recovery card opened")
            .clone();
        assert!(
            recovery["title"]
                .as_str()
                .is_some_and(|t| t.contains("main") && t.contains("b-t4")),
            "the card names the target branch and the integration head: {}",
            recovery["title"]
        );
        assert!(
            recovery["question"]
                .as_str()
                .is_some_and(|q| q.contains("<REPO_ROOT>/crates/panel-hub/src/lib.rs")),
            "the card shows the conflicted file list: {}",
            recovery["question"]
        );
        let option_ids: Vec<&str> = recovery["options"]
            .as_array()
            .expect("options")
            .iter()
            .filter_map(|option| option["option_id"].as_str())
            .collect();
        assert_eq!(
            option_ids,
            vec![
                CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT,
                CARD_OPTION_CONFLICT_RESOLVED_RETRY,
                CARD_OPTION_ACCEPT_AND_TAG,
            ],
            "the three ticket-03 resolution paths, in order"
        );
        assert!(
            !option_ids.contains(&CARD_OPTION_ACCEPT_AND_MERGE),
            "the unconditional Retry Accept & Merge is gone"
        );
        let recovery_id = recovery["card_id"].as_str().expect("card id").to_string();
        let (status, _) = h
            .resolve(
                &recovery_id,
                json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_TAG }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let polled = h.poll().await;
        assert!(
            polled.iter().any(|cmd| matches!(
                cmd,
                HubCommand::FinalizeAcceptance(f)
                    if f.brief_id == brief_b.brief_id && f.mode == FinalizeAcceptanceMode::TagArchive
            )),
            "resolving conflict recovery card with Accept & Tag enqueues TagArchive: {polled:?}"
        );
    }

    /// Ticket 03, option (b): resolving the conflict card with `conflict_resolved_retry`
    /// dispatches `ReconcileIntegration` naming the signed-off head, so the Worker only re-offers
    /// a bundle once the integration head moved past it.
    #[tokio::test]
    async fn conflict_resolved_retry_dispatches_a_head_checked_reconcile() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "signed-head"),
            },
        )])
        .await;
        let _ = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;
        h.publish(vec![WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: h.brief.brief_id.clone(),
                target_branch: "main".to_string(),
                head_commit_sha: "signed-head".to_string(),
                reason: "CONFLICT (content): Merge conflict in GLOSSARY.md".to_string(),
                conflict_files: vec!["GLOSSARY.md".to_string()],
            },
        )])
        .await;
        let card_id = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        let (status, _) = h
            .resolve(
                &card_id,
                json!({ "chosen_option_id": CARD_OPTION_CONFLICT_RESOLVED_RETRY }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let polled = h.poll().await;
        assert!(
            polled.iter().any(|cmd| matches!(
                cmd,
                HubCommand::ReconcileIntegration(r)
                    if r.brief_id == h.brief.brief_id
                        && r.expected_previous_head.as_deref() == Some("signed-head")
                        && r.integration_branch == integration_branch(&h.brief.brief_id)
            )),
            "the manual retry dispatches a reconcile checked against the signed-off head: {polled:?}"
        );
    }

    /// Ticket 03, option (a): resolving the conflict card with `resolve_conflict_with_agent`
    /// dispatches `ResolveConflictWithAgent` for the stored bundle's integration branch.
    #[tokio::test]
    async fn resolve_conflict_with_agent_dispatches_the_conflict_agent() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "signed-head"),
            },
        )])
        .await;
        let _ = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;
        h.publish(vec![WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: h.brief.brief_id.clone(),
                target_branch: "main".to_string(),
                head_commit_sha: "signed-head".to_string(),
                reason: "CONFLICT (content): Merge conflict in GLOSSARY.md".to_string(),
                conflict_files: vec!["GLOSSARY.md".to_string()],
            },
        )])
        .await;
        let card_id = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        let (status, _) = h
            .resolve(
                &card_id,
                json!({ "chosen_option_id": CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let polled = h.poll().await;
        assert!(
            polled.iter().any(|cmd| matches!(
                cmd,
                HubCommand::ResolveConflictWithAgent(c)
                    if c.brief_id == h.brief.brief_id
                        && c.integration_branch == integration_branch(&h.brief.brief_id)
            )),
            "the agent option dispatches the conflict-resolution command: {polled:?}"
        );
    }

    /// Final-review P0: the ticket-01 preflight conflict fires inside `stage4_accept` before
    /// any `AcceptanceBundle` exists. All three conflict-card options must still work: the
    /// integration branch comes from the brief id, `conflict_resolved_retry` omits
    /// `expected_previous_head`, and `accept_and_tag` tags the integration head the card was
    /// opened for.
    #[tokio::test]
    async fn conflict_card_without_a_stored_bundle_keeps_all_three_options_actionable() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        let (status, body) = h
            .get_json(&format!(
                "/api/v1/briefs/{}/acceptance-bundle",
                h.brief.brief_id
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["bundle"].is_null(), "no bundle exists yet: {body}");

        let expected_branch = integration_branch(&h.brief.brief_id);
        for (option_id, expected_command) in [
            (CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT, "agent"),
            (CARD_OPTION_CONFLICT_RESOLVED_RETRY, "manual"),
            (CARD_OPTION_ACCEPT_AND_TAG, "tag"),
        ] {
            h.publish(vec![WorkerEvent::AcceptanceFinalizeFailed(
                AcceptanceFinalizeFailedEvent {
                    brief_id: h.brief.brief_id.clone(),
                    target_branch: "main".to_string(),
                    head_commit_sha: "preflight-head".to_string(),
                    reason: "Stage 4 target preflight: merging `main` would conflict in \
                             `<REPO_ROOT>/GLOSSARY.md`"
                        .to_string(),
                    conflict_files: vec!["GLOSSARY.md".to_string()],
                },
            )])
            .await;
            let inbox = h.inbox().await;
            let card = inbox["cards"]
                .as_array()
                .expect("cards")
                .iter()
                .find(|card| {
                    card["brief_id"] == json!(h.brief.brief_id)
                        && card["kind"] == json!("stage4_sign_off")
                })
                .expect("the no-bundle conflict card opened")
                .clone();
            assert!(
                card["title"].as_str().is_some_and(|title| {
                    title.contains(&expected_branch) && title.contains("preflight-head")
                }),
                "the conflict card names the derived branch and event head: {card}"
            );
            assert!(
                card["question"]
                    .as_str()
                    .is_some_and(|q| q.contains("<REPO_ROOT>/GLOSSARY.md")),
                "the conflict card lists the conflicted files: {card}"
            );
            let card_id = card["card_id"].as_str().expect("card id").to_string();
            let (status, body) = h
                .resolve(&card_id, json!({ "chosen_option_id": option_id }))
                .await;
            assert_eq!(status, StatusCode::OK, "{option_id}: {body}");
            let polled = h.poll().await;
            match expected_command {
                "agent" => assert!(
                    polled.iter().any(|cmd| matches!(
                        cmd,
                        HubCommand::ResolveConflictWithAgent(c)
                            if c.brief_id == h.brief.brief_id
                                && c.integration_branch == expected_branch
                    )),
                    "the agent option works without a stored bundle: {polled:?}"
                ),
                "manual" => assert!(
                    polled.iter().any(|cmd| matches!(
                        cmd,
                        HubCommand::ReconcileIntegration(r)
                            if r.brief_id == h.brief.brief_id
                                && r.integration_branch == expected_branch
                                && r.expected_previous_head.is_none()
                    )),
                    "the manual retry omits expected_previous_head without a bundle: {polled:?}"
                ),
                "tag" => assert!(
                    polled.iter().any(|cmd| matches!(
                        cmd,
                        HubCommand::FinalizeAcceptance(f)
                            if f.brief_id == h.brief.brief_id
                                && f.integration_branch == expected_branch
                                && f.integration_commit_sha == "preflight-head"
                                && f.mode == FinalizeAcceptanceMode::TagArchive
                    )),
                    "accept & tag tags the event head without a stored bundle: {polled:?}"
                ),
                _ => unreachable!(),
            }
        }
    }

    /// Final-review FIX NOW (T03#6 + Spec P2 #3): a gated acceptance verdict or unchanged-head
    /// failure renders through the finalize-failed shape (real branch, reason verbatim), never
    /// the merge-conflict template, and opening it supersedes the still-open sign-off card.
    #[tokio::test]
    async fn non_conflict_finalize_failure_card_is_not_the_conflict_template() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "signed-head"),
            },
        )])
        .await;
        let signoff_card = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        h.publish(vec![WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: h.brief.brief_id.clone(),
                target_branch: "main".to_string(),
                head_commit_sha: "signed-head".to_string(),
                reason: "acceptance failed: `cargo test` exited 1".to_string(),
                conflict_files: Vec::new(),
            },
        )])
        .await;
        let inbox = h.inbox().await;
        let cards = inbox["cards"].as_array().expect("cards");
        let failure_card = cards
            .iter()
            .find(|card| {
                card["brief_id"] == json!(h.brief.brief_id)
                    && card["question"]
                        .as_str()
                        .is_some_and(|q| q.contains("acceptance failed"))
            })
            .expect("the non-conflict finalize card opened");
        let branch = integration_branch(&h.brief.brief_id);
        assert!(
            failure_card["title"].as_str().is_some_and(|title| {
                title.contains(&branch) && title.contains("Stage 4 finalize failed")
            }),
            "the card names the real branch without the merge-conflict template: {failure_card}"
        );
        assert!(
            !failure_card["question"]
                .as_str()
                .unwrap_or_default()
                .contains("see the diagnostic"),
            "a no-conflict failure must not say 'conflicts in see the diagnostic': {failure_card}"
        );
        assert!(
            cards
                .iter()
                .all(|card| card["card_id"] != json!(signoff_card)),
            "opening the conflict card superseded the still-open sign-off card: {inbox}"
        );
    }

    /// Ticket 03 (review round 1, P1): the code-conflict `Stage3BlockedQuestion` card's answer
    /// must reach the Worker as a `DecisionReply` for the `conflict-resolution-` session — and
    /// must NOT cold-resume `DispatchImplementFlow`, which would ignore the choice and respawn a
    /// Stage 3 session for a sealed brief. Every conflict option routes the same way: the Worker
    /// applies `keep_integration_side` / `keep_target_side`, while `resolve_manually_and_retry`
    /// defers to the actionable conflict card's manual path.
    #[tokio::test]
    async fn conflict_question_resolution_replies_to_the_worker_without_cold_resume() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        for (chosen, note) in [
            ("keep_integration_side", "keep ours"),
            ("keep_target_side", "keep theirs"),
            ("resolve_manually_and_retry", "I will resolve by hand"),
        ] {
            h.publish(vec![WorkerEvent::HumanDecisionRequested(
                HumanDecisionRequestedEvent {
                    session_id: "conflict-resolution-brief-x".to_string(),
                    ask_id: String::new(),
                    project_id: Some(h.brief.project_id.clone()),
                    brief_id: Some(h.brief.brief_id.clone()),
                    ticket_id: String::new(),
                    agent_kind: None,
                    session_cwd: None,
                    session_label: None,
                    question: "code conflict needs a decision".to_string(),
                    options: vec![
                        "keep_integration_side".to_string(),
                        "keep_target_side".to_string(),
                        "resolve_manually_and_retry".to_string(),
                    ],
                    recommended_option: "resolve_manually_and_retry".to_string(),
                    context: "provenance".to_string(),
                },
            )])
            .await;
            let card_id = h
                .open_card(&h.brief.brief_id, "stage3_blocked_question")
                .await;

            let (status, _) = h
                .resolve(
                    &card_id,
                    json!({ "chosen_option_id": chosen, "note": note }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "resolving with {chosen}");
            let polled = h.poll().await;
            assert!(
                polled.iter().any(|cmd| matches!(
                    cmd,
                    HubCommand::DecisionReply(reply)
                        if reply.resolutions.iter().any(|resolution| {
                            resolution.chosen_option_id.as_deref() == Some(chosen)
                                && resolution
                                    .answer_to
                                    .as_ref()
                                    .is_some_and(|ask| {
                                        ask.session_id == "conflict-resolution-brief-x"
                                    })
                        })
                )),
                "the {chosen} answer is echoed back to the Worker with the conflict ask identity: \
                 {polled:?}"
            );
            assert!(
                !polled
                    .iter()
                    .any(|cmd| matches!(cmd, HubCommand::DispatchImplementFlow(_))),
                "a conflict question never cold-resumes the sealed brief's implement flow \
                 ({chosen}): {polled:?}"
            );
        }
    }

    /// Ticket 03: `PreFlightDirtyTree` opens an `AttentionKind::PreFlightDirtyTree` card with the 3
    /// options; resolving it re-dispatches `PrepareImplementFlowBranch` with `resolution: Some(...)`.
    #[tokio::test]
    async fn pre_flight_dirty_tree_opens_card_and_re_dispatches_prepare_branch() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        h.publish(vec![WorkerEvent::PreFlightDirtyTree(
            PreFlightDirtyTreeEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: "panel/brief-stage2/integration".to_string(),
                target_branch: DEFAULT_TARGET_BRANCH.to_string(),
                dirty_paths: vec!["<REPO_ROOT>/README.md".to_string()],
                summary: "Uncommitted edits in README.md".to_string(),
            },
        )])
        .await;

        let card_id = h
            .open_card(&h.brief.brief_id, "pre_flight_dirty_tree")
            .await;
        let inbox = h.inbox().await;
        let card = inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|c| c["card_id"] == json!(card_id))
            .expect("preflight card")
            .clone();
        let option_ids: Vec<&str> = card["options"]
            .as_array()
            .expect("options")
            .iter()
            .filter_map(|o| o["option_id"].as_str())
            .collect();
        assert_eq!(
            option_ids,
            vec![
                CARD_OPTION_PREFLIGHT_COMMIT_ALL,
                CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS,
                CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP,
            ]
        );

        h.resolve_option(
            &card_id,
            CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS,
        )
        .await;
        let prepared = h.polled_prepared_branches().await;
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].0, h.brief.brief_id);
        let res = prepared[0]
            .2
            .as_ref()
            .expect("resolution carried on PrepareImplementFlowBranch");
        assert_eq!(
            res.chosen_option_id.as_deref(),
            Some(CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS)
        );
    }

    /// Ticket 03: `POST /api/v1/briefs/{brief_id}/spec-query` dispatches `RunSpecQuery`, and
    /// `WorkerEvent::SpecQueryAnswered` persists the Q&A entry and emits `spec_query_answered` SSE.
    #[tokio::test]
    async fn spec_query_dispatches_command_persists_qa_and_publishes_sse() {
        let h = harness().await;
        let _ = h.reach_spec_gate(&h.brief).await;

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
        let mut stream = response.into_body();

        let (status, body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/spec-query", h.brief.brief_id),
                &json!({ "question": "What does T1 own?" }),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let query_id = body["query_id"].as_str().expect("query_id").to_string();

        let commands = h.poll().await;
        let cmd = commands
            .iter()
            .find_map(|c| match c {
                HubCommand::RunSpecQuery(q) => Some(q),
                _ => None,
            })
            .expect("RunSpecQuery enqueued");
        assert_eq!(cmd.query_id, query_id);
        assert_eq!(cmd.request.brief_id, h.brief.brief_id);
        assert_eq!(cmd.request.question, "What does T1 own?");

        h.publish(vec![WorkerEvent::SpecQueryAnswered(
            SpecQueryAnsweredEvent {
                project_id: h.project_id.clone(),
                result: SpecQueryResult {
                    query_id: query_id.clone(),
                    brief_id: h.brief.brief_id.clone(),
                    question: "What does T1 own?".to_string(),
                    answer: "T1 owns state.rs.".to_string(),
                    cited_files: vec!["<REPO_ROOT>/crates/panel-protocol/src/state.rs".to_string()],
                    answered_at_ms: now_ms(),
                    error: None,
                },
            },
        )])
        .await;

        let frames = collect_frames(&mut stream, &["spec_query_answered"]).await;
        assert_eq!(frames[0].1["data"]["result"]["query_id"], json!(query_id));

        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let queries = detail["spec_queries"].as_array().expect("spec_queries");
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0]["answer"], json!("T1 owns state.rs."));
    }

    /// Ticket 03: `ImplementFlowLedgerUpdated` and `ImplementFlowCompleted` persist
    /// `ImplementFlowLedgerSnapshot`, expose it in `GET /api/v1/briefs/{brief_id}`, and emit SSE.
    #[tokio::test]
    async fn implement_flow_ledger_updated_and_completed_persist_and_broadcast_sse() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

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
        let mut stream = response.into_body();

        let snap = panel_protocol::domain::ImplementFlowLedgerSnapshot {
            brief_id: h.brief.brief_id.clone(),
            state: panel_protocol::domain::ImplementFlowRunState::Complete,
            integration_branch: "panel/brief-stage2/integration".to_string(),
            final_review_status: Some("ready".to_string()),
            tickets: vec![panel_protocol::domain::ImplementFlowTicketRow {
                ticket_id: "T1".to_string(),
                title: "state".to_string(),
                status: "done".to_string(),
                wave: Some(1),
                reviewer_verdict: Some("approved".to_string()),
                note: None,
            }],
            active_summary: "All waves complete".to_string(),
            notes_excerpt: String::new(),
            acceptance_guide_excerpt: "## 模块：验收\n- [ ] 打开 http://127.0.0.1:8080\n"
                .to_string(),
            acceptance_gate: None,
            updated_at_ms: now_ms(),
        };
        h.publish(vec![WorkerEvent::ImplementFlowCompleted(
            ImplementFlowCompletedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: "panel/brief-stage2/integration".to_string(),
                head_commit_sha: "abc1234".to_string(),
                snapshot: snap.clone(),
            },
        )])
        .await;

        let frames = collect_frames(&mut stream, &["implement_flow_completed"]).await;
        assert_eq!(frames[0].1["data"]["head_commit_sha"], json!("abc1234"));
        assert_eq!(
            frames[0].1["data"]["snapshot"]["acceptance_guide_excerpt"],
            json!("## 模块：验收\n- [ ] 打开 http://127.0.0.1:8080\n")
        );

        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(
            detail["implement_flow_ledger"]["final_review_status"],
            json!("ready")
        );
        assert_eq!(
            detail["implement_flow_ledger"]["tickets"][0]["ticket_id"],
            json!("T1")
        );
        assert_eq!(
            detail["implement_flow_ledger"]["acceptance_guide_excerpt"],
            json!("## 模块：验收\n- [ ] 打开 http://127.0.0.1:8080\n")
        );
    }

    /// Ticket 03: resolving a `Stage4SignOff` card with `CARD_OPTION_STAGE4_REJECT_AND_REWORK`
    /// transitions `Accept -> Implement` and dispatches `HubCommand::ReworkStage4` with feedback.
    #[tokio::test]
    async fn stage4_reject_and_rework_transitions_back_to_implement_and_dispatches_rework() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;
        let card_id = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;

        let (status, body) = h
            .resolve(
                &card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_STAGE4_REJECT_AND_REWORK,
                    "note": "Please add a unit test for edge case X",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["brief"]["stage"], json!("implement"));

        let commands = h.poll().await;
        let rework = commands
            .iter()
            .find_map(|c| match c {
                HubCommand::ReworkStage4(r) => Some(r),
                _ => None,
            })
            .expect("ReworkStage4 enqueued");
        assert_eq!(rework.brief_id, h.brief.brief_id);
        assert_eq!(rework.integration_branch, "panel/brief-stage2/integration");
        assert_eq!(rework.feedback, "Please add a unit test for edge case X");
    }

    /// Ticket 03: `domain_doc_draft` carried by `Stage2ExploreCompleted` is persisted and exposed
    /// in `GET /api/v1/briefs/{brief_id}` (`round.domain_doc_draft`).
    #[tokio::test]
    async fn domain_doc_draft_persisted_and_exposed_in_brief_detail() {
        let h = harness().await;
        h.freeze(&h.brief).await;

        let draft = DomainDocDraft {
            glossary_updates: vec![panel_protocol::domain::GlossaryEntryDraft {
                term: "ImplementFlow".to_string(),
                definition: "Session-mode Stage 3 runner".to_string(),
                section: Some("Stage 3".to_string()),
            }],
            adr_drafts: vec![],
        };
        h.publish(vec![WorkerEvent::Stage2ExploreCompleted(
            Stage2ExploreCompletedEvent {
                brief_id: h.brief.brief_id.clone(),
                proposal_round: 1,
                repo_facts: sample_repo_facts(),
                worker_proposal: sample_worker_proposal(),
                grill_questions: vec![],
                exposed_files: vec![],
                domain_doc_draft: Some(draft.clone()),
            },
        )])
        .await;

        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(
            detail["round"]["domain_doc_draft"]["glossary_updates"][0]["term"],
            json!("ImplementFlow")
        );
    }

    /// P0-12: verify all newly wired SSE frames (`project_created`, `project_synced`,
    /// `baseline_scanned`, `brief_created`, `project_stage_changed` on `freeze_brief`,
    /// `attention_card_resolved` on `freeze_spec`, `ticket_status_changed` with `retry_count`,
    /// `worker_warning`), and verify `RejectAndReExplore` does NOT emit a duplicate
    /// `attention_card_resolved` alongside `attention_card_superseded`.
    #[tokio::test]
    async fn sse_emits_all_lifecycle_frames_without_duplicate_resolve_on_supersede() {
        let h = harness().await;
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
        let mut stream = response.into_body();

        // 1) Manual project creation -> `project_created` + enqueues `ScanBaseline`.
        let new_project_id = h.bind_project("sse-proj").await;
        let cmds = h.poll().await;
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                HubCommand::ScanBaseline(s) if s.project_id == new_project_id
            )),
            "creating a bound project enqueues ScanBaseline: {cmds:?}"
        );

        // 2) Worker `ProjectSync` -> `project_synced`.
        h.publish(vec![WorkerEvent::ProjectSync(
            panel_protocol::wire::ProjectSyncEvent {
                projects: vec![panel_protocol::wire::WorkerProjectDescriptor {
                    project_id: "proj_worker_declared".to_string(),
                    name: "Worker Repo".to_string(),
                    default_target_branch: "main".to_string(),
                    is_anonymous: false,
                }],
            },
        )])
        .await;

        // 3) `BaselineScanned` -> `baseline_scanned`.
        h.publish(vec![WorkerEvent::BaselineScanned(
            panel_protocol::wire::BaselineScannedEvent {
                facts: crate::mcp_client::fixtures::sample_baseline_facts("proj_worker_declared"),
            },
        )])
        .await;

        // 4) `WslMountWarning` -> `worker_warning`.
        h.publish(vec![WorkerEvent::WslMountWarning(WslMountWarningEvent {
            code: "wsl_mnt_9p_path".to_string(),
            repo_path: "<REPO_ROOT>".to_string(),
            mount_root: "/mnt/c".to_string(),
            drive_letter: "c".to_string(),
            wsl_kernel: true,
            message: "Repository is on a Windows 9p mount".to_string(),
            remediation: "Move repo inside WSL ext4".to_string(),
            detected_at_ms: now_ms(),
        })])
        .await;

        // 5) `freeze_brief` -> `brief_created` + `project_stage_changed` (`discuss -> specify`).
        let mut b1 = sample_brief(true);
        b1.brief_id = "brief-sse-1".to_string();
        b1.project_id = new_project_id.clone();
        let gate1 = h.reach_spec_gate(&b1).await;
        let (status, _) = h
            .resolve(
                &gate1,
                json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let _ = h.poll().await;

        // 6) `ImplementFlowLedgerUpdated` emits `implement_flow_ledger_updated`.
        h.publish(vec![WorkerEvent::ImplementFlowLedgerUpdated(
            ImplementFlowLedgerUpdatedEvent {
                project_id: new_project_id.clone(),
                snapshot: panel_protocol::domain::ImplementFlowLedgerSnapshot {
                    brief_id: b1.brief_id.clone(),
                    state: panel_protocol::domain::ImplementFlowRunState::Running,
                    integration_branch: format!("panel/{}/integration", b1.brief_id),
                    final_review_status: Some("pending".to_string()),
                    tickets: vec![],
                    active_summary: "Wave 1".to_string(),
                    notes_excerpt: String::new(),
                    acceptance_guide_excerpt: "## 模块：实时账本\n- [ ] 保持原样\n".to_string(),
                    acceptance_gate: None,
                    updated_at_ms: now_ms(),
                },
            },
        )])
        .await;

        // 7) `RejectAndReExplore` emits ONLY `attention_card_superseded` (NO `attention_card_resolved`).
        let mut b2 = sample_brief(true);
        b2.brief_id = "brief-sse-2".to_string();
        b2.project_id = new_project_id.clone();
        let gate2 = h.reach_spec_gate(&b2).await;
        let (status, _) = h
            .resolve(
                &gate2,
                json!({
                    "chosen_option_id": crate::workflow_engine::CARD_OPTION_REJECT_AND_RE_EXPLORE,
                    "note": "try again",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);

        let wanted = [
            "project_created",
            "project_synced",
            "baseline_scanned",
            "worker_warning",
            "brief_created",
            "project_stage_changed",
            "attention_card_resolved",
            "attention_card_superseded",
            "implement_flow_ledger_updated",
        ];
        let frames = collect_frames(&mut stream, &wanted).await;

        // `freeze_spec` emitted `attention_card_resolved` for `gate1`.
        assert!(
            frames.iter().any(|(name, payload)| {
                name == "attention_card_resolved" && payload["data"]["card_id"] == json!(gate1)
            }),
            "freeze_spec must emit attention_card_resolved for gate1"
        );
        // `RejectAndReExplore` emitted `attention_card_superseded` for `gate2` and NOT `attention_card_resolved`.
        assert!(
            frames.iter().any(|(name, payload)| {
                name == "attention_card_superseded" && payload["data"]["card_id"] == json!(gate2)
            }),
            "RejectAndReExplore must emit attention_card_superseded for gate2"
        );
        assert!(
            !frames.iter().any(|(name, payload)| {
                name == "attention_card_resolved" && payload["data"]["card_id"] == json!(gate2)
            }),
            "RejectAndReExplore must NOT emit duplicate attention_card_resolved for gate2"
        );
        assert!(
            frames.iter().any(|(name, payload)| {
                name == "implement_flow_ledger_updated"
                    && payload["data"]["snapshot"]["brief_id"] == json!(b1.brief_id)
            }),
            "implement_flow_ledger_updated must carry snapshot"
        );
    }

    /// P1-5: Stage 2.2 boot recovery resumes persisted `mcp_task_id` drivers when `solution-mcp`
    /// is available, and degrades cleanly when `solution-mcp` is unavailable.
    #[tokio::test]
    async fn boot_recovery_resumes_or_degrades_mcp_solving_briefs() {
        // Case A: MCP available -> resumes background polling and emits `Stage2SubstateChanged`.
        let dir_a = tempfile::tempdir().expect("temp dir");
        let db_a = Db::open(dir_a.path().join("hub-a.sqlite3"))
            .await
            .expect("open db");
        db_a.init().await.expect("init");
        let worker_a = db_a
            .insert_worker("w-boot-a", &crate::db::sha256_hex("tok-a"))
            .await
            .expect("worker");
        let project_a = db_a
            .insert_project("proj-a", &worker_a)
            .await
            .expect("project");
        let mut brief_a = sample_brief(false);
        brief_a.brief_id = "brief-boot-resume".to_string();
        brief_a.project_id = project_a.clone();
        db_a.insert_brief(&brief_a, &Stage2SubState::WorkerExploring, HEAD_COMMIT)
            .await
            .expect("brief");
        db_a.claim_stage2_explore(crate::db::Stage2ExploreClaim {
            brief_id: &brief_a.brief_id,
            round: 1,
            fast_track: false,
            repo_facts: &sample_repo_facts(),
            worker_proposal: &sample_worker_proposal(),
            grill_ledger: None,
            domain_doc_draft: None,
        })
        .await
        .expect("claim");
        db_a.record_mcp_task(&brief_a.brief_id, 1, "task_1")
            .await
            .expect("record task");

        let server = crate::mcp_client::mock::MockSolutionMcp::start(
            crate::mcp_client::mock::Script::Succeeds {
                proposal: Box::new(crate::mcp_client::fixtures::sample_mcp_proposal()),
                running_polls: 0,
            },
        )
        .await;
        let state_a = AppState::new(db_a.clone(), AuthConfig::default()).with_stage2_engine(
            BlindMcpClient::new(server.endpoint(), "mcp_live_test_token")
                .with_policy(crate::mcp_client::McpCallPolicy::with_short_budgets()),
        );
        let mut rx_a = state_a.events.subscribe();
        let (resumed, degraded) = state_a.web.recover_stage2_drivers().await.expect("recover");
        assert_eq!((resumed, degraded), (1, 0));
        let frame = tokio::time::timeout(Duration::from_secs(5), rx_a.recv())
            .await
            .expect("frame arrives")
            .expect("open");
        assert!(matches!(
            frame,
            HubEvent::Stage2SubstateChanged {
                from: Stage2SubState::McpSolving,
                to: Stage2SubState::WorkerComparing,
                ..
            }
        ));

        // Case B: MCP unavailable -> degrades cleanly to `FailedDegraded` with recovery card.
        let dir_b = tempfile::tempdir().expect("temp dir");
        let db_b = Db::open(dir_b.path().join("hub-b.sqlite3"))
            .await
            .expect("open db");
        db_b.init().await.expect("init");
        let worker_b = db_b
            .insert_worker("w-boot-b", &crate::db::sha256_hex("tok-b"))
            .await
            .expect("worker");
        let project_b = db_b
            .insert_project("proj-b", &worker_b)
            .await
            .expect("project");
        let mut brief_b = sample_brief(false);
        brief_b.brief_id = "brief-boot-degrade".to_string();
        brief_b.project_id = project_b.clone();
        db_b.insert_brief(&brief_b, &Stage2SubState::WorkerExploring, HEAD_COMMIT)
            .await
            .expect("brief");
        db_b.claim_stage2_explore(crate::db::Stage2ExploreClaim {
            brief_id: &brief_b.brief_id,
            round: 1,
            fast_track: false,
            repo_facts: &sample_repo_facts(),
            worker_proposal: &sample_worker_proposal(),
            grill_ledger: None,
            domain_doc_draft: None,
        })
        .await
        .expect("claim");
        db_b.record_mcp_task(&brief_b.brief_id, 1, "task_1")
            .await
            .expect("record task");

        let state_b = AppState::new(db_b.clone(), AuthConfig::default());
        let (resumed, degraded) = state_b.web.recover_stage2_drivers().await.expect("recover");
        assert_eq!((resumed, degraded), (0, 1));
        assert_eq!(
            db_b.brief(&brief_b.brief_id)
                .await
                .expect("brief")
                .expect("exists")
                .stage2_substate,
            Stage2SubState::FailedDegraded
        );
        assert_eq!(
            db_b.open_attention_cards().await.expect("cards").len(),
            1,
            "boot degradation opens a DegradedRecovery card"
        );
    }

    /// P1-9 + P2-3 + D-H8: Stage 1 (`BaselineScanned`) and `fast_track = true` work with no
    /// `solution-mcp`; `WebError` returns honest 4xx codes; `GET /health`, `PATCH /api/v1/projects/{id}`,
    /// `GET /api/v1/sessions`, `POST /api/v1/sessions/{id}/feedback`, and `/abort` all work.
    #[tokio::test]
    async fn decoupled_stage1_fast_track_honest_errors_and_fleet_routes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open db");
        db.init().await.expect("init");
        bootstrap_admin_user(&db, USERNAME, PASSWORD)
            .await
            .expect("admin");

        // Deliberately NO `.with_stage2_engine(...)` attached!
        let state = AppState::new(db, AuthConfig::default());
        let app = router(state.clone());

        // 1) Unauthenticated `GET /health` -> 200 ok.
        let health_resp = app
            .clone()
            .oneshot(empty_request("GET", "/health"))
            .await
            .expect("health");
        assert_eq!(health_resp.status(), StatusCode::OK);

        let mut h = Harness {
            _dir: dir,
            state,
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
        let (cookie, csrf) = h.login().await;
        h.cookie = cookie;
        h.csrf = csrf;
        let (worker_id, node_token) = h.issue_worker_token().await;
        h.worker_id = worker_id.clone();
        h.node_token = node_token;
        h.project_id = h.bind_project("no-mcp-project").await;
        h.brief.project_id = h.project_id.clone();

        // 2) `BaselineScanned` works with NO `solution-mcp`.
        h.publish(vec![WorkerEvent::BaselineScanned(
            panel_protocol::wire::BaselineScannedEvent {
                facts: crate::mcp_client::fixtures::sample_baseline_facts(&h.project_id),
            },
        )])
        .await;
        let (status, proj) = h
            .get_json(&format!("/api/v1/projects/{}", h.project_id))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(proj["project"]["baseline_commit_sha"], json!(HEAD_COMMIT));

        // 3) `fast_track = true` brief creation & comparison work with NO `solution-mcp`.
        let gate_id = h.reach_spec_gate(&h.brief).await;
        assert!(!gate_id.is_empty());

        // 4) Duplicate `brief_id` -> 409 Conflict (not 500!).
        let (status, _) = h
            .post_json(
                &format!("/api/v1/projects/{}/briefs", h.project_id),
                &json!({ "brief": h.brief, "head_commit_sha": HEAD_COMMIT }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // 5) Honest 4xx mappings: InvalidRequest -> 400, UnknownWorker -> 404, UnboundProject -> 409.
        let (status, _) = h
            .post_json("/api/v1/projects", &json!({ "name": "   " }))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = h
            .post_json(
                "/api/v1/projects",
                &json!({ "name": "p", "worker_id": "worker_missing" }),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, unbound) = h
            .post_json("/api/v1/projects", &json!({ "name": "unbound-proj" }))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let unbound_id = unbound["project_id"].as_str().expect("id").to_string();
        let mut unbound_brief = sample_brief(true);
        unbound_brief.brief_id = "brief-unbound".to_string();
        unbound_brief.project_id = unbound_id.clone();
        let (status, _) = h
            .post_json(
                &format!("/api/v1/projects/{unbound_id}/briefs"),
                &json!({ "brief": unbound_brief, "head_commit_sha": HEAD_COMMIT }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // 6) `PATCH /api/v1/projects/{project_id}` rebinds to a live worker & rejects revoked worker with 409.
        let req = with_csrf(
            with_session(
                json_request(
                    "PATCH",
                    &format!("/api/v1/projects/{unbound_id}"),
                    &json!({ "worker_id": h.worker_id }),
                ),
                &h.cookie,
            ),
            &h.csrf,
        );
        let (status, _, rebound) = h.send(req).await;
        assert_eq!(status, StatusCode::OK, "{rebound}");
        assert_eq!(rebound["worker_id"], json!(h.worker_id));
        let cmds = h.poll().await;
        assert!(cmds.iter().any(|c| matches!(
            c,
            HubCommand::ScanBaseline(s) if s.project_id == unbound_id
        )));

        // Revoke a second worker and confirm binding/rebinding returns 409 (not 500).
        let (status, w2_body) = h
            .post_json(
                "/api/v1/admin/worker-tokens",
                &json!({ "name": "w-revoke" }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let w2_id = w2_body["worker_id"].as_str().expect("id").to_string();
        let revoke_req = with_csrf(
            with_session(
                empty_request("DELETE", &format!("/api/v1/admin/worker-tokens/{w2_id}")),
                &h.cookie,
            ),
            &h.csrf,
        );
        let (status, _, _) = h.send(revoke_req).await;
        assert_eq!(status, StatusCode::OK);
        let rebind_revoked = with_csrf(
            with_session(
                json_request(
                    "PATCH",
                    &format!("/api/v1/projects/{unbound_id}"),
                    &json!({ "worker_id": w2_id }),
                ),
                &h.cookie,
            ),
            &h.csrf,
        );
        let (status, _, _) = h.send(rebind_revoked).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // 7) Fleet Monitor routes: `GET /api/v1/sessions`, `/feedback`, `/abort`.
        h.publish(vec![
            WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: "sess-managed-1".to_string(),
                managed: true,
                agent_kind: None,
                state: AgentRunState::Running,
                active_tool: Some("edit".to_string()),
                tool_started_at_ms: None,
                cwd: Some("<REPO_ROOT>/crates/panel-hub".to_string()),
                session_label: None,
                reported_at_ms: now_ms(),
            }),
            WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: "sess-unmanaged-1".to_string(),
                managed: false,
                agent_kind: None,
                state: AgentRunState::Running,
                active_tool: None,
                tool_started_at_ms: None,
                cwd: Some("<REPO_ROOT>".to_string()),
                session_label: None,
                reported_at_ms: now_ms(),
            }),
        ])
        .await;

        let (status, sessions_body) = h.get_json("/api/v1/sessions").await;
        assert_eq!(status, StatusCode::OK, "{sessions_body}");
        assert_eq!(
            sessions_body["sessions"]
                .as_array()
                .expect("sessions")
                .len(),
            2
        );

        // Managed session feedback -> 200 + enqueues `HubCommand::InjectFeedback`.
        let (status, fb_body) = h
            .post_json(
                "/api/v1/sessions/sess-managed-1/feedback",
                &json!({ "message": "focus on the edge case" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{fb_body}");
        // Unmanaged session feedback -> 409 Conflict!
        let (status, _) = h
            .post_json(
                "/api/v1/sessions/sess-unmanaged-1/feedback",
                &json!({ "message": "steer terminal" }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Managed session abort -> 200 + enqueues `HubCommand::AbortSession`.
        let (status, abort_body) = h
            .post_json(
                "/api/v1/sessions/sess-managed-1/abort",
                &json!({ "reason": "stop now" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{abort_body}");
        // Unmanaged session abort -> 409 Conflict!
        let (status, _) = h
            .post_json("/api/v1/sessions/sess-unmanaged-1/abort", &json!({}))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let polled = h.poll().await;
        assert!(polled.iter().any(|c| matches!(
            c,
            HubCommand::InjectFeedback(f)
                if f.session_id == "sess-managed-1" && f.message == "focus on the edge case"
        )));
        assert!(polled.iter().any(|c| matches!(
            c,
            HubCommand::AbortSession(a)
                if a.session_id == "sess-managed-1" && a.reason == "stop now"
        )));

        // SessionEnded removes it from `GET /api/v1/sessions`.
        h.publish(vec![WorkerEvent::SessionEnded(SessionEndedEvent {
            session_id: "sess-managed-1".to_string(),
            managed: true,
            final_state: AgentRunState::Aborted,
        })])
        .await;
        let (status, sessions_after) = h.get_json("/api/v1/sessions").await;
        assert_eq!(status, StatusCode::OK);
        let ids: Vec<&str> = sessions_after["sessions"]
            .as_array()
            .expect("sessions")
            .iter()
            .filter_map(|s| s["session_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["sess-unmanaged-1"]);
    }

    #[tokio::test]
    async fn delete_attention_card_removes_card_and_emits_superseded_sse() {
        let h = harness().await;
        let card_id = h.reach_spec_gate(&h.brief).await;

        let before = h.inbox().await;
        let cards = before["cards"].as_array().expect("cards");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["card_id"].as_str(), Some(card_id.as_str()));

        let sse_response = h
            .app
            .clone()
            .oneshot(with_session(
                empty_request("GET", "/api/v1/events/stream"),
                &h.cookie,
            ))
            .await
            .expect("route");
        assert_eq!(sse_response.status(), StatusCode::OK);
        let mut stream = sse_response.into_body();

        let (status, body) = h
            .delete_json(&format!("/api/v1/attention-inbox/{card_id}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["card_id"], card_id);
        assert_eq!(body["deleted"], true);

        let after = h.inbox().await;
        assert!(after["cards"].as_array().expect("cards").is_empty());

        let (missing_status, _) = h
            .delete_json(&format!("/api/v1/attention-inbox/{card_id}"))
            .await;
        assert_eq!(missing_status, StatusCode::NOT_FOUND);

        let frame = tokio::time::timeout(Duration::from_secs(2), stream.frame())
            .await
            .expect("sse frame")
            .expect("stream open")
            .expect("frame bytes");
        let data = frame.into_data().expect("data frame");
        let text = std::str::from_utf8(&data).expect("utf8");
        let (event_name, payload) = parse_frame(text).expect("sse event");
        assert_eq!(event_name, "attention_card_superseded");
        assert_eq!(payload["data"]["card_id"], card_id);
    }

    #[tokio::test]
    async fn project_sync_persists_default_target_branch_and_stage3_4_use_it() {
        let h = harness().await;
        h.publish(vec![WorkerEvent::ProjectSync(
            panel_protocol::wire::ProjectSyncEvent {
                projects: vec![panel_protocol::wire::WorkerProjectDescriptor {
                    project_id: h.project_id.clone(),
                    name: "panel".to_string(),
                    default_target_branch: "develop".to_string(),
                    is_anonymous: false,
                }],
            },
        )])
        .await;

        let (status, project_json) = h
            .get_json(&format!("/api/v1/projects/{}", h.project_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{project_json}");
        assert_eq!(project_json["project"]["default_target_branch"], "develop");

        h.approve_diamond(&h.brief).await;
        let commands = h.poll().await;
        let prep = commands
            .iter()
            .find_map(|c| match c {
                HubCommand::PrepareImplementFlowBranch(p) => Some(p),
                _ => None,
            })
            .expect("PrepareImplementFlowBranch");
        assert_eq!(prep.target_branch, "develop");

        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "commit-1"),
            },
        )])
        .await;
        let sign_off = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;
        h.resolve_option(&sign_off, CARD_OPTION_ACCEPT_AND_MERGE)
            .await;
        let finalize_cmds = h.poll().await;
        let finalize = finalize_cmds
            .iter()
            .find_map(|c| match c {
                HubCommand::FinalizeAcceptance(f) => Some(f),
                _ => None,
            })
            .expect("FinalizeAcceptance");
        assert_eq!(finalize.target_branch, "develop");
    }

    #[tokio::test]
    async fn live_stage3_question_sends_decision_reply_without_duplicate_cold_resume() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // Session is live in agent_sessions (`ended_at_ms == None`).
        h.publish(vec![WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
            session_id: "sess-T1".to_string(),
            managed: true,
            agent_kind: None,
            state: AgentRunState::AwaitingHuman,
            active_tool: Some("ask_human_decision".to_string()),
            tool_started_at_ms: None,
            cwd: Some("<REPO_ROOT>".to_string()),
            session_label: None,
            reported_at_ms: now_ms(),
        })])
        .await;

        let card_id = h.t1_asks(&AGENT_OPTIONS).await;
        h.resolve_option(&card_id, AGENT_OPTIONS[0]).await;

        let commands = h.poll().await;
        assert!(commands
            .iter()
            .any(|c| matches!(c, HubCommand::DecisionReply(_))));
        assert!(
            Harness::resumed(&commands).is_empty(),
            "live session must be woken in place via DecisionReply without duplicate DispatchImplementFlow: {commands:?}"
        );
    }

    #[tokio::test]
    async fn implement_flow_failed_and_crash_reconcile_open_stage3_recovery_cards() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // Crash reconcile: Stage 3 command was in flight (`poll` already marked dispatched_at_ms),
        // and Worker comes back with empty active_sessions.
        let (status, _) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        let recovery_card_id = h.open_card(&h.brief.brief_id, "degraded_recovery").await;
        let inbox = h.inbox().await;
        let card = inbox["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["card_id"] == json!(recovery_card_id))
            .unwrap();
        let option_ids: Vec<&str> = card["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|o| o["option_id"].as_str())
            .collect();
        assert_eq!(
            option_ids,
            vec![CARD_OPTION_STAGE3_COLD_RESUME, CARD_OPTION_CANCEL_BRIEF]
        );

        // Cold Resume resolves the recovery card and dispatches DispatchImplementFlow.
        h.resolve_option(&recovery_card_id, CARD_OPTION_STAGE3_COLD_RESUME)
            .await;
        let resumed_cmds = h.poll().await;
        assert!(!Harness::resumed(&resumed_cmds).is_empty());

        // Subsequent ImplementFlowFailed opens a fresh Stage 3 recovery card.
        h.publish(vec![WorkerEvent::ImplementFlowFailed(
            ImplementFlowFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: integration_branch(&h.brief.brief_id),
                error: "pi process crashed with SIGSEGV".to_string(),
            },
        )])
        .await;
        let failed_card_id = h.open_card(&h.brief.brief_id, "degraded_recovery").await;
        assert_ne!(failed_card_id, recovery_card_id);
    }

    /// Ticket 03: when the Worker's restart reconcile reports a lost Stage 3 brief's ledger as
    /// sealed, the Hub must NOT open the `Stage 3 需要故障恢复` recovery card — the Worker
    /// auto-completes the brief (re-emits `ImplementFlowCompleted` + the Stage 4 offer) without
    /// a session, and the brief enters `Accept` through the normal event path.
    #[tokio::test]
    async fn crash_reconcile_with_sealed_stage3_ledger_suppresses_the_recovery_card() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // The Worker reboots with no live sessions and reports this brief's ledger as sealed.
        let (status, _) = h.reconcile_with(vec![h.brief.brief_id.clone()]).await;
        assert_eq!(status, StatusCode::OK);
        let inbox = h.inbox().await;
        assert!(
            inbox["cards"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["kind"] != "degraded_recovery"),
            "a sealed Stage 3 ledger must never open a recovery card: {inbox}"
        );

        // The Worker's restart reconcile then auto-completes without any session: the brief
        // enters `Accept` through the normal completion + bundle events.
        h.publish(vec![WorkerEvent::ImplementFlowCompleted(
            ImplementFlowCompletedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: integration_branch(&h.brief.brief_id),
                head_commit_sha: "0d3a11e73f4c".to_string(),
                snapshot: sealed_ledger_snapshot(&h.brief.brief_id),
            },
        )])
        .await;
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "0d3a11e73f4c"),
            },
        )])
        .await;

        let (_, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(detail["brief"]["stage"], "accept", "{detail}");
        let _ = h.open_card(&h.brief.brief_id, "stage4_sign_off").await;
        let inbox = h.inbox().await;
        assert!(inbox["cards"].as_array().unwrap().iter().all(|c| {
            !(c["kind"] == "degraded_recovery" && c["brief_id"] == json!(h.brief.brief_id))
        }));
    }

    /// A sanitized snapshot shaped like the real sealed `ledger.md` header
    /// (`state: complete（封账 …）` / `final: ready (<runId>)`).
    fn sealed_ledger_snapshot(
        brief_id: &str,
    ) -> panel_protocol::domain::ImplementFlowLedgerSnapshot {
        panel_protocol::domain::ImplementFlowLedgerSnapshot {
            brief_id: brief_id.to_string(),
            state: panel_protocol::domain::ImplementFlowRunState::Complete,
            integration_branch: integration_branch(brief_id),
            final_review_status: Some("ready (d60fcea5)".to_string()),
            tickets: vec![panel_protocol::domain::ImplementFlowTicketRow {
                ticket_id: "01".to_string(),
                title: "Add widget".to_string(),
                status: "done".to_string(),
                wave: Some(1),
                reviewer_verdict: Some("pass".to_string()),
                note: None,
            }],
            active_summary: String::new(),
            notes_excerpt: String::new(),
            acceptance_guide_excerpt: String::new(),
            acceptance_gate: None,
            updated_at_ms: now_ms(),
        }
    }

    #[tokio::test]
    async fn cancel_brief_endpoint_transitions_stage_closes_cards_and_enqueues_cancel_command() {
        let h = harness().await;
        let card_id = h.reach_spec_gate(&h.brief).await;
        assert!(!card_id.is_empty());

        let (status, body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/cancel", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["brief_id"], h.brief.brief_id);
        assert_eq!(body["stage"], "cancelled");
        assert_eq!(body["closed_card_ids"], json!([card_id]));

        let inbox = h.inbox().await;
        assert!(inbox["cards"].as_array().unwrap().is_empty());

        let brief_after = h
            .state
            .db
            .brief(&h.brief.brief_id)
            .await
            .unwrap()
            .expect("brief row remains in DB");
        assert_eq!(brief_after.stage, WorkflowStage::Cancelled);
        assert!(brief_after.archived_at_ms.is_some());

        // Detail endpoint remains read-only for archived briefs with `archived_at_ms`.
        let (detail_status, detail_body) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(detail_status, StatusCode::OK, "{detail_body}");
        assert_eq!(detail_body["brief"]["brief_id"], h.brief.brief_id);
        assert!(detail_body["brief"]["archived_at_ms"].as_i64().is_some());

        let commands = h.poll().await;
        assert!(commands.iter().any(|c| matches!(
            c,
            HubCommand::CancelBrief(cancel)
                if cancel.brief_id == h.brief.brief_id
                    && cancel.project_id == h.project_id
                    && cancel.integration_branch == integration_branch(&h.brief.brief_id)
        )));

        // Re-cancelling an archived brief returns 409 brief_archived.
        let (again_status, again_body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/cancel", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(again_status, StatusCode::CONFLICT, "{again_body}");
        assert_eq!(again_body["error"], "brief_archived");
    }

    #[tokio::test]
    async fn archive_brief_unaccepted_with_open_cards_converges_and_keeps_cleanup_alerts() {
        let h = harness().await;
        let card_id = h.reach_spec_gate(&h.brief).await;
        assert!(!card_id.is_empty());

        // Also open a WorktreeCleanupFailed alert card on the same brief.
        h.publish(vec![WorkerEvent::WorktreeCleanupFailed(
            WorktreeCleanupFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: Some(h.brief.brief_id.clone()),
                failed_paths: vec![format!(
                    "<WORKTREES_DIR>/{}/{}-integration",
                    h.project_id, h.brief.brief_id
                )],
                failed_branches: vec![integration_branch(&h.brief.brief_id)],
                reason: "busy mount".to_string(),
            },
        )])
        .await;

        let mut events_rx = h.state.web.events.subscribe();

        // Archiving an unaccepted brief with open workflow cards succeeds, supersedes workflow
        // cards, keeps WorktreeCleanupFailed open, transitions to Cancelled, sets archived_at_ms,
        // and enqueues HubCommand::ArchiveBrief { already_accepted: false }.
        let (status, body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/archive", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["brief_id"], h.brief.brief_id);
        assert!(body["archived_at_ms"].as_i64().is_some());

        let mut saw_stage_changed = false;
        let mut saw_brief_archived = false;
        let mut saw_workflow_superseded = false;
        while let Ok(event) = events_rx.try_recv() {
            match event {
                HubEvent::ProjectStageChanged {
                    brief_id: Some(bid),
                    to: WorkflowStage::Cancelled,
                    ..
                } if bid == h.brief.brief_id => saw_stage_changed = true,
                HubEvent::BriefArchived {
                    brief_id,
                    accepted_mode,
                    ..
                } if brief_id == h.brief.brief_id => {
                    assert_eq!(accepted_mode, None);
                    saw_brief_archived = true;
                }
                HubEvent::AttentionCardSuperseded { card_id: cid, .. } if cid == card_id => {
                    saw_workflow_superseded = true
                }
                _ => {}
            }
        }
        assert!(saw_stage_changed);
        assert!(saw_brief_archived);
        assert!(saw_workflow_superseded);

        // Workflow card is superseded, WorktreeCleanupFailed alert remains open in inbox.
        let inbox = h.inbox().await;
        let cards = inbox["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 1, "{inbox}");
        assert_eq!(cards[0]["kind"], "worktree_cleanup_failed");
        assert_eq!(cards[0]["tier"], "tier_1");

        // Command enqueued is ArchiveBrief { already_accepted: false }.
        let commands = h.poll().await;
        assert!(commands.iter().any(|c| matches!(
            c,
            HubCommand::ArchiveBrief(cmd)
                if cmd.brief_id == h.brief.brief_id
                    && cmd.project_id == h.project_id
                    && !cmd.already_accepted
        )));

        // Excluded from default project brief list, included when `?include_archived=true`.
        let (list_status, list_body) = h
            .get_json(&format!("/api/v1/projects/{}/briefs", h.project_id))
            .await;
        assert_eq!(list_status, StatusCode::OK);
        assert!(list_body.as_array().unwrap().is_empty());

        let (all_status, all_body) = h
            .get_json(&format!(
                "/api/v1/projects/{}/briefs?include_archived=true",
                h.project_id
            ))
            .await;
        assert_eq!(all_status, StatusCode::OK, "{all_body}");
        let all_briefs = all_body.as_array().unwrap();
        assert_eq!(all_briefs.len(), 1);
        assert_eq!(all_briefs[0]["brief_id"], h.brief.brief_id);
        assert!(all_briefs[0]["archived_at_ms"].as_i64().is_some());

        // Detail returns archived brief read-only with `archived_at_ms`.
        let (detail_status, detail_body) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(detail_status, StatusCode::OK, "{detail_body}");
        assert_eq!(detail_body["brief"]["brief_id"], h.brief.brief_id);
        assert!(detail_body["brief"]["archived_at_ms"].as_i64().is_some());

        // Re-archiving keeps idempotent 409 conflict ("already archived").
        let (again_status, again_body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/archive", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(again_status, StatusCode::CONFLICT, "{again_body}");
        assert_eq!(again_body["error"], "conflict");
        assert!(again_body["message"]
            .as_str()
            .unwrap()
            .contains("already archived"));
    }

    #[tokio::test]
    async fn acceptance_finalized_auto_archives_and_failed_keeps_unarchived() {
        let h = harness().await;
        h.reach_spec_gate(&h.brief).await;

        // AcceptanceFinalizeFailed keeps the brief unaccepted and unarchived.
        h.publish(vec![WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: h.brief.brief_id.clone(),
                target_branch: "main".to_string(),
                head_commit_sha: "2222222".to_string(),
                reason: "CONFLICT (content): Merge conflict in src/lib.rs".to_string(),
                conflict_files: vec!["src/lib.rs".to_string()],
            },
        )])
        .await;
        let row = h.state.db.brief(&h.brief.brief_id).await.unwrap().unwrap();
        assert!(row.accepted_at_ms.is_none());
        assert_eq!(row.accepted_mode, None);
        assert!(row.archived_at_ms.is_none());

        // AcceptanceFinalized (TagArchive) records accepted_at_ms, accepted_mode, auto-archives,
        // and emits BriefArchived with accepted_mode = "tag_archive".
        let mut events_rx = h.state.web.events.subscribe();
        h.publish(vec![WorkerEvent::AcceptanceFinalized(
            AcceptanceFinalizedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                mode: FinalizeAcceptanceMode::TagArchive,
                commit_sha: "2222222".to_string(),
                target_branch: None,
                tag: Some(format!("refs/tags/panel/{}/accepted", h.brief.brief_id)),
            },
        )])
        .await;
        let row = h.state.db.brief(&h.brief.brief_id).await.unwrap().unwrap();
        assert!(row.accepted_at_ms.is_some());
        assert_eq!(row.accepted_mode, Some(FinalizeAcceptanceMode::TagArchive));
        assert!(row.archived_at_ms.is_some());

        let mut saw_brief_archived = false;
        while let Ok(event) = events_rx.try_recv() {
            if matches!(
                event,
                HubEvent::BriefArchived {
                    brief_id,
                    accepted_mode: Some(mode),
                    ..
                } if brief_id == h.brief.brief_id && mode == FinalizeAcceptanceMode::TagArchive
            ) {
                saw_brief_archived = true;
            }
        }
        assert!(saw_brief_archived);

        let (detail_status, detail_body) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(detail_status, StatusCode::OK, "{detail_body}");
        assert_eq!(detail_body["brief"]["accepted_mode"], json!("tag_archive"));

        // AcceptanceFinalized (LocalMerge) records accepted_mode = "local_merge".
        let mut merged_brief = h.brief.clone();
        merged_brief.brief_id = "brief-local-merged".to_string();
        merged_brief.project_id = h.project_id.clone();
        h.state
            .db
            .insert_brief(&merged_brief, &Stage2SubState::SpecFrozen, HEAD_COMMIT)
            .await
            .unwrap();
        let mut events_rx = h.state.web.events.subscribe();
        h.publish(vec![WorkerEvent::AcceptanceFinalized(
            AcceptanceFinalizedEvent {
                project_id: h.project_id.clone(),
                brief_id: merged_brief.brief_id.clone(),
                mode: FinalizeAcceptanceMode::LocalMerge,
                commit_sha: "3333333".to_string(),
                target_branch: Some("main".to_string()),
                tag: None,
            },
        )])
        .await;
        let merged_row = h
            .state
            .db
            .brief(&merged_brief.brief_id)
            .await
            .unwrap()
            .unwrap();
        assert!(merged_row.accepted_at_ms.is_some());
        assert_eq!(
            merged_row.accepted_mode,
            Some(FinalizeAcceptanceMode::LocalMerge)
        );
        assert!(merged_row.archived_at_ms.is_some());

        let mut saw_merged_archived = false;
        while let Ok(event) = events_rx.try_recv() {
            if matches!(
                event,
                HubEvent::BriefArchived {
                    brief_id,
                    accepted_mode: Some(mode),
                    ..
                } if brief_id == merged_brief.brief_id && mode == FinalizeAcceptanceMode::LocalMerge
            ) {
                saw_merged_archived = true;
            }
        }
        assert!(saw_merged_archived);

        let (merged_status, merged_body) = h
            .get_json(&format!("/api/v1/briefs/{}", merged_brief.brief_id))
            .await;
        assert_eq!(merged_status, StatusCode::OK, "{merged_body}");
        assert_eq!(merged_body["brief"]["accepted_mode"], json!("local_merge"));

        // Archiving a legacy accepted-but-not-yet-archived brief sets already_accepted: true.
        let mut legacy_brief = h.brief.clone();
        legacy_brief.brief_id = "brief-legacy-accepted".to_string();
        legacy_brief.project_id = h.project_id.clone();
        h.state
            .db
            .insert_brief(&legacy_brief, &Stage2SubState::SpecFrozen, HEAD_COMMIT)
            .await
            .unwrap();
        h.state
            .db
            .mark_brief_accepted_only(&legacy_brief.brief_id, now_ms())
            .await
            .unwrap();
        let (status, body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/archive", legacy_brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let commands = h.poll().await;
        assert!(commands.iter().any(|c| matches!(
            c,
            HubCommand::ArchiveBrief(cmd)
                if cmd.brief_id == legacy_brief.brief_id && cmd.already_accepted
        )));
    }

    #[tokio::test]
    async fn reconcile_allowlist_includes_empty_projects_and_preserves_cleanup_commands() {
        let h = harness().await;
        h.freeze(&h.brief).await;
        // Second non-anonymous project bound to the same worker with zero unarchived briefs.
        let empty_project_id = h
            .state
            .db
            .insert_project("empty-proj", &h.worker_id)
            .await
            .unwrap();
        // Anonymous project should be excluded from the allowlist.
        let anon_project_id = h
            .state
            .db
            .ensure_anonymous_project(&h.worker_id)
            .await
            .unwrap();
        // Archive one brief so only active briefs appear.
        let mut archived_brief = h.brief.clone();
        archived_brief.brief_id = "brief-archived-only".to_string();
        archived_brief.project_id = h.project_id.clone();
        let archived_brief_id = archived_brief.brief_id.clone();
        h.state
            .db
            .insert_brief(
                &archived_brief,
                &Stage2SubState::WorkerExploring,
                HEAD_COMMIT,
            )
            .await
            .unwrap();
        h.state
            .db
            .archive_brief(&archived_brief_id, now_ms())
            .await
            .unwrap();
        h.state
            .db
            .set_brief_stage(&archived_brief_id, WorkflowStage::Cancelled)
            .await
            .unwrap();

        // Enqueue CancelBrief, ArchiveBrief, and RetryWorktreeCleanup for the cancelled brief.
        h.state
            .gateway
            .enqueue_command(
                &h.worker_id,
                Some(&h.project_id),
                HubCommand::CancelBrief(CancelBriefCommand {
                    project_id: h.project_id.clone(),
                    brief_id: archived_brief_id.clone(),
                    integration_branch: integration_branch(&archived_brief_id),
                }),
            )
            .await
            .unwrap();
        h.state
            .gateway
            .enqueue_command(
                &h.worker_id,
                Some(&h.project_id),
                HubCommand::ArchiveBrief(ArchiveBriefCommand {
                    project_id: h.project_id.clone(),
                    brief_id: archived_brief_id.clone(),
                    already_accepted: false,
                }),
            )
            .await
            .unwrap();
        h.state
            .gateway
            .enqueue_command(
                &h.worker_id,
                Some(&h.project_id),
                HubCommand::RetryWorktreeCleanup(RetryWorktreeCleanupCommand {
                    project_id: h.project_id.clone(),
                    brief_id: Some(archived_brief_id.clone()),
                    target_paths: vec!["<WORKTREES_DIR>/p/stale".to_string()],
                    target_branches: vec![integration_branch(&archived_brief_id)],
                }),
            )
            .await
            .unwrap();

        let (status, directive) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK, "{directive}");

        let allowlist = directive["retained_briefs_by_project"].as_object().unwrap();
        assert_eq!(
            allowlist.get(&h.project_id),
            Some(&json!([h.brief.brief_id]))
        );
        assert_eq!(allowlist.get(&empty_project_id), Some(&json!([])));
        assert!(!allowlist.contains_key(&anon_project_id));

        // None of the three cleanup/archive/cancel commands should be dropped by reconcile.
        let commands = h.poll().await;
        assert!(commands
            .iter()
            .any(|c| matches!(c, HubCommand::CancelBrief(_))));
        assert!(commands
            .iter()
            .any(|c| matches!(c, HubCommand::ArchiveBrief(_))));
        assert!(commands
            .iter()
            .any(|c| matches!(c, HubCommand::RetryWorktreeCleanup(_))));
    }

    #[tokio::test]
    async fn worktree_cleanup_failed_alert_dedups_survives_archive_and_routes_retry_and_dismiss() {
        let h = harness().await;
        h.freeze(&h.brief).await;
        // Cancel and archive the brief first.
        let (status, _) = h
            .post_json(
                &format!("/api/v1/briefs/{}/cancel", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let _ = h.poll().await;

        let path_v1 = format!(
            "<WORKTREES_DIR>/{}/{}-integration.stale-1",
            h.project_id, h.brief.brief_id
        );
        let path_v2 = format!(
            "<WORKTREES_DIR>/{}/{}-integration.stale-2",
            h.project_id, h.brief.brief_id
        );
        let branch_v2 = integration_branch(&h.brief.brief_id);

        h.publish(vec![WorkerEvent::WorktreeCleanupFailed(
            WorktreeCleanupFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: Some(h.brief.brief_id.clone()),
                failed_paths: vec![path_v1],
                failed_branches: vec![],
                reason: "EACCES v1".to_string(),
            },
        )])
        .await;
        h.publish(vec![WorkerEvent::WorktreeCleanupFailed(
            WorktreeCleanupFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: Some(h.brief.brief_id.clone()),
                failed_paths: vec![path_v2.clone()],
                failed_branches: vec![branch_v2.clone()],
                reason: "EACCES v2".to_string(),
            },
        )])
        .await;

        // Only the refreshed open alert card should remain in the inbox.
        let inbox = h.inbox().await;
        let cards = inbox["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 1, "{inbox}");
        let card_id = cards[0]["card_id"].as_str().unwrap().to_string();
        assert_eq!(cards[0]["kind"], "worktree_cleanup_failed");
        assert!(cards[0]["question"].as_str().unwrap().contains("EACCES v2"));

        // Retry resolves the card and enqueues RetryWorktreeCleanup with verbatim targets.
        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{card_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_RETRY_WORKTREE_CLEANUP }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["resolved_card_ids"], json!([card_id]));

        let commands = h.poll().await;
        assert!(commands.iter().any(|c| matches!(
            c,
            HubCommand::RetryWorktreeCleanup(cmd)
                if cmd.project_id == h.project_id
                    && cmd.brief_id.as_deref() == Some(h.brief.brief_id.as_str())
                    && cmd.target_paths == vec![path_v2.clone()]
                    && cmd.target_branches == vec![branch_v2.clone()]
        )));

        // Re-open alert and dismiss: resolves without dispatching any command.
        h.publish(vec![WorkerEvent::WorktreeCleanupFailed(
            WorktreeCleanupFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: Some(h.brief.brief_id.clone()),
                failed_paths: vec![path_v2],
                failed_branches: vec![branch_v2],
                reason: "still busy".to_string(),
            },
        )])
        .await;
        let inbox = h.inbox().await;
        let card_id_2 = inbox["cards"][0]["card_id"].as_str().unwrap().to_string();
        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{card_id_2}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_DISMISS_WORKTREE_CLEANUP }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["resolved_card_ids"], json!([card_id_2]));
        assert!(h.inbox().await["cards"].as_array().unwrap().is_empty());
        assert!(h.poll().await.is_empty());
    }

    #[tokio::test]
    async fn spec_query_error_is_persisted_and_broadcast() {
        let h = harness().await;
        h.freeze(&h.brief).await;

        h.publish(vec![WorkerEvent::SpecQueryAnswered(
            SpecQueryAnsweredEvent {
                project_id: h.project_id.clone(),
                result: SpecQueryResult {
                    query_id: "sq-err-1".to_string(),
                    brief_id: h.brief.brief_id.clone(),
                    question: "Summarize".to_string(),
                    answer: String::new(),
                    cited_files: vec![],
                    answered_at_ms: now_ms(),
                    error: Some("pi exited with code 1".to_string()),
                },
            },
        )])
        .await;

        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(
            detail["spec_queries"][0]["error"],
            json!("pi exited with code 1")
        );
    }

    #[tokio::test]
    async fn resolve_card_cancel_brief_emits_single_superseded_and_cold_resume_guards_open_card() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        let (status, _) = h.reconcile().await;
        assert_eq!(status, StatusCode::OK);
        let recovery_card_id = h.open_card(&h.brief.brief_id, "degraded_recovery").await;

        let sse_response = h
            .app
            .clone()
            .oneshot(with_session(
                empty_request("GET", "/api/v1/events/stream"),
                &h.cookie,
            ))
            .await
            .expect("route");
        assert_eq!(sse_response.status(), StatusCode::OK);
        let mut stream = sse_response.into_body();

        let (status, reply) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{recovery_card_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_CANCEL_BRIEF }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["chosen_option_id"], json!(CARD_OPTION_CANCEL_BRIEF));

        let mut superseded_ids = Vec::new();
        while let Ok(Some(Ok(frame))) =
            tokio::time::timeout(Duration::from_millis(100), stream.frame()).await
        {
            if let Ok(data) = frame.into_data() {
                if let Ok(text) = std::str::from_utf8(&data) {
                    if let Some((name, payload)) = parse_frame(text) {
                        if name == "attention_card_superseded" {
                            if let Some(id) = payload["data"]["card_id"].as_str() {
                                superseded_ids.push(id.to_string());
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(superseded_ids, vec![recovery_card_id.clone()]);

        // Attempting a second resolve (Cold Resume) against a closed card returns 409 Conflict
        // and does not enqueue DispatchImplementFlow.
        let (status, err_body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{recovery_card_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_STAGE3_COLD_RESUME }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{err_body}");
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

    async fn harness_with_state(mcp: BlindMcpClient) -> (Harness, AppState) {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open database");
        db.init().await.expect("init schema");
        bootstrap_admin_user(&db, USERNAME, PASSWORD)
            .await
            .expect("commander account");

        let state = AppState::new(db, AuthConfig::default()).with_stage2_engine(mcp);
        let app = router(state.clone());

        let mut h = Harness {
            _dir: dir,
            state: state.clone(),
            app,
            worker_id: String::new(),
            node_token: String::new(),
            project_id: String::new(),
            brief: sample_brief(false),
            cookie: String::new(),
            csrf: String::new(),
            seq: Cell::new(0),
            unacked: RefCell::new(Vec::new()),
        };
        let (cookie, csrf) = h.login().await;
        h.cookie = cookie;
        h.csrf = csrf;

        let (worker_id, node_token) = h.issue_worker_token().await;
        h.worker_id = worker_id;
        h.node_token = node_token;
        h.project_id = h.bind_project("panel").await;
        h.brief.project_id = h.project_id.clone();
        (h, state)
    }

    fn sample_grill_question(id: &str) -> panel_protocol::domain::OpenQuestion {
        panel_protocol::domain::OpenQuestion {
            question_id: id.to_string(),
            question: format!("Question {id}?"),
            options: vec!["Option A".to_string(), "Option B".to_string()],
            mandatory: true,
            answer: None,
            recommended: Some("Option A".to_string()),
            allow_custom_answer: true,
        }
    }

    async fn wait_for_substate(state: &AppState, brief_id: &str, expected: Stage2SubState) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let row = state
                .db
                .brief(brief_id)
                .await
                .expect("brief")
                .expect("exists");
            if row.stage2_substate == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected:?}, current={:?}",
                row.stage2_substate
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    #[tokio::test]
    async fn rounds_api_requires_auth_and_returns_404_for_missing_brief_or_round() {
        let h = harness().await;
        h.freeze(&h.brief).await;

        let (unauth_list, _, _) = h
            .send(empty_request(
                "GET",
                &format!("/api/v1/briefs/{}/rounds", h.brief.brief_id),
            ))
            .await;
        assert_eq!(unauth_list, StatusCode::UNAUTHORIZED);

        let (unauth_one, _, _) = h
            .send(empty_request(
                "GET",
                &format!("/api/v1/briefs/{}/rounds/1", h.brief.brief_id),
            ))
            .await;
        assert_eq!(unauth_one, StatusCode::UNAUTHORIZED);

        let (missing_brief_list, _) = h.get_json("/api/v1/briefs/no-such-brief/rounds").await;
        assert_eq!(missing_brief_list, StatusCode::NOT_FOUND);

        let (missing_brief_one, _) = h.get_json("/api/v1/briefs/no-such-brief/rounds/1").await;
        assert_eq!(missing_brief_one, StatusCode::NOT_FOUND);

        let (missing_round, _) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds/99", h.brief.brief_id))
            .await;
        assert_eq!(missing_round, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn rounds_api_tracks_reject_refine_freeze_outcomes_decisions_and_sse_superseded() {
        use crate::workflow_engine::{
            CARD_OPTION_FINISH_GRILL, CARD_OPTION_REFINE_MCP_SOLUTION,
            CARD_OPTION_REJECT_AND_RE_EXPLORE,
        };
        use panel_protocol::domain::GlossaryEntryDraft;
        use panel_protocol::wire::{Stage2CompareCompletedEvent, Stage2ExploreCompletedEvent};

        let server = crate::mcp_client::mock::MockSolutionMcp::start(
            crate::mcp_client::mock::Script::Succeeds {
                proposal: Box::new(crate::mcp_client::fixtures::sample_mcp_proposal()),
                running_polls: 0,
            },
        )
        .await;
        let (h, state) = harness_with_state(
            BlindMcpClient::new(server.endpoint(), "mcp_live_test_token")
                .with_policy(crate::mcp_client::McpCallPolicy::with_short_budgets()),
        )
        .await;

        h.freeze(&h.brief).await;

        // Round 1: explore (with 1 grill question) -> finish_grill -> MCP -> compare -> reject_and_re_explore
        let r1_draft = DomainDocDraft {
            glossary_updates: vec![GlossaryEntryDraft {
                term: "RoundOneTerm".to_string(),
                definition: "Drafted in round 1".to_string(),
                section: None,
            }],
            adr_drafts: vec![],
        };
        let _ = h
            .publish(vec![WorkerEvent::Stage2ExploreCompleted(
                Stage2ExploreCompletedEvent {
                    brief_id: h.brief.brief_id.clone(),
                    proposal_round: 1,
                    repo_facts: sample_repo_facts(),
                    worker_proposal: sample_worker_proposal(),
                    grill_questions: vec![sample_grill_question("q-r1")],
                    exposed_files: vec!["crates/panel-hub/src/web_api.rs".to_string()],
                    domain_doc_draft: Some(r1_draft),
                },
            )])
            .await;
        let grill1_id = h.open_card(&h.brief.brief_id, "stage2_grill").await;
        let (status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{grill1_id}/resolve"),
                &json!({
                    "chosen_option_id": CARD_OPTION_FINISH_GRILL,
                    "open_question_answers": [{ "question_id": "q-r1", "answer": "Option A" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);

        wait_for_substate(&state, &h.brief.brief_id, Stage2SubState::WorkerComparing).await;
        let mut r1_report = sample_report(false, 1);
        r1_report.brief_id = h.brief.brief_id.clone();
        r1_report.project_id = h.brief.project_id.clone();
        r1_report.execution_plan.brief_id = h.brief.brief_id.clone();
        let _ = h
            .publish(vec![WorkerEvent::Stage2CompareCompleted(
                Stage2CompareCompletedEvent {
                    brief_id: h.brief.brief_id.clone(),
                    proposal_round: 1,
                    report: r1_report,
                },
            )])
            .await;
        let gate1_id = h.open_card(&h.brief.brief_id, "stage2_spec_gate").await;

        let sse_response = h
            .app
            .clone()
            .oneshot(with_session(
                empty_request("GET", "/api/v1/events/stream"),
                &h.cookie,
            ))
            .await
            .expect("route");
        let mut stream = sse_response.into_body();

        let (status, reply1) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate1_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_REJECT_AND_RE_EXPLORE, "note": "re-explore" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply1}");
        assert_eq!(reply1["resolved_card_ids"], json!([]));

        let frames = collect_frames(&mut stream, &["attention_card_superseded"]).await;
        let superseded_events: Vec<String> = frames
            .into_iter()
            .filter(|(name, _)| name == "attention_card_superseded")
            .filter_map(|(_, payload)| payload["data"]["card_id"].as_str().map(ToString::to_string))
            .collect();
        assert_eq!(superseded_events, vec![gate1_id.clone()]);
        let gate1_card = state
            .db
            .attention_card(&gate1_id)
            .await
            .expect("card")
            .expect("exists");
        assert_eq!(gate1_card.status, AttentionStatus::Superseded);

        // Round 2: explore (with 1 more grill question -> 2 total) -> finish_grill -> MCP -> compare -> refine_mcp_solution
        let _ = h.poll().await;
        let _ = h
            .publish(vec![WorkerEvent::Stage2ExploreCompleted(
                Stage2ExploreCompletedEvent {
                    brief_id: h.brief.brief_id.clone(),
                    proposal_round: 2,
                    repo_facts: sample_repo_facts(),
                    worker_proposal: sample_worker_proposal(),
                    grill_questions: vec![sample_grill_question("q-r2")],
                    exposed_files: vec![],
                    domain_doc_draft: None,
                },
            )])
            .await;
        let grill2_id = h.open_card(&h.brief.brief_id, "stage2_grill").await;
        let (status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{grill2_id}/resolve"),
                &json!({
                    "chosen_option_id": CARD_OPTION_FINISH_GRILL,
                    "open_question_answers": [{ "question_id": "q-r2", "answer": "Option B" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);

        wait_for_substate(&state, &h.brief.brief_id, Stage2SubState::WorkerComparing).await;
        let mut r2_report = sample_report(false, 2);
        r2_report.brief_id = h.brief.brief_id.clone();
        r2_report.project_id = h.brief.project_id.clone();
        r2_report.execution_plan.brief_id = h.brief.brief_id.clone();
        let _ = h
            .publish(vec![WorkerEvent::Stage2CompareCompleted(
                Stage2CompareCompletedEvent {
                    brief_id: h.brief.brief_id.clone(),
                    proposal_round: 2,
                    report: r2_report,
                },
            )])
            .await;
        let gate2_id = h.open_card(&h.brief.brief_id, "stage2_spec_gate").await;
        let (status, reply2) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate2_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_REFINE_MCP_SOLUTION, "note": "refine mcp" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply2}");
        let gate2_card = state
            .db
            .attention_card(&gate2_id)
            .await
            .expect("card")
            .expect("exists");
        assert_eq!(gate2_card.status, AttentionStatus::Superseded);

        // Round 3: refine_mcp_solution goes straight to McpSolving -> WorkerComparing -> approve_and_freeze
        wait_for_substate(&state, &h.brief.brief_id, Stage2SubState::WorkerComparing).await;
        let mut r3_report = sample_report(false, 3);
        r3_report.brief_id = h.brief.brief_id.clone();
        r3_report.project_id = h.brief.project_id.clone();
        r3_report.execution_plan.brief_id = h.brief.brief_id.clone();
        let _ = h
            .publish(vec![WorkerEvent::Stage2CompareCompleted(
                Stage2CompareCompletedEvent {
                    brief_id: h.brief.brief_id.clone(),
                    proposal_round: 3,
                    report: r3_report,
                },
            )])
            .await;
        let gate3_id = h.open_card(&h.brief.brief_id, "stage2_spec_gate").await;
        let (status, reply3) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate3_id}/resolve"),
                &json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q1", "answer": "yes" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply3}");

        // Verify GET /api/v1/briefs/{brief_id}/rounds
        let (status, rounds_body) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{rounds_body}");
        let rounds = rounds_body["rounds"].as_array().expect("rounds array");
        assert_eq!(rounds.len(), 3);

        assert_eq!(rounds[0]["round"], json!(1));
        assert_eq!(rounds[0]["outcome"], json!("superseded"));
        assert_eq!(rounds[0]["decision"], json!("reject_and_re_explore"));
        assert_eq!(rounds[0]["qa_count"], json!(1));
        assert_eq!(rounds[0]["has_comparison_report"], json!(true));

        assert_eq!(rounds[1]["round"], json!(2));
        assert_eq!(rounds[1]["outcome"], json!("superseded"));
        assert_eq!(rounds[1]["decision"], json!("refine_mcp_solution"));
        assert_eq!(rounds[1]["qa_count"], json!(1));
        assert_eq!(rounds[1]["has_comparison_report"], json!(true));

        assert_eq!(rounds[2]["round"], json!(3));
        assert_eq!(rounds[2]["outcome"], json!("frozen"));
        assert_eq!(rounds[2]["decision"], json!("approve_and_freeze"));
        assert_eq!(rounds[2]["qa_count"], json!(1));
        assert_eq!(rounds[2]["has_comparison_report"], json!(true));

        // Verify GET /api/v1/briefs/{brief_id}/rounds/{round}
        let (status, r1_detail) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds/1", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{r1_detail}");
        assert_eq!(r1_detail["round"], json!(1));
        assert_eq!(
            r1_detail["domain_doc_draft"]["glossary_updates"][0]["term"],
            json!("RoundOneTerm")
        );
        assert_eq!(
            r1_detail["grill_ledger"]["qa_history"]
                .as_array()
                .expect("qa_history")
                .len(),
            1
        );

        let (status, r3_detail) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds/3", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{r3_detail}");
        assert_eq!(r3_detail["round"], json!(3));
        assert_eq!(
            r3_detail["grill_ledger"]["qa_history"]
                .as_array()
                .expect("qa_history")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn rounds_api_handles_in_flight_cancelled_and_deleted_gate_card() {
        let h = harness().await;
        h.freeze(&h.brief).await;

        // Active brief in Stage 2: round 1 is in_flight with no decision.
        let (status, body) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["rounds"].as_array().expect("rounds").len(), 1);
        assert_eq!(body["rounds"][0]["outcome"], json!("in_flight"));
        assert_eq!(body["rounds"][0]["decision"], Value::Null);

        // Drive to an open Stage2SpecGate card, then delete it via DELETE /attention-inbox/{card_id}.
        let mut r1_report = sample_report(true, 1);
        r1_report.brief_id = h.brief.brief_id.clone();
        r1_report.project_id = h.brief.project_id.clone();
        r1_report.execution_plan.brief_id = h.brief.brief_id.clone();
        let _ = h
            .publish(vec![
                WorkerEvent::Stage2ExploreCompleted(
                    panel_protocol::wire::Stage2ExploreCompletedEvent {
                        brief_id: h.brief.brief_id.clone(),
                        proposal_round: 1,
                        repo_facts: sample_repo_facts(),
                        worker_proposal: sample_worker_proposal(),
                        grill_questions: vec![],
                        exposed_files: vec![],
                        domain_doc_draft: None,
                    },
                ),
                WorkerEvent::Stage2CompareCompleted(
                    panel_protocol::wire::Stage2CompareCompletedEvent {
                        brief_id: h.brief.brief_id.clone(),
                        proposal_round: 1,
                        report: r1_report,
                    },
                ),
            ])
            .await;
        let gate_id = h.open_card(&h.brief.brief_id, "stage2_spec_gate").await;

        let (del_status, _, del_body) = h
            .send(with_csrf(
                with_session(
                    empty_request(
                        "DELETE",
                        &format!("/api/v1/attention-inbox/{gate_id}?reason=ignored"),
                    ),
                    &h.cookie,
                ),
                &h.csrf,
            ))
            .await;
        assert_eq!(del_status, StatusCode::OK, "{del_body}");

        let (status, after_del) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{after_del}");
        assert_eq!(after_del["rounds"][0]["outcome"], json!("in_flight"));
        assert_eq!(after_del["rounds"][0]["decision"], Value::Null);

        // Cancel the brief in Stage 2: round 1 outcome becomes cancelled.
        let (cancel_status, cancel_body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/cancel", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(cancel_status, StatusCode::OK, "{cancel_body}");

        let (status, after_cancel) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{after_cancel}");
        assert_eq!(after_cancel["rounds"][0]["outcome"], json!("cancelled"));
        assert_eq!(after_cancel["rounds"][0]["decision"], Value::Null);
    }

    #[tokio::test]
    async fn unmanaged_pi_idle_card_reply_and_feedback_unlock_keep_non_pi_guarded() {
        let h = harness().await;

        // 1. Live unmanaged pi session + idle event -> card offers reply_unmanaged_pi + dismiss_notice.
        h.publish(vec![
            WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: "pi-sess-1".to_string(),
                managed: false,
                agent_kind: Some(AgentRuntimeKind::Pi),
                state: AgentRunState::Idle,
                active_tool: None,
                tool_started_at_ms: None,
                cwd: Some("<HOME>/demo".to_string()),
                session_label: Some("demo".to_string()),
                reported_at_ms: 1_732_000_000_000,
            }),
            WorkerEvent::UnmanagedInteractiveIdleReported(UnmanagedInteractiveIdleReportedEvent {
                session_id: "pi-sess-1".to_string(),
                project_id: Some(panel_protocol::anonymous_project_id(&h.worker_id)),
                agent_kind: Some(AgentRuntimeKind::Pi),
                session_cwd: Some("<HOME>/demo".to_string()),
                session_label: Some("demo".to_string()),
                last_turn_duration_ms: 5_000,
                turn_summary: Some("Should I apply plan A?".to_string()),
                reported_at_ms: 1_732_000_005_000,
            }),
            WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: "oc-sess-1".to_string(),
                managed: false,
                agent_kind: Some(AgentRuntimeKind::OpenCode),
                state: AgentRunState::Idle,
                active_tool: None,
                tool_started_at_ms: None,
                cwd: Some("<HOME>/demo".to_string()),
                session_label: Some("oc".to_string()),
                reported_at_ms: 1_732_000_000_000,
            }),
            WorkerEvent::UnmanagedInteractiveIdleReported(UnmanagedInteractiveIdleReportedEvent {
                session_id: "oc-sess-1".to_string(),
                project_id: Some(panel_protocol::anonymous_project_id(&h.worker_id)),
                agent_kind: Some(AgentRuntimeKind::OpenCode),
                session_cwd: Some("<HOME>/demo".to_string()),
                session_label: Some("oc".to_string()),
                last_turn_duration_ms: 5_000,
                turn_summary: Some("OpenCode done".to_string()),
                reported_at_ms: 1_732_000_006_000,
            }),
        ])
        .await;

        let (inbox_status, inbox) = h.get_json("/api/v1/attention-inbox").await;
        assert_eq!(inbox_status, StatusCode::OK);
        let cards = inbox["cards"].as_array().expect("cards array");
        let pi_card = cards
            .iter()
            .find(|c| c["session_id"] == "pi-sess-1")
            .expect("pi idle card");
        let pi_opts: Vec<&str> = pi_card["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["option_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            pi_opts,
            vec![CARD_OPTION_REPLY_UNMANAGED_PI, CARD_OPTION_DISMISS_NOTICE]
        );

        let oc_card = cards
            .iter()
            .find(|c| c["session_id"] == "oc-sess-1")
            .expect("opencode idle card");
        let oc_opts: Vec<&str> = oc_card["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["option_id"].as_str().unwrap())
            .collect();
        assert_eq!(oc_opts, vec![CARD_OPTION_DISMISS_NOTICE]);

        // Empty note is rejected with 400.
        let pi_card_id = pi_card["card_id"].as_str().unwrap();
        let (empty_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{pi_card_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_REPLY_UNMANAGED_PI, "note": "   " }),
            )
            .await;
        assert_eq!(empty_status, StatusCode::BAD_REQUEST);

        // Non-empty note resolves the card and enqueues HubCommand::InjectFeedback.
        let (ok_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{pi_card_id}/resolve"),
                &json!({
                    "chosen_option_id": CARD_OPTION_REPLY_UNMANAGED_PI,
                    "note": "Proceed with plan A"
                }),
            )
            .await;
        assert_eq!(ok_status, StatusCode::OK);

        // Fleet feedback works for live unmanaged pi (200), blocked for opencode (409), abort blocked for all unmanaged (409).
        let (fb_pi, _) = h
            .post_json(
                "/api/v1/sessions/pi-sess-1/feedback",
                &json!({ "message": "Summarize next" }),
            )
            .await;
        assert_eq!(fb_pi, StatusCode::OK);

        let (fb_oc, _) = h
            .post_json(
                "/api/v1/sessions/oc-sess-1/feedback",
                &json!({ "message": "Hello" }),
            )
            .await;
        assert_eq!(fb_oc, StatusCode::CONFLICT);

        let (abort_pi, _) = h
            .post_json(
                "/api/v1/sessions/pi-sess-1/abort",
                &json!({ "reason": "stop" }),
            )
            .await;
        assert_eq!(abort_pi, StatusCode::CONFLICT);

        // Ending pi session blocks further feedback with 409.
        h.publish(vec![WorkerEvent::SessionEnded(SessionEndedEvent {
            session_id: "pi-sess-1".to_string(),
            managed: false,
            final_state: AgentRunState::Completed,
        })])
        .await;
        let (fb_ended, _) = h
            .post_json(
                "/api/v1/sessions/pi-sess-1/feedback",
                &json!({ "message": "Too late" }),
            )
            .await;
        assert_eq!(fb_ended, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn stage2_conversational_grill_wrap_up_return_freeze_and_reconcile() {
        use panel_protocol::domain::{Stage2SpecSnapshot, Stage2TicketSummary};
        use panel_protocol::wire::{
            ReconcileDirective, Stage2GrillDispatchMode, Stage2GrillTurnCompletedEvent,
            Stage2WrapUpCompletedEvent,
        };
        use panel_protocol::{
            CARD_OPTION_REPLY_GRILL, CARD_OPTION_RETURN_TO_GRILL, CARD_OPTION_WRAP_UP_GRILL,
        };

        let h = harness().await;
        let mut brief = h.brief.clone();
        brief.brief_id = "brief_grill_conv".to_string();
        h.freeze(&brief).await;

        // Turn 1: Worker completes initial grill turn.
        h.publish(vec![WorkerEvent::Stage2GrillTurnCompleted(
            Stage2GrillTurnCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                turn_index: 1,
                assistant_message: "请问需要支持多分支并发吗？".to_string(),
                rolled_back_paths: vec!["src/lib.rs".to_string()],
            },
        )])
        .await;

        let (_, inbox1) = h.get_json("/api/v1/attention-inbox").await;
        let card1 = inbox1["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == "stage2_grill")
            .unwrap()
            .clone();
        let card1_id = card1["card_id"].as_str().unwrap();

        // Empty reply_grill note is rejected with 422.
        let (empty_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{card1_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_REPLY_GRILL, "note": "   " }),
            )
            .await;
        assert_eq!(empty_status, StatusCode::UNPROCESSABLE_ENTITY);

        // Non-empty reply_grill transitions back to WorkerExploring and dispatches CommanderReply.
        let (reply_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{card1_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_REPLY_GRILL, "note": "需要支持" }),
            )
            .await;
        assert_eq!(reply_status, StatusCode::OK);
        let cmds = h.poll().await;
        assert!(cmds.iter().any(|c| matches!(
            c,
            HubCommand::DispatchStage2Grill(cmd)
                if matches!(cmd.mode, Stage2GrillDispatchMode::CommanderReply { ref message } if message == "需要支持")
                && cmd.chat_history.len() == 2
        )));

        // Simulate Worker reconnect while in WorkerExploring with no active Stage2 session -> auto-recovers.
        let (rec_status, rec_body) = h.reconcile().await;
        assert_eq!(rec_status, StatusCode::OK);
        let directive: ReconcileDirective = serde_json::from_value(rec_body).unwrap();
        assert!(directive
            .reenqueue_commands
            .iter()
            .any(|env| matches!(env.command, HubCommand::DispatchStage2Grill(_))));

        // Turn 2: Worker finishes turn 2 -> Commander triggers wrap_up_grill.
        h.publish(vec![WorkerEvent::Stage2GrillTurnCompleted(
            Stage2GrillTurnCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                turn_index: 2,
                assistant_message: "已明确，可以收尾。".to_string(),
                rolled_back_paths: vec![],
            },
        )])
        .await;
        let (_, inbox2) = h.get_json("/api/v1/attention-inbox").await;
        let card2_id = inbox2["cards"][0]["card_id"].as_str().unwrap().to_string();
        let (wrap_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{card2_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
            )
            .await;
        assert_eq!(wrap_status, StatusCode::OK);
        let wrap_cmds = h.poll().await;
        assert!(wrap_cmds.iter().any(|c| matches!(
            c,
            HubCommand::DispatchStage2Grill(cmd)
                if matches!(cmd.mode, Stage2GrillDispatchMode::WrapUp { .. })
        )));

        // Worker emits Stage2WrapUpCompleted -> WaitDecision + Stage2SpecGate card.
        let snapshot = Stage2SpecSnapshot {
            brief_id: brief.brief_id.clone(),
            proposal_round: 1,
            integration_branch: format!("panel/{}/integration", brief.brief_id),
            head_commit_sha: "deadbeef".to_string(),
            spec_path: format!(".scratch/{}/spec.md", brief.brief_id),
            spec_markdown: "# Spec\n".to_string(),
            tickets: vec![Stage2TicketSummary {
                number: "01".to_string(),
                slug: "core".to_string(),
                title: "核心实现".to_string(),
                status: "ready-for-agent".to_string(),
                blocked_by: vec![],
                path: format!(".scratch/{}/issues/01-core.md", brief.brief_id),
                markdown: "# 01: 核心实现\n".to_string(),
            }],
            domain_doc_commit_sha: Some("cafe1234".to_string()),
            domain_doc_diff: "diff --git a/GLOSSARY.md b/GLOSSARY.md".to_string(),
        };
        h.publish(vec![WorkerEvent::Stage2WrapUpCompleted(
            Stage2WrapUpCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                snapshot: snapshot.clone(),
            },
        )])
        .await;

        // Round endpoint exposes chat_turns and spec_snapshot.
        let (round_status, round_body) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds/1", brief.brief_id))
            .await;
        assert_eq!(round_status, StatusCode::OK);
        assert_eq!(round_body["chat_turns"].as_array().unwrap().len(), 3);
        assert_eq!(round_body["spec_snapshot"]["head_commit_sha"], "deadbeef");

        // Gate card: empty return_to_grill is rejected (422); non-empty dispatches ReviseFromDecision.
        let (_, inbox3) = h.get_json("/api/v1/attention-inbox").await;
        let gate_id = inbox3["cards"][0]["card_id"].as_str().unwrap().to_string();
        let (empty_ret, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_RETURN_TO_GRILL, "note": "" }),
            )
            .await;
        assert_eq!(empty_ret, StatusCode::UNPROCESSABLE_ENTITY);

        let (ret_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_RETURN_TO_GRILL, "note": "补充验收命令" }),
            )
            .await;
        assert_eq!(ret_status, StatusCode::OK);
        let ret_cmds = h.poll().await;
        assert!(ret_cmds.iter().any(|c| matches!(
            c,
            HubCommand::DispatchStage2Grill(cmd)
                if matches!(cmd.mode, Stage2GrillDispatchMode::ReviseFromDecision { ref feedback } if feedback == "补充验收命令")
        )));

        // Simulate Turn 3 -> WrapUp -> Stage2WrapUpCompleted -> approve_and_freeze -> DispatchImplementFlow.
        h.publish(vec![WorkerEvent::Stage2GrillTurnCompleted(
            Stage2GrillTurnCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                turn_index: 3,
                assistant_message: "已补充。".to_string(),
                rolled_back_paths: vec![],
            },
        )])
        .await;
        let (_, inbox4) = h.get_json("/api/v1/attention-inbox").await;
        let card4_id = inbox4["cards"][0]["card_id"].as_str().unwrap().to_string();
        h.post_json(
            &format!("/api/v1/attention-inbox/{card4_id}/resolve"),
            &json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
        )
        .await;
        h.publish(vec![WorkerEvent::Stage2WrapUpCompleted(
            Stage2WrapUpCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                snapshot,
            },
        )])
        .await;
        let (_, inbox5) = h.get_json("/api/v1/attention-inbox").await;
        let gate2_id = inbox5["cards"][0]["card_id"].as_str().unwrap().to_string();
        let (freeze_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate2_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
            )
            .await;
        assert_eq!(freeze_status, StatusCode::OK);

        let impl_cmds = h.poll().await;
        assert!(impl_cmds.iter().any(|c| matches!(
            c,
            HubCommand::DispatchImplementFlow(cmd)
                if cmd.brief_id == brief.brief_id && cmd.spec_path == format!(".scratch/{}/spec.md", brief.brief_id)
        )));

        // A brief frozen through the conversational Stage 2 never instantiates `tickets` rows, so
        // `brief_detail` projects them from the persisted `spec_snapshot` and (when present) the
        // implement-flow ledger — the console's DAG is not empty for those briefs.
        let (detail_status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", brief.brief_id))
            .await;
        assert_eq!(detail_status, StatusCode::OK, "{detail}");
        let projected = detail["tickets"].as_array().expect("tickets");
        assert_eq!(projected.len(), 1, "{detail}");
        assert_eq!(projected[0]["ticket_id"], json!("01"));
        assert_eq!(projected[0]["spec"]["title"], json!("核心实现"));
        assert_eq!(projected[0]["depends_on"], json!([]));
        assert_eq!(projected[0]["status"], json!("pending"));

        h.publish(vec![WorkerEvent::ImplementFlowLedgerUpdated(
            ImplementFlowLedgerUpdatedEvent {
                project_id: brief.project_id.clone(),
                snapshot: panel_protocol::domain::ImplementFlowLedgerSnapshot {
                    brief_id: brief.brief_id.clone(),
                    state: panel_protocol::domain::ImplementFlowRunState::Running,
                    integration_branch: format!("panel/{}/integration", brief.brief_id),
                    final_review_status: None,
                    tickets: vec![panel_protocol::domain::ImplementFlowTicketRow {
                        ticket_id: "01".to_string(),
                        title: "核心实现".to_string(),
                        status: "done".to_string(),
                        wave: Some(1),
                        reviewer_verdict: None,
                        note: None,
                    }],
                    active_summary: String::new(),
                    notes_excerpt: String::new(),
                    acceptance_guide_excerpt: "## 模块：实时账本\n- [ ] 保持原样\n".to_string(),
                    acceptance_gate: None,
                    updated_at_ms: now_ms(),
                },
            },
        )])
        .await;
        let (detail_status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", brief.brief_id))
            .await;
        assert_eq!(detail_status, StatusCode::OK, "{detail}");
        assert_eq!(
            detail["tickets"][0]["status"],
            json!("succeeded"),
            "the ledger status drives the projected ticket: {detail}"
        );
        assert_eq!(
            detail["implement_flow_ledger"]["acceptance_guide_excerpt"],
            json!("## 模块：实时账本\n- [ ] 保持原样\n")
        );
    }

    /// Ticket 06: the attention-inbox ticket graphs read the same "tickets of this brief"
    /// source as `brief_detail`, so a grill-frozen brief (ADR-0020, no `tickets` rows) still
    /// scores its cards against the snapshot's DAG: the spec gate is worth every snapshot
    /// ticket (placeholder `blocked_by` tokens never become phantom nodes) and a Stage 3
    /// question on a snapshot ticket sees its transitive dependents.
    #[tokio::test]
    async fn grill_frozen_brief_attention_cards_project_the_spec_snapshot_ticket_graph() {
        use panel_protocol::domain::{Stage2SpecSnapshot, Stage2TicketSummary};
        use panel_protocol::wire::{Stage2GrillTurnCompletedEvent, Stage2WrapUpCompletedEvent};
        use panel_protocol::{
            CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_REPLY_GRILL, CARD_OPTION_WRAP_UP_GRILL,
        };

        let h = harness().await;
        let mut brief = h.brief.clone();
        brief.brief_id = "brief_grill_graph".to_string();
        h.freeze(&brief).await;

        // The conversational freeze flow of `stage2_conversational_grill_...`: two grill turns,
        // wrap-up, then the Commander approves the spec gate.
        h.publish(vec![WorkerEvent::Stage2GrillTurnCompleted(
            Stage2GrillTurnCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                turn_index: 1,
                assistant_message: "请问需要支持多分支并发吗？".to_string(),
                rolled_back_paths: vec![],
            },
        )])
        .await;
        let (_, inbox1) = h.get_json("/api/v1/attention-inbox").await;
        let card1_id = inbox1["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == "stage2_grill")
            .unwrap()["card_id"]
            .as_str()
            .unwrap()
            .to_string();
        let (reply_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{card1_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_REPLY_GRILL, "note": "需要支持" }),
            )
            .await;
        assert_eq!(reply_status, StatusCode::OK);

        h.publish(vec![WorkerEvent::Stage2GrillTurnCompleted(
            Stage2GrillTurnCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                turn_index: 2,
                assistant_message: "已明确，可以收尾。".to_string(),
                rolled_back_paths: vec![],
            },
        )])
        .await;
        let (_, inbox2) = h.get_json("/api/v1/attention-inbox").await;
        let card2_id = inbox2["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == "stage2_grill")
            .unwrap()["card_id"]
            .as_str()
            .unwrap()
            .to_string();
        let (wrap_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{card2_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
            )
            .await;
        assert_eq!(wrap_status, StatusCode::OK);

        // Three snapshot tickets: 02 depends on 01, 03 carries the `无` placeholder.
        let ticket = |number: &str, title: &str, blocked_by: &[&str]| Stage2TicketSummary {
            number: number.to_string(),
            slug: title.to_string(),
            title: title.to_string(),
            status: "ready-for-agent".to_string(),
            blocked_by: blocked_by.iter().map(ToString::to_string).collect(),
            path: format!(".scratch/{}/issues/{number}.md", brief.brief_id),
            markdown: format!("# {number}: {title}\n"),
        };
        let snapshot = Stage2SpecSnapshot {
            brief_id: brief.brief_id.clone(),
            proposal_round: 1,
            integration_branch: format!("panel/{}/integration", brief.brief_id),
            head_commit_sha: "deadbeef".to_string(),
            spec_path: format!(".scratch/{}/spec.md", brief.brief_id),
            spec_markdown: "# Spec\n".to_string(),
            tickets: vec![
                ticket("01", "核心实现", &[]),
                ticket("02", "依赖边", &["01"]),
                ticket("03", "占位依赖", &["无"]),
            ],
            domain_doc_commit_sha: None,
            domain_doc_diff: String::new(),
        };
        h.publish(vec![WorkerEvent::Stage2WrapUpCompleted(
            Stage2WrapUpCompletedEvent {
                brief_id: brief.brief_id.clone(),
                proposal_round: 1,
                snapshot,
            },
        )])
        .await;

        // The spec gate gates the whole DAG: with the snapshot projected through
        // `ticket_graphs` it is worth all three tickets — and the `无` placeholder never
        // becomes a phantom fourth node.
        let (_, inbox3) = h.get_json("/api/v1/attention-inbox").await;
        let gate = inbox3["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == "stage2_spec_gate")
            .unwrap();
        assert_eq!(
            gate["priority"]["downstream_blocked_count"],
            json!(3),
            "the spec gate scores against the snapshot DAG: {inbox3}"
        );

        let gate_id = gate["card_id"].as_str().unwrap().to_string();
        let (freeze_status, _) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
            )
            .await;
        assert_eq!(freeze_status, StatusCode::OK);
        let impl_cmds = h.poll().await;
        assert!(impl_cmds.iter().any(|c| matches!(
            c,
            HubCommand::DispatchImplementFlow(cmd) if cmd.brief_id == brief.brief_id
        )));

        // A ticket-scoped Stage 3 question sees its transitive dependents through the
        // snapshot edge 01 -> 02.
        h.publish(vec![question(&brief.brief_id, "01", &[])]).await;
        let (_, inbox4) = h.get_json("/api/v1/attention-inbox").await;
        let question_card = inbox4["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == "stage3_blocked_question" && c["ticket_id"] == "01")
            .unwrap();
        assert_eq!(
            question_card["priority"]["downstream_blocked_count"],
            json!(1),
            "the question card scores against the snapshot DAG: {inbox4}"
        );
    }

    #[test]
    fn ledger_ticket_status_maps_onto_the_stage3_lifecycle() {
        assert_eq!(ticket_status_from_ledger("done"), TicketStatus::Succeeded);
        assert_eq!(
            ticket_status_from_ledger("resolved"),
            TicketStatus::Succeeded
        );
        assert_eq!(ticket_status_from_ledger("running"), TicketStatus::Running);
        assert_eq!(ticket_status_from_ledger("claimed"), TicketStatus::Running);
        assert_eq!(ticket_status_from_ledger("blocked"), TicketStatus::Blocked);
        assert_eq!(ticket_status_from_ledger("failed"), TicketStatus::Failed);
        assert_eq!(ticket_status_from_ledger("pending"), TicketStatus::Pending);
        assert_eq!(ticket_status_from_ledger("whatever"), TicketStatus::Pending);
    }

    // -- ticket 04: stale Stage 3 cards close with the sealed ledger -------------------

    fn sealed_snapshot(brief_id: &str) -> panel_protocol::domain::ImplementFlowLedgerSnapshot {
        panel_protocol::domain::ImplementFlowLedgerSnapshot {
            brief_id: brief_id.to_string(),
            state: panel_protocol::domain::ImplementFlowRunState::Complete,
            integration_branch: integration_branch(brief_id),
            final_review_status: Some("ready".to_string()),
            tickets: vec![panel_protocol::domain::ImplementFlowTicketRow {
                ticket_id: "T1".to_string(),
                title: "state".to_string(),
                status: "done".to_string(),
                wave: Some(1),
                reviewer_verdict: Some("approved".to_string()),
                note: None,
            }],
            active_summary: "All waves complete".to_string(),
            notes_excerpt: String::new(),
            acceptance_guide_excerpt: String::new(),
            acceptance_gate: None,
            updated_at_ms: now_ms(),
        }
    }

    /// Open the recovery card + the fallback pause card of `h.brief` the way a degraded
    /// Stage 3 run does, and return their card ids.
    async fn open_stale_stage3_cards(h: &Harness) -> (String, String) {
        h.publish(vec![
            WorkerEvent::ImplementFlowFailed(ImplementFlowFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: integration_branch(&h.brief.brief_id),
                error: "session no longer running".to_string(),
            }),
            question(&h.brief.brief_id, "T1", &[]),
        ])
        .await;
        let recovery = h.open_card(&h.brief.brief_id, "degraded_recovery").await;
        let pause = h
            .open_card(&h.brief.brief_id, "stage3_blocked_question")
            .await;
        (recovery, pause)
    }

    /// Read SSE frames until every `card_id` in `expected` arrived on an
    /// `attention_card_superseded` frame; returns every superseded card id seen, in arrival
    /// order (delegates to the shared [`collect_frames_while`] loop).
    async fn collect_superseded(body: &mut Body, expected: &[&str]) -> Vec<String> {
        let frames =
            collect_frames_while(body, &format!("superseded frames {expected:?}"), |frames| {
                expected.iter().all(|want| {
                    frames.iter().any(|(name, event)| {
                        name == "attention_card_superseded"
                            && event["data"]["card_id"] == json!(want)
                    })
                })
            })
            .await;
        frames
            .iter()
            .filter(|(name, _)| name == "attention_card_superseded")
            .filter_map(|(_, event)| event["data"]["card_id"].as_str())
            .map(ToString::to_string)
            .collect()
    }

    async fn inbox_card_ids(h: &Harness) -> Vec<String> {
        h.inbox().await["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .filter_map(|card| card["card_id"].as_str())
            .map(ToString::to_string)
            .collect()
    }

    /// Ticket 04 (r1 adjudication — parent spec §2 decision 5 wins over the ticket text): the
    /// `stage3_cold_resume` recovery card supersedes — with SSE `AttentionCardSuperseded`
    /// frames — at all three closure points, but the fallback pause card survives the ledger
    /// seal and the completion event (the Stage 3 session stays alive and may still carry a
    /// live question) and only closes when the brief enters `Accept`. A running snapshot
    /// supersedes nothing, and a card the Commander already resolved keeps its resolution.
    #[tokio::test]
    async fn stale_stage3_cards_supersede_at_all_three_completion_points() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        let (recovery, pause) = open_stale_stage3_cards(&h).await;

        // A still-running ledger snapshot proves nothing: both cards stay open.
        let running = panel_protocol::domain::ImplementFlowLedgerSnapshot {
            state: panel_protocol::domain::ImplementFlowRunState::Running,
            ..sealed_snapshot(&h.brief.brief_id)
        };
        h.publish(vec![WorkerEvent::ImplementFlowLedgerUpdated(
            ImplementFlowLedgerUpdatedEvent {
                project_id: h.project_id.clone(),
                snapshot: running,
            },
        )])
        .await;
        let inbox_ids = inbox_card_ids(&h).await;
        assert!(inbox_ids.contains(&recovery) && inbox_ids.contains(&pause));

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
        let mut stream = response.into_body();

        // -- point 1: a complete ledger snapshot closes only the recovery card over SSE; the
        // pause card survives the seal.
        h.publish(vec![WorkerEvent::ImplementFlowLedgerUpdated(
            ImplementFlowLedgerUpdatedEvent {
                project_id: h.project_id.clone(),
                snapshot: sealed_snapshot(&h.brief.brief_id),
            },
        )])
        .await;
        let superseded = collect_superseded(&mut stream, &[&recovery]).await;
        assert!(
            !superseded.contains(&pause),
            "the pause card survives the seal"
        );
        let inbox_ids = inbox_card_ids(&h).await;
        assert!(!inbox_ids.contains(&recovery) && inbox_ids.contains(&pause));

        // -- point 2: `ImplementFlowCompleted` closes the next recovery card, and still not
        // the pause card.
        let (recovery, _) = open_stale_stage3_cards(&h).await;
        h.publish(vec![WorkerEvent::ImplementFlowCompleted(
            ImplementFlowCompletedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: integration_branch(&h.brief.brief_id),
                head_commit_sha: "abc1234".to_string(),
                snapshot: sealed_snapshot(&h.brief.brief_id),
            },
        )])
        .await;
        let superseded = collect_superseded(&mut stream, &[&recovery]).await;
        assert!(!superseded.contains(&pause));
        let inbox_ids = inbox_card_ids(&h).await;
        assert!(!inbox_ids.contains(&recovery) && inbox_ids.contains(&pause));

        // A pause card the Commander already resolved is not flipped to superseded at the
        // sign-off closure either; a second pause card is still open and closes.
        h.publish(vec![question(&h.brief.brief_id, "T2", &[])])
            .await;
        let pause_b = h.inbox().await["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .filter(|card| {
                card["brief_id"] == json!(h.brief.brief_id)
                    && card["kind"] == json!("stage3_blocked_question")
            })
            .filter_map(|card| card["card_id"].as_str())
            .find(|id| *id != pause)
            .expect("a second open pause card")
            .to_string();
        h.resolve_option(&pause, "continue").await;

        // -- point 3: entering `Accept` (manual sign-off) closes every still-open Stage 3
        // card of the brief, recovery and pause alike.
        let (recovery, _) = open_stale_stage3_cards(&h).await;
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;
        let superseded = collect_superseded(&mut stream, &[&recovery, &pause_b]).await;
        assert!(
            !superseded.contains(&pause),
            "the resolved pause card keeps its resolution"
        );
        let inbox_ids = inbox_card_ids(&h).await;
        assert!(!inbox_ids.contains(&recovery) && !inbox_ids.contains(&pause_b));
    }

    /// Ticket 04: homogeneous stale cards of one brief close together in the sign-off gesture
    /// (here: two fallback pause cards at `Accept`), while another brief's recovery card stays
    /// open and the first brief's pause cards survive the earlier completion closure.
    #[tokio::test]
    async fn one_closure_closes_homogeneous_cards_and_spares_other_briefs() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // A second brief of the same project, also degraded in Stage 3.
        let mut other = sample_brief(true);
        other.brief_id = "brief-other".to_string();
        other.project_id = h.project_id.clone();
        h.approve_diamond(&other).await;
        let _ = h.poll().await;
        h.publish(vec![WorkerEvent::ImplementFlowFailed(
            ImplementFlowFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: other.brief_id.clone(),
                integration_branch: integration_branch(&other.brief_id),
                error: "session no longer running".to_string(),
            },
        )])
        .await;
        let other_recovery = h.open_card(&other.brief_id, "degraded_recovery").await;

        // The first brief runs two homogeneous stale pause cards.
        h.publish(vec![
            question(&h.brief.brief_id, "T1", &[]),
            question(&h.brief.brief_id, "T2", &[]),
        ])
        .await;
        let pause_a = h
            .open_card(&h.brief.brief_id, "stage3_blocked_question")
            .await;
        let pause_b = h.inbox().await["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .filter(|card| {
                card["brief_id"] == json!(h.brief.brief_id)
                    && card["kind"] == json!("stage3_blocked_question")
            })
            .filter_map(|card| card["card_id"].as_str())
            .find(|id| *id != pause_a)
            .expect("a second open pause card")
            .to_string();

        // Point 2 (`ImplementFlowCompleted`) leaves both pause cards open.
        h.publish(vec![WorkerEvent::ImplementFlowCompleted(
            ImplementFlowCompletedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: integration_branch(&h.brief.brief_id),
                head_commit_sha: "abc1234".to_string(),
                snapshot: sealed_snapshot(&h.brief.brief_id),
            },
        )])
        .await;
        let inbox_ids = inbox_card_ids(&h).await;
        assert!(inbox_ids.contains(&pause_a) && inbox_ids.contains(&pause_b));

        // Point 3 (entering `Accept`) closes both homogeneous pause cards in one gesture, and
        // still spares the other brief's recovery card.
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;

        let inbox_ids = inbox_card_ids(&h).await;
        assert!(!inbox_ids.contains(&pause_a) && !inbox_ids.contains(&pause_b));
        assert!(
            inbox_ids.contains(&other_recovery),
            "another brief's recovery card stays open: {inbox_ids:?}"
        );
    }

    /// Ticket 05: resolving a cold-resume card after the brief already left `Implement` (here:
    /// manual sign-off entered `Accept`) supersedes the stale card and reports success instead
    /// of a permanent `InvalidRequest` — and no cold-resume command is dispatched.
    #[tokio::test]
    async fn cold_resume_on_a_brief_that_left_implement_supersedes_the_card_and_succeeds() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // Sign-off: the bundle enters `Accept`, closing every Stage 3 card (ticket 04).
        h.publish(vec![WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: h.bundle(&h.brief, "land-t4"),
            },
        )])
        .await;

        // A stale recovery card still surfaces afterwards (e.g. a late failure report).
        h.publish(vec![WorkerEvent::ImplementFlowFailed(
            ImplementFlowFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: h.brief.brief_id.clone(),
                integration_branch: integration_branch(&h.brief.brief_id),
                error: "late crash report".to_string(),
            },
        )])
        .await;
        let card_id = h.open_card(&h.brief.brief_id, "degraded_recovery").await;

        // The Commander clicks the stale card: it must close cleanly, not error.
        let (status, body) = h
            .resolve(
                &card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_STAGE3_COLD_RESUME,
                    "note": "decided",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let inbox_ids = inbox_card_ids(&h).await;
        assert!(
            !inbox_ids.contains(&card_id),
            "the stale card left the inbox: {inbox_ids:?}"
        );

        let commands = h.poll().await;
        assert!(
            !commands.iter().any(|command| matches!(
                command,
                HubCommand::DispatchImplementFlow(_) | HubCommand::DecisionReply(_)
            )),
            "a stale cold-resume card dispatches no command: {commands:?}"
        );
    }

    #[tokio::test]
    async fn inspect_project_endpoint_validates_auth_project_state_and_persists_findings() {
        use axum::body::Body;
        use axum::http::Request;
        use panel_protocol::domain::{
            AcceptanceGatePhase, AcceptanceGateStatus, HealthSeverity, ProjectHealthCode,
            ProjectHealthFinding,
        };
        use tower::ServiceExt;

        let h = harness().await;

        // 1) Unauthenticated request is rejected (401).
        let unauth_req = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/projects/{}/inspect", h.project_id))
            .body(Body::empty())
            .expect("req");
        let unauth_resp = h.app.clone().oneshot(unauth_req).await.expect("oneshot");
        assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

        // 2) Missing CSRF token is rejected (403).
        let no_csrf_req = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/projects/{}/inspect", h.project_id))
            .header("cookie", h.cookie.clone())
            .body(Body::empty())
            .expect("req");
        let no_csrf_resp = h.app.clone().oneshot(no_csrf_req).await.expect("oneshot");
        assert_eq!(no_csrf_resp.status(), StatusCode::FORBIDDEN);

        // 3) Unknown project returns 404.
        let (status, _) = h
            .post_json("/api/v1/projects/non-existent-project/inspect", &json!({}))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // 4) Unbound project returns 409.
        let (created_status, unbound_body) = h
            .post_json("/api/v1/projects", &json!({ "name": "unbound-inspect" }))
            .await;
        assert_eq!(created_status, StatusCode::CREATED);
        let unbound_id = unbound_body["project_id"].as_str().expect("project_id");
        let (status, _) = h
            .post_json(
                &format!("/api/v1/projects/{unbound_id}/inspect"),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // 5) Anonymous project returns 409.
        let anon_id = h
            .db()
            .await
            .ensure_anonymous_project(&h.worker_id)
            .await
            .expect("anon project");
        let (status, _) = h
            .post_json(&format!("/api/v1/projects/{anon_id}/inspect"), &json!({}))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // 6) Bound project returns 202 Accepted and enqueues ScanBaseline.
        let _ = h.poll().await;
        let (status, body) = h
            .post_json(
                &format!("/api/v1/projects/{}/inspect", h.project_id),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["project_id"], h.project_id);
        assert_eq!(body["worker_id"], h.worker_id);
        assert_eq!(body["queued"], true);
        let cmds = h.poll().await;
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                HubCommand::ScanBaseline(s) if s.project_id == h.project_id
            )),
            "expected ScanBaseline command, got: {cmds:?}"
        );

        // 7) Worker reports BaselineScanned with health_findings -> persisted, no AttentionCard opened.
        let before_inbox = inbox_card_ids(&h).await;
        let mut facts = crate::mcp_client::fixtures::sample_baseline_facts(&h.project_id);
        facts.health_findings = vec![ProjectHealthFinding {
            code: ProjectHealthCode::MissingAcceptanceCmds,
            severity: HealthSeverity::Warning,
            summary: "acceptance_cmds is empty".to_string(),
            detail: Some("Configure global_acceptance_cmds".to_string()),
            path: None,
        }];
        h.publish(vec![WorkerEvent::BaselineScanned(
            panel_protocol::BaselineScannedEvent { facts },
        )])
        .await;
        let after_inbox = inbox_card_ids(&h).await;
        assert_eq!(
            before_inbox, after_inbox,
            "inspect must not open AttentionCards"
        );

        let (status, projects) = h.get_json("/api/v1/projects").await;
        assert_eq!(status, StatusCode::OK);
        let proj = projects
            .as_array()
            .expect("array")
            .iter()
            .find(|p| p["project_id"] == h.project_id)
            .expect("project present");
        assert_eq!(
            proj["baseline_facts"]["health_findings"][0]["code"],
            "missing_acceptance_cmds"
        );

        let (status, detail) = h
            .get_json(&format!("/api/v1/projects/{}", h.project_id))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            detail["project"]["baseline_facts"]["health_findings"][0]["code"],
            "missing_acceptance_cmds"
        );

        // 8) ImplementFlowLedgerUpdated with acceptance_gate persists & keeps stage = implement.
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;
        let snap = panel_protocol::domain::ImplementFlowLedgerSnapshot {
            brief_id: h.brief.brief_id.clone(),
            state: panel_protocol::domain::ImplementFlowRunState::Running,
            integration_branch: integration_branch(&h.brief.brief_id),
            final_review_status: Some("ready".to_string()),
            tickets: vec![],
            active_summary: "Running global acceptance".to_string(),
            notes_excerpt: String::new(),
            acceptance_guide_excerpt: String::new(),
            acceptance_gate: Some(AcceptanceGateStatus {
                phase: AcceptanceGatePhase::Repairing,
                repair_attempt: 1,
                max_repair_attempts: 2,
            }),
            updated_at_ms: now_ms(),
        };
        h.publish(vec![WorkerEvent::ImplementFlowLedgerUpdated(
            ImplementFlowLedgerUpdatedEvent {
                project_id: h.project_id.clone(),
                snapshot: snap,
            },
        )])
        .await;
        let (status, brief_detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(brief_detail["brief"]["stage"], "implement");
        assert_eq!(
            brief_detail["implement_flow_ledger"]["acceptance_gate"]["phase"],
            "repairing"
        );
        assert_eq!(
            brief_detail["implement_flow_ledger"]["acceptance_gate"]["repair_attempt"],
            1
        );
        assert_eq!(
            brief_detail["implement_flow_ledger"]["acceptance_gate"]["max_repair_attempts"],
            2
        );
    }

    #[tokio::test]
    async fn custom_decision_resolves_question_cards_and_rejects_blank_or_non_questions() {
        let h = harness().await;
        h.approve_diamond(&h.brief).await;
        let _ = h.poll().await;

        // 1) Stage3BlockedQuestion: blank note -> 400; non-empty note -> 200 + DecisionReply.
        let stage3_card_id = h.t1_asks(&AGENT_OPTIONS).await;
        let (status, _) = h
            .resolve(
                &stage3_card_id,
                json!({ "chosen_option_id": CARD_OPTION_CUSTOM_DECISION, "note": "   " }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, body) = h
            .resolve(
                &stage3_card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_CUSTOM_DECISION,
                    "note": "  Use a feature flag instead  ",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["chosen_option_id"], CARD_OPTION_CUSTOM_DECISION);
        let replies: Vec<AttentionResolution> = h
            .poll()
            .await
            .into_iter()
            .filter_map(|cmd| match cmd {
                HubCommand::DecisionReply(reply) => Some(reply.resolutions),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].card_id, stage3_card_id);
        assert_eq!(
            replies[0].chosen_option_id.as_deref(),
            Some(CARD_OPTION_CUSTOM_DECISION)
        );
        assert_eq!(replies[0].note, "Use a feature flag instead");

        // 2) UnmanagedHumanQuestion: blank note -> 400; non-empty note -> 200 + DecisionReply.
        let unmanaged_card = AttentionCard {
            integration_head_commit_sha: None,
            card_id: "card_unmanaged_q".to_string(),
            answer_to: Some(HumanAskIdentity {
                session_id: "sess-unmanaged-q".to_string(),
                ask_id: Some("ask-1".to_string()),
            }),
            tier2_approval: None,
            project_id: h.project_id.clone(),
            brief_id: None,
            proposal_round: None,
            ticket_id: None,
            session_id: Some("sess-unmanaged-q".to_string()),
            agent_kind: Some(AgentRuntimeKind::Antigravity),
            session_cwd: None,
            session_label: Some("unmanaged-q".to_string()),
            kind: AttentionKind::UnmanagedHumanQuestion,
            tier: AttentionTier::TierOne,
            status: AttentionStatus::Open,
            title: "Unmanaged question".to_string(),
            question: "Which approach?".to_string(),
            options: vec![
                AttentionOption {
                    option_id: "opt_a".to_string(),
                    label: "A".to_string(),
                    description: String::new(),
                },
                AttentionOption {
                    option_id: "opt_b".to_string(),
                    label: "B".to_string(),
                    description: String::new(),
                },
            ],
            priority: AttentionPriorityFactors {
                downstream_blocked_count: 0,
                stage_weight: 1.5,
                quick_win_speed: 0.6,
                business_priority: 0.0,
                wait_age_ms: 0,
            },
            priority_score: 0.0,
            batch_group_id: None,
            created_at_ms: 100,
            resolved_at_ms: None,
        };
        h.db()
            .await
            .insert_attention_card(&unmanaged_card)
            .await
            .unwrap();

        let (status, _) = h
            .resolve(
                &unmanaged_card.card_id,
                json!({ "chosen_option_id": CARD_OPTION_CUSTOM_DECISION, "note": "" }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, body) = h
            .resolve(
                &unmanaged_card.card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_CUSTOM_DECISION,
                    "note": "  Do C instead  ",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let replies: Vec<AttentionResolution> = h
            .poll()
            .await
            .into_iter()
            .filter_map(|cmd| match cmd {
                HubCommand::DecisionReply(reply) => Some(reply.resolutions),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].card_id, unmanaged_card.card_id);
        assert_eq!(
            replies[0].chosen_option_id.as_deref(),
            Some(CARD_OPTION_CUSTOM_DECISION)
        );
        assert_eq!(replies[0].note, "Do C instead");

        // 3) Non-question cards reject custom_decision with UnknownCardOption (422).
        let cleanup_card = worktree_cleanup_failed_card(
            &WorktreeCleanupFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: Some(h.brief.brief_id.clone()),
                failed_paths: vec!["/tmp/wt".to_string()],
                failed_branches: vec![],
                reason: "busy".to_string(),
            },
            200,
        );
        h.db()
            .await
            .insert_attention_card(&cleanup_card)
            .await
            .unwrap();
        let (status, _) = h
            .resolve(
                &cleanup_card.card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_CUSTOM_DECISION,
                    "note": "should be rejected",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let notice_card = unmanaged_notification_card(
            &h.project_id,
            &UnmanagedNotificationRequestedEvent {
                notification_id: "notif-custom-reject".to_string(),
                project_id: Some(h.project_id.clone()),
                session_id: "sess-notif".to_string(),
                agent_kind: Some(AgentRuntimeKind::OpenCode),
                session_cwd: None,
                session_label: None,
                title: "FYI".to_string(),
                message: "Done".to_string(),
                reported_at_ms: 201,
            },
        );
        h.db()
            .await
            .insert_attention_card(&notice_card)
            .await
            .unwrap();
        let (status, _) = h
            .resolve(
                &notice_card.card_id,
                json!({
                    "chosen_option_id": CARD_OPTION_CUSTOM_DECISION,
                    "note": "should be rejected",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn dismiss_notices_clears_only_pure_notices_across_projects_and_protects_alerts() {
        let h = harness().await;
        let anon_project_id = h
            .db()
            .await
            .ensure_anonymous_project(&h.worker_id)
            .await
            .unwrap();

        let make_card =
            |id: &str, project_id: &str, kind: AttentionKind, opts: Vec<&str>| AttentionCard {
                integration_head_commit_sha: None,
                card_id: id.to_string(),
                answer_to: None,
                tier2_approval: None,
                project_id: project_id.to_string(),
                brief_id: None,
                proposal_round: None,
                ticket_id: None,
                session_id: Some(format!("sess-{id}")),
                agent_kind: None,
                session_cwd: None,
                session_label: None,
                kind,
                tier: AttentionTier::TierOne,
                status: AttentionStatus::Open,
                title: id.to_string(),
                question: id.to_string(),
                options: opts
                    .into_iter()
                    .map(|option_id| AttentionOption {
                        option_id: option_id.to_string(),
                        label: option_id.to_string(),
                        description: String::new(),
                    })
                    .collect(),
                priority: AttentionPriorityFactors {
                    downstream_blocked_count: 0,
                    stage_weight: 0.1,
                    quick_win_speed: 0.2,
                    business_priority: 0.0,
                    wait_age_ms: 0,
                },
                priority_score: 0.0,
                batch_group_id: None,
                created_at_ms: 100,
                resolved_at_ms: None,
            };

        let notif_p1 = make_card(
            "notice_p1",
            &h.project_id,
            AttentionKind::UnmanagedNotification,
            vec![CARD_OPTION_DISMISS_NOTICE],
        );
        let notif_anon = make_card(
            "notice_anon",
            &anon_project_id,
            AttentionKind::UnmanagedNotification,
            vec![CARD_OPTION_DISMISS_NOTICE],
        );
        let idle_ro = make_card(
            "idle_readonly",
            &h.project_id,
            AttentionKind::UnmanagedInteractiveIdle,
            vec![CARD_OPTION_DISMISS_NOTICE],
        );

        let pi_idle = make_card(
            "idle_pi",
            &h.project_id,
            AttentionKind::UnmanagedInteractiveIdle,
            vec![CARD_OPTION_REPLY_UNMANAGED_PI, CARD_OPTION_DISMISS_NOTICE],
        );
        let long_tool = make_card(
            "alert_long_tool",
            &h.project_id,
            AttentionKind::UnmanagedLongTool,
            vec![CARD_OPTION_SNOOZE_LONG_TOOL, CARD_OPTION_DISMISS_NOTICE],
        );
        let offline = make_card(
            "alert_offline",
            &h.project_id,
            AttentionKind::WorkerOffline,
            vec![CARD_OPTION_ACK_WORKER_OFFLINE, CARD_OPTION_DISMISS_NOTICE],
        );
        let unexpected_stop = make_card(
            "alert_stop",
            &h.project_id,
            AttentionKind::UnmanagedUnexpectedStop,
            vec![CARD_OPTION_ACK_UNEXPECTED_STOP, CARD_OPTION_DISMISS_NOTICE],
        );
        let cleanup_failed = make_card(
            "alert_cleanup",
            &h.project_id,
            AttentionKind::WorktreeCleanupFailed,
            vec![
                CARD_OPTION_RETRY_WORKTREE_CLEANUP,
                CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
            ],
        );

        let all_cards = vec![
            notif_p1,
            notif_anon,
            idle_ro,
            pi_idle,
            long_tool,
            offline,
            unexpected_stop,
            cleanup_failed,
        ];
        for c in &all_cards {
            h.db().await.insert_attention_card(c).await.unwrap();
        }

        // Explicitly pass ALL card IDs including protected alerts & pi idle card.
        let requested_ids: Vec<&str> = all_cards.iter().map(|c| c.card_id.as_str()).collect();
        let (status, body) = h
            .post_json(
                "/api/v1/attention-inbox/dismiss-notices",
                &json!({ "card_ids": requested_ids }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let mut resolved: Vec<String> = body["resolved_card_ids"]
            .as_array()
            .expect("resolved_card_ids")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        resolved.sort();
        assert_eq!(resolved, vec!["idle_readonly", "notice_anon", "notice_p1"]);

        // Protected cards must still be open in the inbox.
        let mut remaining: Vec<String> = h.inbox().await["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .map(|c| c["card_id"].as_str().unwrap().to_string())
            .collect();
        remaining.sort();
        assert_eq!(
            remaining,
            vec![
                "alert_cleanup",
                "alert_long_tool",
                "alert_offline",
                "alert_stop",
                "idle_pi",
            ]
        );

        // Calling again with no matching notices is idempotent (200 OK, empty list).
        let (status, body) = h
            .post_json("/api/v1/attention-inbox/dismiss-notices", &json!({}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["resolved_card_ids"], json!([]));
    }

    #[tokio::test]
    async fn archived_brief_readonly_endpoints_and_write_guards() {
        let h = harness().await;
        let gate_card_id = h.reach_spec_gate(&h.brief).await;

        // Attach a WorktreeCleanupFailed alert card before archiving.
        h.publish(vec![WorkerEvent::WorktreeCleanupFailed(
            WorktreeCleanupFailedEvent {
                project_id: h.project_id.clone(),
                brief_id: Some(h.brief.brief_id.clone()),
                failed_paths: vec![format!(
                    "<WORKTREES_DIR>/{}/{}-integration",
                    h.project_id, h.brief.brief_id
                )],
                failed_branches: vec![integration_branch(&h.brief.brief_id)],
                reason: "directory busy".to_string(),
            },
        )])
        .await;

        // Record a ledger snapshot and a historical spec query result on the brief.
        let ledger = sealed_ledger_snapshot(&h.brief.brief_id);
        h.state
            .db
            .save_implement_flow_ledger(&h.brief.brief_id, &ledger)
            .await
            .unwrap();
        h.state
            .db
            .upsert_spec_query_result(&SpecQueryResult {
                query_id: "sq_hist_1".to_string(),
                brief_id: h.brief.brief_id.clone(),
                question: "How is archiving handled?".to_string(),
                answer: "Soft-archived with read-only access.".to_string(),
                cited_files: vec!["docs/adr/0024.md".to_string()],
                answered_at_ms: now_ms(),
                error: None,
            })
            .await
            .unwrap();

        // Register managed sessions linked to the brief (by prefix and by attention_cards link).
        let now = now_ms();
        let impl_sid = format!("implement-flow-{}", h.brief.brief_id);
        let grill_sid = format!("stage2-grill-{}-r1", h.brief.brief_id);
        let linked_sid = "custom-linked-session";
        for sid in [impl_sid.as_str(), grill_sid.as_str(), linked_sid] {
            h.state
                .db
                .upsert_agent_session(crate::db::AgentSessionUpsert {
                    session_id: sid,
                    worker_id: &h.worker_id,
                    managed: true,
                    state: AgentRunState::Running,
                    active_tool: None,
                    cwd: None,
                    reported_at_ms: now,
                    agent_kind: Some(AgentRuntimeKind::Pi),
                    session_label: None,
                    tool_started_at_ms: None,
                })
                .await
                .unwrap();
        }
        let linked_card = AttentionCard {
            card_id: "linked_card_archived".to_string(),
            project_id: h.project_id.clone(),
            brief_id: Some(h.brief.brief_id.clone()),
            proposal_round: Some(1),
            ticket_id: None,
            session_id: Some(linked_sid.to_string()),
            agent_kind: None,
            session_cwd: None,
            session_label: None,
            integration_head_commit_sha: None,
            answer_to: None,
            tier2_approval: None,
            kind: AttentionKind::Stage3BlockedQuestion,
            tier: AttentionTier::TierOne,
            status: AttentionStatus::Open,
            title: "Linked session card".to_string(),
            question: "Test linked session card".to_string(),
            options: vec![AttentionOption {
                option_id: "ack".to_string(),
                label: "Ack".to_string(),
                description: String::new(),
            }],
            priority: AttentionPriorityFactors {
                downstream_blocked_count: 0,
                stage_weight: 0.1,
                quick_win_speed: 0.2,
                business_priority: 0.0,
                wait_age_ms: 0,
            },
            priority_score: 0.0,
            batch_group_id: None,
            created_at_ms: now,
            resolved_at_ms: None,
        };
        h.state
            .db
            .insert_attention_card(&linked_card)
            .await
            .unwrap();

        // Archive the brief.
        let (archive_status, archive_body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/archive", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(archive_status, StatusCode::OK, "{archive_body}");
        let archived_at_ms = archive_body["archived_at_ms"].as_i64().unwrap();

        // 1. Default list excludes archived; ?include_archived=true includes it.
        let (status, list_default) = h
            .get_json(&format!("/api/v1/projects/{}/briefs", h.project_id))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(list_default.as_array().unwrap().is_empty());

        let (status, list_all) = h
            .get_json(&format!(
                "/api/v1/projects/{}/briefs?include_archived=true",
                h.project_id
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list_all.as_array().unwrap().len(), 1);
        assert_eq!(list_all[0]["archived_at_ms"], json!(archived_at_ms));
        assert!(list_all[0].get("accepted_mode").is_none());

        // 2. Read-only detail, rounds, round detail, acceptance-bundle all succeed.
        let (status, detail) = h
            .get_json(&format!("/api/v1/briefs/{}", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["brief"]["archived_at_ms"], json!(archived_at_ms));
        assert!(detail["brief"].get("accepted_mode").is_none());
        assert!(detail["round"].is_object());
        assert_eq!(
            detail["implement_flow_ledger"]["brief_id"],
            h.brief.brief_id
        );
        assert_eq!(detail["spec_queries"].as_array().unwrap().len(), 1);
        assert_eq!(detail["spec_queries"][0]["query_id"], "sq_hist_1");

        let (status, rounds) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{rounds}");
        assert!(!rounds["rounds"].as_array().unwrap().is_empty());

        let (status, round_one) = h
            .get_json(&format!("/api/v1/briefs/{}/rounds/1", h.brief.brief_id))
            .await;
        assert_eq!(status, StatusCode::OK, "{round_one}");
        assert_eq!(round_one["round"], 1);

        let (status, bundle) = h
            .get_json(&format!(
                "/api/v1/briefs/{}/acceptance-bundle",
                h.brief.brief_id
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        assert_eq!(bundle["brief_id"], h.brief.brief_id);

        // 3. All write endpoints targeting the archived brief return 409 brief_archived.
        let (status, body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/cancel", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "brief_archived");

        let (status, body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/spec-query", h.brief.brief_id),
                &json!({ "question": "Should fail on archived brief" }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "brief_archived");

        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{gate_card_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "brief_archived");

        let (status, body) = h
            .delete_json(&format!("/api/v1/attention-inbox/{gate_card_id}"))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "brief_archived");

        for (uri, payload) in [
            (
                format!("/api/v1/sessions/{impl_sid}/abort"),
                json!({ "reason": "stop" }),
            ),
            (
                format!("/api/v1/sessions/{impl_sid}/feedback"),
                json!({ "message": "steer" }),
            ),
            (
                format!("/api/v1/sessions/{grill_sid}/feedback"),
                json!({ "message": "reply" }),
            ),
            (format!("/api/v1/sessions/{linked_sid}/abort"), json!({})),
        ] {
            let (status, body) = h.post_json(&uri, &payload).await;
            assert_eq!(status, StatusCode::CONFLICT, "{uri}: {body}");
            assert_eq!(body["error"], "brief_archived", "{uri}: {body}");
        }

        // 4. Archive endpoint remains exempt ("already archived").
        let (status, body) = h
            .post_json(
                &format!("/api/v1/briefs/{}/archive", h.brief.brief_id),
                &json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "conflict");
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("already archived"));

        // 5. WorktreeCleanupFailed card remains archive-exempt and resolvable.
        let inbox = h.inbox().await;
        let cleanup_cards: Vec<&Value> = inbox["cards"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["kind"] == "worktree_cleanup_failed")
            .collect();
        assert_eq!(cleanup_cards.len(), 1, "{inbox}");
        let cleanup_card_id = cleanup_cards[0]["card_id"].as_str().unwrap().to_string();

        let (status, body) = h
            .post_json(
                &format!("/api/v1/attention-inbox/{cleanup_card_id}/resolve"),
                &json!({ "chosen_option_id": CARD_OPTION_RETRY_WORKTREE_CLEANUP }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let commands = h.poll().await;
        assert!(commands.iter().any(|c| matches!(
            c,
            HubCommand::RetryWorktreeCleanup(cmd)
                if cmd.brief_id.as_deref() == Some(h.brief.brief_id.as_str())
        )));
    }

    #[test]
    fn tickets_from_spec_snapshot_normalizes_ticket_ids() {
        let round = Stage2RoundRow {
            brief_id: "brief-norm".to_string(),
            round: 1,
            head_commit_sha: Some("abc1234".to_string()),
            repo_facts: None,
            worker_proposal: None,
            mcp_task_id: None,
            mcp_proposal: None,
            comparison_report: None,
            grill_round: 1,
            grill_questions: Vec::new(),
            grill_ledger: None,
            domain_doc_draft: None,
            chat_turns: Vec::new(),
            spec_snapshot: Some(panel_protocol::domain::Stage2SpecSnapshot {
                brief_id: "brief-norm".to_string(),
                proposal_round: 1,
                integration_branch: integration_branch("brief-norm"),
                head_commit_sha: "abc1234".to_string(),
                spec_path: ".scratch/brief-norm/spec.md".to_string(),
                spec_markdown: String::new(),
                tickets: vec![
                    panel_protocol::domain::Stage2TicketSummary {
                        number: "#01".to_string(),
                        slug: "one".to_string(),
                        title: "One".to_string(),
                        status: "ready".to_string(),
                        blocked_by: vec!["—".to_string()],
                        path: ".scratch/brief-norm/issues/01-one.md".to_string(),
                        markdown: String::new(),
                    },
                    panel_protocol::domain::Stage2TicketSummary {
                        number: "02".to_string(),
                        slug: "two".to_string(),
                        title: "Two".to_string(),
                        status: "ready".to_string(),
                        blocked_by: vec!["#01".to_string(), "none".to_string()],
                        path: ".scratch/brief-norm/issues/02-two.md".to_string(),
                        markdown: String::new(),
                    },
                    panel_protocol::domain::Stage2TicketSummary {
                        number: " #03 ".to_string(),
                        slug: "three".to_string(),
                        title: "Three".to_string(),
                        status: "ready".to_string(),
                        blocked_by: vec![" 02 ".to_string()],
                        path: ".scratch/brief-norm/issues/03-three.md".to_string(),
                        markdown: String::new(),
                    },
                    panel_protocol::domain::Stage2TicketSummary {
                        number: "04".to_string(),
                        slug: "four".to_string(),
                        title: "Four".to_string(),
                        status: "ready".to_string(),
                        blocked_by: vec!["03".to_string()],
                        path: ".scratch/brief-norm/issues/04-four.md".to_string(),
                        markdown: String::new(),
                    },
                ],
                domain_doc_commit_sha: None,
                domain_doc_diff: String::new(),
            }),
        };
        let ledger = ImplementFlowLedgerSnapshot {
            brief_id: "brief-norm".to_string(),
            state: panel_protocol::domain::ImplementFlowRunState::Running,
            integration_branch: integration_branch("brief-norm"),
            final_review_status: None,
            tickets: vec![
                panel_protocol::domain::ImplementFlowTicketRow {
                    ticket_id: "01".to_string(),
                    title: "One".to_string(),
                    status: "done".to_string(),
                    wave: Some(1),
                    reviewer_verdict: None,
                    note: None,
                },
                panel_protocol::domain::ImplementFlowTicketRow {
                    ticket_id: "#02".to_string(),
                    title: "Two".to_string(),
                    status: "running".to_string(),
                    wave: Some(2),
                    reviewer_verdict: None,
                    note: None,
                },
                panel_protocol::domain::ImplementFlowTicketRow {
                    ticket_id: "  03 ".to_string(),
                    title: "Three".to_string(),
                    status: "blocked".to_string(),
                    wave: Some(2),
                    reviewer_verdict: None,
                    note: None,
                },
            ],
            active_summary: String::new(),
            notes_excerpt: String::new(),
            acceptance_guide_excerpt: String::new(),
            acceptance_gate: None,
            updated_at_ms: 1,
        };

        let tickets = tickets_from_spec_snapshot("brief-norm", Some(&round), Some(&ledger));
        assert_eq!(tickets.len(), 4);
        assert_eq!(tickets[0].status, TicketStatus::Succeeded);
        assert!(tickets[0].depends_on.is_empty());
        assert_eq!(tickets[1].status, TicketStatus::Running);
        assert_eq!(tickets[1].depends_on, vec!["01"]);
        assert_eq!(tickets[2].status, TicketStatus::Blocked);
        assert_eq!(tickets[2].depends_on, vec!["02"]);
        assert_eq!(tickets[3].status, TicketStatus::Pending);
        assert_eq!(tickets[3].depends_on, vec!["03"]);
    }
}
