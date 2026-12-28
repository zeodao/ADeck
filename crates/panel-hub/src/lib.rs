//! `panel-hub` — the internet-facing control plane Hub.
//!
//! Module map (see `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries"):
//!
//! * [`db`] — SQLite WAL storage: schema plus typed row access.
//! * [`auth`] — the three credential domains: Web sessions (Argon2id + CSRF + rate limiting) and
//!   Worker `Node Token`s (SHA-256 digests with instant revocation).
//! * [`worker_gateway`] — the `25 s` long poll, the persistent `outbox_commands` delivery queue,
//!   `(worker_id, seq_id)` idempotent ingestion, and reconnect reconciliation.
//! * [`workflow_engine`] — the Stage 1 → Stage 2 state machine: brief freezing, the blind
//!   dual-proposal round, `FailedDegraded` recovery, and `round + 1` re-exploration.
//! * [`mcp_client`] — [`BlindMcpClient`], the outbound `solution-mcp` client whose signature
//!   physically isolates the `WorkerProposal` from the external model.
//! * [`attention_ranker`] — the deterministic ROI score behind the Attention Inbox, the `QuickBatch`
//!   grouping, and the [`TicketGraph`] algebra the Stage 3 scheduler unlocks tickets with.
//! * [`web_api`] — the [`ImplementFlowScheduler`] (Stage 3 `/pi-matt-implement-flow` dispatch and
//!   Stage 4 sign-off/rework), the decision router ([`WebRuntime`]), the REST endpoints and the
//!   [`EventBus`] behind `GET /api/v1/events/stream`.
//!
//! The HTTP surface is three disjoint islands — public login, the Web-session island, and the
//! Worker-token island — so a route cannot be added to a domain without naming that domain's
//! guard:
//!
//! | Route | Domain | Guard |
//! | :--- | :--- | :--- |
//! | `POST /api/v1/auth/login` | public | Argon2id + sliding-window failure limiter |
//! | `GET /api/v1/auth/session` | A (Web) | cookie; re-exposes the CSRF token after a reload |
//! | `POST /api/v1/auth/logout` | A (Web) | cookie + `X-CSRF-Token` |
//! | `POST /api/v1/admin/worker-tokens` | A (Web) | cookie + `X-CSRF-Token`; returns the token once |
//! | `GET /api/v1/admin/worker-tokens` | A (Web) | cookie; liveness for the token console |
//! | `DELETE /api/v1/admin/worker-tokens/{worker_id}` | A (Web) | cookie + `X-CSRF-Token`; instant revocation |
//! | `GET /api/v1/worker/identity` | B (Worker) | `Authorization: Bearer <node_token>` |
//! | `GET /api/v1/worker/poll` | B (Worker) | bearer; `25 s` long poll, `204` on the ceiling |
//! | `POST /api/v1/worker/events` | B (Worker) | bearer; idempotent by `(worker_id, seq_id)` |
//! | `POST /api/v1/worker/reconcile` | B (Worker) | bearer; `ReconcileSnapshot` → `ReconcileDirective` |
//! | `POST /api/v1/projects` | A (Web) | cookie + `X-CSRF-Token`; bind a repository to a Worker |
//! | `GET /api/v1/projects` | A (Web) | cookie; every project with its Stage 1 baseline |
//! | `GET /api/v1/projects/{project_id}` | A (Web) | cookie; one project, its baseline, its briefs |
//! | `POST /api/v1/projects/{project_id}/inspect` | A (Web) | cookie + `X-CSRF-Token`; queue baseline & health inspection |
//! | `POST /api/v1/projects/{project_id}/briefs` | A (Web) | cookie + `X-CSRF-Token`; freeze Stage 1 |
//! | `GET /api/v1/projects/{project_id}/briefs` | A (Web) | cookie; the project's briefs |
//! | `GET /api/v1/briefs/{brief_id}` | A (Web) | cookie; round, report, DAG and open cards |
//! | `GET /api/v1/attention-inbox` | A (Web) | cookie; open cards ranked by ROI, plus Quick Batches |
//! | `POST /api/v1/attention-inbox/{card_id}/resolve` | A (Web) | cookie + `X-CSRF-Token`; one decision |
//! | `POST /api/v1/attention-inbox/batch-resolve` | A (Web) | cookie + `X-CSRF-Token`; one Quick Batch |
//! | `GET /api/v1/events/stream` | A (Web) | cookie; SSE frames for cards, stages, tickets, telemetry |
//!
//! Two notes on that surface. `GET /api/v1/worker/identity` is the Domain B probe the
//! cross-domain boundary is tested against; the three gateway routes beside it are
//! [`worker_gateway`]'s. The session, logout and worker-token list routes exist because
//! `panel-web` (M5-T1) owns only `packages/panel-web/**`: without a CSRF re-bootstrap, a logout and
//! a worker list it cannot implement its Auth/Tokens view. The four Web-session routes at the
//! bottom are [`web_api`]'s: the inbox, the two decision endpoints and the SSE stream `panel-web`
//! (M5-T2, M5-T4) reads them from.
//!
//! [`AppState::workflow_engine`] is how the Stage 2 engine joins that composition: it borrows the
//! Hub's [`Db`] and the *same* [`WorkerGateway`], so a `DispatchExplore` enqueued by the engine
//! wakes a suspended Worker long poll exactly like any other directive. [`AppState::web`] is the
//! same idea for Stage 3/4: its [`ImplementFlowScheduler`] enqueues `PrepareImplementFlowBranch`,
//! `DispatchImplementFlow`, `ReworkStage4`, and `FinalizeAcceptance` through that one gateway, and
//! publishes every state change on [`AppState::events`].

