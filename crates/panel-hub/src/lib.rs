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
//! * [`web_api`] — the [`TicketScheduler`] (Stage 3 ticket DAG instantiation and topological
//!   unlocking, Stage 4 sign-off), the decision router ([`WebRuntime`]), the REST endpoints and the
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
//! same idea for Stage 3/4: its [`TicketScheduler`] enqueues `DispatchTicket` and
//! `FinalizeAcceptance` through that one gateway, and publishes every state change on
//! [`AppState::events`].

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
    acceptance_bundle_route, attention_inbox, batch_resolve_route, brief_detail_route,
    create_brief_route, create_project_route, event_stream, integration_branch, list_briefs_route,
    list_projects_route, project_detail_route, resolve_card_route, AcceptanceBundleResponse,
    AttentionInboxResponse, BatchResolveReply, BatchResolveRequest, BriefDetailResponse,
    BriefSummary, CreateBriefReply, CreateBriefRequest, CreateProjectRequest, EventBus, HubEvent,
    ProjectDetailResponse, ProjectResponse, ResolveCardRequest, ResolveReply, RoundResponse,
    SchedulerConfig, TicketResponse, TicketScheduler, WebError, WebRuntime,
    CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG, CARD_OPTION_TIER2_APPROVE,
    CARD_OPTION_TIER2_DENY, DEFAULT_MAX_VERIFY_RETRIES, DEFAULT_TARGET_BRANCH, EVENT_BUS_CAPACITY,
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
}

use axum::routing::{delete, get, post};
use axum::{middleware, Router};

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

/// Compose the Hub's HTTP router.
///
/// Three disjoint islands:
///
/// * `/api/v1/auth/login` is public.
/// * The Web-session island (`/api/v1/auth/*`, `/api/v1/admin/*`) is guarded by
///   [`auth::require_web_session`], which also enforces `X-CSRF-Token` on mutations.
/// * The Worker island (`/api/v1/worker/*`) is guarded by [`auth::require_worker_node`] and never
///   looks at cookies.
pub fn router(state: AppState) -> Router {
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
        .route("/api/v1/projects/{project_id}", get(project_detail_route))
        .route(
            "/api/v1/projects/{project_id}/briefs",
            post(create_brief_route).get(list_briefs_route),
        )
        .route("/api/v1/briefs/{brief_id}", get(brief_detail_route))
        .route(
            "/api/v1/briefs/{brief_id}/acceptance-bundle",
            get(acceptance_bundle_route),
        )
        .route("/api/v1/attention-inbox", get(attention_inbox))
        .route(
            "/api/v1/attention-inbox/{card_id}/resolve",
            post(resolve_card_route),
        )
        .route(
            "/api/v1/attention-inbox/batch-resolve",
            post(batch_resolve_route),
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

    let public = Router::new().route("/api/v1/auth/login", post(login));

    public.merge(web).merge(worker).with_state(state)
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
            HubCommand::DispatchExplore(command) => {
                assert_eq!(command.proposal_round, 1);
                assert_eq!(command.brief.brief_id, brief.brief_id);
            }
            other => panic!("expected DispatchExplore, got {other:?}"),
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
}