#![forbid(unsafe_code)]
// The ticket's lint bar, enforced in-source: clippy fails on any new warning whether or not the
// caller passes `-D warnings`.
#![deny(clippy::all)]

pub mod attention_ranker;
pub mod auth;
pub mod db;
pub mod mcp_client;
pub mod web_api;
pub mod worker_gateway;
pub mod workflow_engine;

pub use attention_ranker::{
    AttentionInbox, AttentionRanker, QuickBatch, RankerWeights, TicketGraph,
};
pub use auth::{
    issue_worker_token, list_worker_tokens, login, logout, require_web_session,
    require_worker_node, revoke_worker_token, session_info, worker_identity, AuthConfig,
    AuthService, ClientAddressSource, LoginRequest, LoginResponse, WebSession, WorkerNode,
};
pub use db::{Db, DbError};
pub use mcp_client::{BlindMcpClient, McpCallPolicy, McpJobTicket};
pub use web_api::{
    abort_session_route, acceptance_bundle_route, archive_brief_route, attention_inbox,
    batch_resolve_route, brief_detail_route, brief_round_detail_route, brief_rounds_route,
    cancel_brief_route, create_brief_route, create_project_route, delete_card_route,
    dismiss_notices_route, event_stream, health_route, inject_feedback_route,
    inspect_project_route, integration_branch, list_briefs_route, list_projects_route,
    list_sessions_route, project_detail_route, resolve_card_route, spec_query_route,
    update_project_route, AbortSessionRequest, AcceptanceBundleResponse, AgentSessionResponse,
    AttentionInboxResponse, BatchResolveReply, BatchResolveRequest, BriefDetailResponse,
    BriefSummary, CancelBriefReply, CreateBriefReply, CreateBriefRequest, CreateProjectRequest,
    DeleteCardQuery, DeleteCardReply, DismissNoticesReply, DismissNoticesRequest, EventBus,
    HubEvent, ImplementFlowScheduler, InjectFeedbackRequest, ListBriefsQuery, PostSpecQueryRequest,
    ProjectDetailResponse, ProjectResponse, ResolveCardRequest, ResolveReply, RoundListResponse,
    RoundOutcome, RoundResponse, RoundSummary, SchedulerConfig, SessionActionReply,
    SessionListQuery, SessionListResponse, SpecQueryAcceptedReply, TicketResponse,
    UpdateProjectRequest, WebError, WebRuntime, CARD_OPTION_ACCEPT_AND_MERGE,
    CARD_OPTION_ACCEPT_AND_TAG, CARD_OPTION_CANCEL_BRIEF, CARD_OPTION_PREFLIGHT_COMMIT_ALL,
    CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP,
    CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS, CARD_OPTION_STAGE3_COLD_RESUME,
    CARD_OPTION_STAGE4_REJECT_AND_REWORK, CARD_OPTION_TIER2_APPROVE, CARD_OPTION_TIER2_DENY,
    DEFAULT_MAX_VERIFY_RETRIES, DEFAULT_TARGET_BRANCH, EVENT_BUS_CAPACITY,
};
pub use worker_gateway::{
    clamp_timeout_secs, poll_commands, reconcile, session_binding, submit_events, EventsAccepted,
    GatewayError, PollQuery, SessionBinding, WorkerGateway, DEFAULT_POLL_TIMEOUT_SECS,
    LONG_POLL_CEILING_SECS,
};
pub use workflow_engine::{
    Stage2Decision, Stage2Reply, Stage2Step, WorkflowEngine, CARD_OPTION_APPROVE_AND_FREEZE,
    CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL, CARD_OPTION_REFINE_MCP_SOLUTION,
    CARD_OPTION_REJECT_AND_RE_EXPLORE, CARD_OPTION_RETRY_MCP, CARD_OPTION_RETRY_STAGE2_SESSION,
};

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Everything a Hub service layer can fail with.
///
/// The workflow engine (`M2-T3`) and the HTTP surface (`M2-T4`) both return this one type, so a
/// handler never has to unwrap a nested error before rendering a status code. Contract
/// violations bubble up from `panel-protocol` unchanged ([`HubError::Stage2`],
/// [`HubError::Report`]) because an illegal Stage 2 transition and a bias-invariant violation are
/// both caller errors, not Hub faults.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    /// SQLite rejected a statement.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The Worker gateway could not persist or re-read a directive.
    #[error(transparent)]
    Gateway(#[from] worker_gateway::GatewayError),
    /// The requested `Stage2SubState` change is not in the M1 transition matrix.
    #[error(transparent)]
    Stage2(#[from] panel_protocol::state::ProtocolError),
    /// A `ComparisonReport` failed the anti-anchoring invariants.
    #[error(transparent)]
    Report(#[from] panel_protocol::validation::ReportValidationError),
    /// `solution-mcp` could not be reached, after every configured attempt.
    #[error("solution-mcp unreachable after {attempts} attempt(s): {detail}")]
    McpTransport {
        /// How many HTTP attempts were made.
        attempts: u32,
        /// The last transport-level diagnostic.
        detail: String,
    },
    /// `solution-mcp` answered, but refused the call (bad argument, JSON-RPC error, credential).
    #[error("solution-mcp refused the call: {detail}")]
    McpRefused {
        /// The diagnostic the server returned, or the status code when it returned none.
        detail: String,
    },
    /// The external job finished with `failed`.
    #[error("solution-mcp job {task_id} failed: {error}")]
    McpJobFailed {
        /// The job that failed.
        task_id: String,
        /// The server's structured diagnostic.
        error: String,
    },
    /// The external job did not leave `queued`/`running` inside the call budget.
    #[error("solution-mcp job {task_id} did not finish within {budget_ms} ms")]
    McpTimeout {
        /// The job that timed out.
        task_id: String,
        /// The configured budget, in milliseconds.
        budget_ms: u64,
    },
    /// A request body was rejected before any state was touched.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// No `workers` row carries this identifier.
    #[error("unknown worker `{0}`")]
    UnknownWorker(String),
    /// No `projects` row carries this identifier.
    #[error("unknown project `{0}`")]
    UnknownProject(String),
    /// The project is bound to no Worker, so no directive can be dispatched for it.
    #[error("project `{0}` is not bound to a Worker")]
    UnboundProject(String),
    /// An anonymous project cannot be inspected on demand.
    #[error("anonymous project `{0}` cannot be inspected")]
    AnonymousProject(String),
    /// A submitted report describes a different requirement, round, project or mode.
    #[error("the ComparisonReport does not describe brief `{brief_id}` round {round}")]
    ReportMismatch {
        /// The brief the report claims to decide.
        brief_id: String,
        /// The round the report claims to decide.
        round: u32,
    },
    /// No `briefs` row carries this identifier.
    #[error("unknown brief `{0}`")]
    UnknownBrief(String),
    /// The brief has been archived and is read-only.
    #[error("brief `{brief_id}` is archived and read-only")]
    BriefArchived {
        /// The archived requirement.
        brief_id: String,
    },
    /// The event belongs to a round the brief has already left behind.
    #[error("brief `{brief_id}` round {round} is not the active round {active_round}")]
    StaleRound {
        /// The requirement the event claimed.
        brief_id: String,
        /// The round the event claimed.
        round: u32,
        /// The round the brief is actually on.
        active_round: u32,
    },
    /// A Stage 2 step needs a round artifact that has not been recorded.
    #[error("brief `{brief_id}` round {round} has no {missing}")]
    MissingRoundArtifact {
        /// The requirement whose round is incomplete.
        brief_id: String,
        /// The round that is incomplete.
        round: u32,
        /// The artifact the step needs, e.g. `worker_proposal`.
        missing: &'static str,
    },
    /// The brief cannot be archived while still running or holding open inbox cards.
    #[error("brief `{brief_id}` cannot be archived: {reason}")]
    BriefNotArchivable {
        /// The requirement that could not be archived.
        brief_id: String,
        /// Why archiving was rejected.
        reason: &'static str,
    },
    /// No `attention_cards` row carries this identifier.
    #[error("unknown attention card `{0}`")]
    UnknownCard(String),
    /// The card was already resolved or superseded.
    #[error("attention card `{card_id}` is already `{status}`")]
    CardNotOpen {
        /// The card that was offered twice.
        card_id: String,
        /// Its current lifecycle state.
        status: &'static str,
    },
    /// The resolution does not name the option the card offers.
    #[error("attention card `{card_id}` offers no option `{option_id}`")]
    UnknownCardOption {
        /// The card being resolved.
        card_id: String,
        /// The option the caller chose.
        option_id: String,
    },
    /// A `Retry Stage 2 Session` decision arrived for a step that has nothing to re-run.
    #[error("brief `{brief_id}` is in `{substate}`, which has no Stage 2 step to re-dispatch")]
    Stage2SessionNotRetryable {
        /// The requirement whose card was decided.
        brief_id: String,
        /// The sub-state the brief is actually in.
        substate: &'static str,
    },
    /// The chosen option belongs to a stage this ticket does not own (Stage 3 dispatch, Stage 4).
    #[error("decision `{option_id}` on card `{card_id}` is owned by another stage")]
    DecisionNotOwned {
        /// The card being resolved.
        card_id: String,
        /// The option the caller chose.
        option_id: String,
    },
    /// The `TicketDAGDraft` the Commander approved does not describe an executable graph.
    #[error(transparent)]
    Dag(#[from] panel_protocol::dag::DagValidationError),
    /// A Stage 3 ticket or `WorkflowStage` change is not in the M1 transition matrix.
    #[error(transparent)]
    Transition(panel_protocol::state::ProtocolError),
    /// The Web runtime has no Stage 2 engine attached, so it cannot apply a Stage 2 decision.
    #[error("no Stage 2 engine is attached to this Hub's Web runtime")]
    Stage2EngineUnavailable,
    /// The spec cannot be frozen while a mandatory question of its report is unanswered.
    #[error(
        "card `{card_id}` cannot be approved while open questions {question_ids:?} are unanswered"
    )]
    UnansweredOpenQuestions {
        /// The gate card being approved.
        card_id: String,
        /// The mandatory questions still lacking an answer.
        question_ids: Vec<String>,
    },
    /// Commander submitted an option that requires a non-empty natural-language `note`.
    #[error("card `{card_id}` option `{option_id}` requires a non-empty note")]
    MissingDecisionNote {
        /// The card being resolved.
        card_id: String,
        /// The option that required a note (`reply_grill` or `return_to_grill`).
        option_id: &'static str,
    },
    /// An `AcceptanceBundle` arrived before every ticket of the brief succeeded.
    #[error(
        "brief `{brief_id}` is not ready for acceptance; unfinished tickets: {pending_tickets:?}"
    )]
    AcceptanceNotReady {
        /// The requirement whose tickets are unfinished.
        brief_id: String,
        /// The tickets that have not reached `Succeeded`.
        pending_tickets: Vec<String>,
    },
    /// A sign-off was resolved before any `AcceptanceBundle` had been uploaded.
    #[error("brief `{0}` has no acceptance bundle to sign off")]
    MissingAcceptanceBundle(String),
    /// The bundle names a project that does not own the brief it describes.
    #[error("acceptance bundle for brief `{brief_id}` claims project `{project_id}`")]
    BundleMismatch {
        /// The requirement the bundle describes.
        brief_id: String,
        /// The project the bundle claims to belong to.
        project_id: String,
    },
    /// No open Quick Batch carries that `batch_group_id`.
    #[error("no open attention cards form quick batch `{0}`")]
    UnknownBatch(String),
    /// No Stage 3 ticket carries this identifier, so the directive it implies has no work item.
    #[error("unknown ticket `{0}`")]
    UnknownTicket(String),
    /// A brief with this identifier has already been frozen.
    #[error("brief `{0}` already exists")]
    DuplicateBrief(String),
    /// No agent session carries this identifier.
    #[error("unknown agent session `{0}`")]
    UnknownSession(String),
    /// The session is an unmanaged developer terminal and cannot be steered or aborted by the Hub.
    #[error("session `{0}` is unmanaged and cannot be controlled by the Hub")]
    SessionNotManaged(String),
    /// The session has already ended and can no longer receive commands.
    #[error("session `{0}` has already ended")]
    SessionEnded(String),
}

use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::http::{header, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{middleware, Json, Router};
use serde_json::json;

/// Shared state handed to every handler: the database, the authentication service, the Worker
/// gateway that owns the outbox wake channels, and the Web-side runtime that ranks the inbox,
/// schedules the Stage 3 ticket DAG and publishes the SSE frames.
#[derive(Clone)]
pub struct AppState {
    /// Durable Hub state.
    pub db: Db,
    /// Session/CSRF/rate-limit policy and the sliding failure window.
    pub auth: Arc<AuthService>,
    /// Worker long-poll delivery, idempotent ingestion and reconcile. One per process, shared by
    /// every handler and by the modules that enqueue directives (M2-T3, M2-T4).
    pub gateway: Arc<WorkerGateway>,
    /// The SSE fan-out every state change is published on.
    pub events: Arc<EventBus>,
    /// The Attention Inbox ranker, the decision router and the Stage 3/4 scheduler.
    pub web: Arc<WebRuntime>,
}

impl AppState {
    /// Build the shared state for `db` under the given authentication policy.
    ///
    /// The Stage 3/4 runtime starts without a Stage 2 engine: [`AppState::with_stage2_engine`] is how
    /// the Hub runtime attaches the [`BlindMcpClient`] the Stage 2 decisions need. Everything else —
    /// the inbox, the ticket scheduler, the SSE stream — works without one.
    pub fn new(db: Db, config: AuthConfig) -> Self {
        let gateway = Arc::new(WorkerGateway::new(db.clone()));
        let events = Arc::new(EventBus::new());
        let web = Arc::new(WebRuntime::new(
            db.clone(),
            Arc::clone(&gateway),
            Arc::clone(&events),
        ));
        Self {
            db,
            auth: Arc::new(AuthService::new(config)),
            gateway,
            events,
            web,
        }
    }

    /// Attach the `solution-mcp` client the Stage 2 decisions need, returning the updated state.
    ///
    /// The Hub binary attaches it from `PANEL_HUB_SOLUTION_MCP_URL` + `PANEL_HUB_SOLUTION_MCP_TOKEN`
    /// when both are configured; a Hub without them (and every test that does not decide a Stage 2
    /// card) leaves it off, and only then does a Stage 2 decision answer
    /// [`HubError::Stage2EngineUnavailable`].
    pub fn with_stage2_engine(mut self, mcp: BlindMcpClient) -> Self {
        self.web = Arc::new((*self.web).clone().attach_stage2_engine(mcp));
        self
    }

    /// Replace the Stage 3/4 scheduler's policy: the Stage 4 target branch and the Phase A/B retry
    /// budget. The binary sets the branch from `PANEL_HUB_TARGET_BRANCH`.
    pub fn with_scheduler_config(mut self, config: SchedulerConfig) -> Self {
        self.web = Arc::new((*self.web).clone().with_scheduler_config(config));
        self
    }

    /// Build the Stage 2 workflow engine over this Hub's database and gateway.
    ///
    /// The engine shares the [`Db`] and the [`WorkerGateway`] rather than opening its own, which is
    /// what makes an engine-enqueued `DispatchExplore`/`DispatchCompare` reach a suspended
    /// `GET /api/v1/worker/poll` through the gateway's wake channel.
    pub fn workflow_engine(&self, mcp: BlindMcpClient) -> WorkflowEngine {
        WorkflowEngine::new(self.db.clone(), Arc::clone(&self.gateway), mcp)
            .with_events(Arc::clone(&self.events))
    }
}

/// Current wall clock in Unix milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// `bytes` cryptographically random bytes, lower-case hex encoded.
///
/// Used for identifiers, session tokens and `Node Token`s; every one of them ends up stored only
/// as a SHA-256 digest.
pub fn random_hex(bytes: usize) -> String {
    use rand::RngCore;

    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    db::hex(&buf)
}

/// Everything the first-boot admin bootstrap can fail with.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// The database refused the user row.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The password could not be hashed.
    #[error(transparent)]
    Auth(#[from] auth::AuthError),
}

/// Seed the Commander account from operator-supplied credentials.
///
/// The password is hashed with Argon2id exactly once: a restart on an existing database returns
/// the existing `user_id` and leaves `users.password_argon2id` untouched, so a stale environment
/// variable can never silently reset a live credential.
pub async fn bootstrap_admin_user(
    db: &Db,
    username: &str,
    password: &str,
) -> Result<String, BootstrapError> {
    if let Some(existing) = db.user_by_username(username).await? {
        return Ok(existing.user_id);
    }
    let password_argon2id = auth::hash_password(password)?;
    Ok(db
        .ensure_user(username, &password_argon2id, now_ms())
        .await?)
}

/// Compose the Hub's HTTP router without static Web hosting.
pub fn router(state: AppState) -> Router {
    router_with_web_dist(state, None)
}

/// Compose the Hub's HTTP router, optionally serving the built `panel-web` static assets from
/// `web_dist` (`PANEL_HUB_WEB_DIST`) with strict traversal checks and SPA `index.html` fallback
/// for non-`/api/*` routes.
///
/// Three disjoint API islands plus optional static hosting:
///
/// * `/health` and `/api/v1/auth/login` are public.
/// * The Web-session island (`/api/v1/auth/*`, `/api/v1/admin/*`, `/api/v1/projects/*`,
///   `/api/v1/briefs/*`, `/api/v1/sessions/*`, `/api/v1/attention-inbox/*`,
///   `/api/v1/events/stream`) is guarded by [`auth::require_web_session`], which also enforces
///   `X-CSRF-Token` on mutations.
/// * The Worker island (`/api/v1/worker/*`) is guarded by [`auth::require_worker_node`] and never
///   looks at cookies.
pub fn router_with_web_dist(state: AppState, web_dist: Option<PathBuf>) -> Router {
    let web = Router::new()
        .route("/api/v1/auth/session", get(session_info))
        .route("/api/v1/auth/logout", post(logout))
        .route(
            "/api/v1/admin/worker-tokens",
            post(issue_worker_token).get(list_worker_tokens),
        )
        .route(
            "/api/v1/admin/worker-tokens/{worker_id}",
            delete(revoke_worker_token),
        )
        .route(
            "/api/v1/projects",
            post(create_project_route).get(list_projects_route),
        )
        .route(
            "/api/v1/projects/{project_id}",
            get(project_detail_route).patch(update_project_route),
        )
        .route(
            "/api/v1/projects/{project_id}/inspect",
            post(inspect_project_route),
        )
        .route(
            "/api/v1/projects/{project_id}/briefs",
            post(create_brief_route).get(list_briefs_route),
        )
        .route("/api/v1/briefs/{brief_id}", get(brief_detail_route))
        .route("/api/v1/briefs/{brief_id}/rounds", get(brief_rounds_route))
        .route(
            "/api/v1/briefs/{brief_id}/rounds/{round}",
            get(brief_round_detail_route),
        )
        .route("/api/v1/briefs/{brief_id}/cancel", post(cancel_brief_route))
        .route(
            "/api/v1/briefs/{brief_id}/archive",
            post(archive_brief_route),
        )
        .route(
            "/api/v1/briefs/{brief_id}/spec-query",
            post(spec_query_route),
        )
        .route(
            "/api/v1/briefs/{brief_id}/acceptance-bundle",
            get(acceptance_bundle_route),
        )
        .route("/api/v1/sessions", get(list_sessions_route))
        .route(
            "/api/v1/sessions/{session_id}/abort",
            post(abort_session_route),
        )
        .route(
            "/api/v1/sessions/{session_id}/feedback",
            post(inject_feedback_route),
        )
        .route("/api/v1/attention-inbox", get(attention_inbox))
        .route(
            "/api/v1/attention-inbox/{card_id}",
            delete(delete_card_route),
        )
        .route(
            "/api/v1/attention-inbox/{card_id}/resolve",
            post(resolve_card_route),
        )
        .route(
            "/api/v1/attention-inbox/batch-resolve",
            post(batch_resolve_route),
        )
        .route(
            "/api/v1/attention-inbox/dismiss-notices",
            post(dismiss_notices_route),
        )
        .route("/api/v1/events/stream", get(event_stream))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_web_session,
        ));

    let worker = Router::new()
        .route("/api/v1/worker/identity", get(worker_identity))
        .route("/api/v1/worker/poll", get(poll_commands))
        .route("/api/v1/worker/events", post(submit_events))
        .route("/api/v1/worker/reconcile", post(reconcile))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_worker_node,
        ));

    let public = Router::new()
        .route("/health", get(health_route))
        .route("/api/v1/auth/login", post(login));

    let mut app = public.merge(web).merge(worker).with_state(state);
    if let Some(root) = web_dist {
        let canonical_root = std::fs::canonicalize(&root).unwrap_or(root);
        let root_arc = Arc::new(canonical_root);
        app = app.fallback(move |method: Method, uri: Uri| {
            let root = Arc::clone(&root_arc);
            async move { serve_static_web(root, method, uri).await }
        });
    }
    app
}

/// Serve static files from `root` (`PANEL_HUB_WEB_DIST`) with strict path-traversal protection and
/// SPA fallback to `index.html` for non-`/api/*` routes.
async fn serve_static_web(root: Arc<PathBuf>, method: Method, uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found", "message": "route not found" })),
        )
            .into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let Some(decoded) = percent_decode_path(path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if contains_traversal(&decoded) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let trimmed = decoded.trim_start_matches('/');
    let rel = Path::new(trimmed);
    for component in rel.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return StatusCode::FORBIDDEN.into_response();
            }
        }
    }

    if !trimmed.is_empty() {
        let candidate = root.join(rel);
        match tokio::fs::canonicalize(&candidate).await {
            Ok(canonical) => {
                if !canonical.starts_with(root.as_ref()) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                if tokio::fs::metadata(&canonical)
                    .await
                    .is_ok_and(|meta| meta.is_file())
                {
                    return file_response(&canonical, method == Method::HEAD).await;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return StatusCode::FORBIDDEN.into_response(),
        }
    }

    // SPA fallback: serve `index.html` for non-`/api/*` routes.
    let index_path = root.join("index.html");
    match tokio::fs::canonicalize(&index_path).await {
        Ok(canonical) if canonical.starts_with(root.as_ref()) => {
            file_response(&canonical, method == Method::HEAD).await
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn file_response(path: &Path, head_only: bool) -> Response {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let content_type = content_type_for(path);
            let len = bytes.len();
            let body = if head_only {
                Body::empty()
            } else {
                Body::from(bytes)
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, len)
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = from_hex_digit(bytes[i + 1])?;
            let lo = from_hex_digit(bytes[i + 2])?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn contains_traversal(decoded: &str) -> bool {
    decoded.contains('\\') || decoded.contains('\0') || decoded.split('/').any(|seg| seg == "..")
}

fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("txt") => "text/plain; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sha256_hex;
    use crate::mcp_client::fixtures::sample_brief;
    use crate::mcp_client::mock::{MockSolutionMcp, Script};
    use crate::mcp_client::McpCallPolicy;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use panel_protocol::wire::{HubCommand, HubCommandEnvelope};
    use tower::ServiceExt;

    /// The Stage 2 engine composed over the Hub's own state reaches the Worker over HTTP.
    ///
    /// This is the composition test for `M2-T3`: it proves [`AppState::workflow_engine`] shares the
    /// Hub's [`Db`] *and* its [`WorkerGateway`], so a `DispatchExplore` the engine enqueues comes
    /// back out of the `25 s` long poll instead of sitting in a private outbox.
    #[tokio::test]
    async fn an_engine_dispatch_reaches_the_worker_long_poll() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open db");
        db.init().await.expect("init");

        let node_token = "node_token_for_tests";
        let worker_id = db
            .insert_worker("work-wsl-01", &sha256_hex(node_token))
            .await
            .expect("register worker");
        let state = AppState::new(db, AuthConfig::default());
        let server = MockSolutionMcp::start(Script::NeverCompletes).await;
        let engine = state.workflow_engine(
            BlindMcpClient::new(server.endpoint(), "mcp_live_test_token")
                .with_policy(McpCallPolicy::with_short_budgets()),
        );

        let project_id = engine
            .register_project("panel", &worker_id)
            .await
            .expect("bind project");
        let mut brief = sample_brief(false);
        brief.project_id = project_id;
        engine
            .freeze_brief(&brief, "b847ef5")
            .await
            .expect("freeze the brief");

        let response = router(state)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/worker/poll?timeout_s=0")
                    .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("route");

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        let envelopes: Vec<HubCommandEnvelope> =
            serde_json::from_slice(&bytes).expect("the poll answer is an envelope array");
        assert_eq!(envelopes.len(), 1, "the frozen brief's exploration is owed");
        match &envelopes[0].command {
            HubCommand::DispatchStage2Grill(command) => {
                assert_eq!(command.proposal_round, 1);
                assert_eq!(command.brief.brief_id, brief.brief_id);
            }
            other => panic!("expected DispatchStage2Grill, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn bootstrapping_the_admin_stores_an_argon2id_hash_and_never_rewrites_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open db");
        db.init().await.expect("init");

        bootstrap_admin_user(&db, "commander", "s3cret")
            .await
            .expect("bootstrap");
        let first = db
            .user_by_username("commander")
            .await
            .expect("lookup")
            .expect("user exists");
        assert!(
            first.password_argon2id.starts_with("$argon2id$"),
            "password must be stored as an Argon2id PHC string: {}",
            first.password_argon2id
        );
        assert!(auth::verify_password(&first.password_argon2id, "s3cret"));
        assert!(!auth::verify_password(&first.password_argon2id, "other"));

        // A restart with a different environment password must not rewrite the credential.
        bootstrap_admin_user(&db, "commander", "other-password")
            .await
            .expect("second bootstrap");
        let second = db
            .user_by_username("commander")
            .await
            .expect("lookup")
            .expect("user exists");
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn static_web_dist_serves_assets_with_mime_types_spa_fallback_and_blocks_traversal() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open db");
        db.init().await.expect("init");

        let dist = dir.path().join("dist");
        let assets = dist.join("assets");
        std::fs::create_dir_all(&assets).expect("create dist/assets");
        std::fs::write(
            dist.join("index.html"),
            "<!doctype html><div id=root></div>",
        )
        .expect("index.html");
        std::fs::write(assets.join("app.js"), "console.log('panel');").expect("app.js");
        std::fs::write(assets.join("app.css"), "body { color: #111; }").expect("app.css");
        std::fs::write(assets.join("logo.svg"), "<svg></svg>").expect("logo.svg");
        // Secret file outside `dist/` that traversal must never reach.
        std::fs::write(dir.path().join("secret.txt"), "TOP-SECRET").expect("secret");

        let state = AppState::new(db, AuthConfig::default());
        let app = router_with_web_dist(state, Some(dist));

        // 1) Root serves index.html with text/html MIME.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("route");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .expect("body");
        assert!(String::from_utf8_lossy(&body).contains("id=root"));

        // 2) Static assets carry proper MIME types (.js, .css, .svg).
        for (uri, expected_mime) in [
            ("/assets/app.js", "application/javascript; charset=utf-8"),
            ("/assets/app.css", "text/css; charset=utf-8"),
            ("/assets/logo.svg", "image/svg+xml"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .body(Body::empty())
                        .expect("req"),
                )
                .await
                .expect("route");
            assert_eq!(resp.status(), StatusCode::OK, "asset {uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some(expected_mime),
                "MIME for {uri}"
            );
        }

        // 3) SPA fallback serves `index.html` for non-`/api/*` client routes.
        let spa = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/projects/proj-1/briefs/brief-2")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("route");
        assert_eq!(spa.status(), StatusCode::OK);
        assert_eq!(
            spa.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );

        // 4) Unknown `/api/*` paths return 404 JSON, never `index.html`.
        let api_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/does-not-exist")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("route");
        assert_eq!(api_missing.status(), StatusCode::NOT_FOUND);

        // 5) Directory traversal (`..` and percent-encoded `%2e%2e`) is blocked.
        for bad_uri in [
            "/../secret.txt",
            "/assets/../../secret.txt",
            "/%2e%2e/secret.txt",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(bad_uri)
                        .body(Body::empty())
                        .expect("req"),
                )
                .await
                .expect("route");
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "traversal must be blocked for {bad_uri}"
            );
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .expect("body");
            assert!(
                !String::from_utf8_lossy(&bytes).contains("TOP-SECRET"),
                "must never leak outside files for {bad_uri}"
            );
        }
    }
}
