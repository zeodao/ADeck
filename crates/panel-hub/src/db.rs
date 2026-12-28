//! SQLite WAL persistence for `panel-hub`.
//!
//! The Hub owns exactly one SQLite database (see `docs/specs/m2-panel-hub.md` §"SQLite WAL Schema
//! Design"). Every connection is opened with:
//!
//! ```text
//! PRAGMA journal_mode = WAL;     -- concurrent readers alongside the long-poll writer
//! PRAGMA synchronous  = NORMAL;  -- WAL + NORMAL is durable across process crashes
//! PRAGMA foreign_keys = ON;      -- session/ticket/project rows cannot dangle
//! ```
//!
//! Table and column names are the canonical `GLOSSARY.md` / spec spellings; the workflow engine
//! (M2-T3), the ticket scheduler (M2-T4) and the worker gateway (M2-T2) all read these same rows.
//!
//! This module is the only place that speaks SQL. Callers get typed rows and never see a
//! connection, so the WAL pragmas and the idempotent [`Db::init`] migration are impossible to
//! bypass by accident.
//!
//! # Schema evolution
//!
//! [`Db::init`] is `CREATE … IF NOT EXISTS` plus an idempotent additive migration list
//! ([`MIGRATIONS`]): a column added after an existing SQLite file was created is applied with
//! `ALTER TABLE … ADD COLUMN` exactly once, and running [`Db::init`] again changes nothing. There is
//! still no migration ledger — the control plane is pre-release, so a *destructive* change (dropping
//! or retyping a column) still means deleting the database file and booting again.

use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

use panel_protocol::card_options::CARD_OPTION_STAGE3_COLD_RESUME;
use panel_protocol::domain::{
    anonymous_project_id, AcceptanceBundle, AgentRuntimeKind, AttentionCard, AttentionKind,
    AttentionResolution, AttentionStatus, ComparisonReport, DomainDocDraft,
    ImplementFlowLedgerSnapshot, OpenQuestion, ProposalBody, RepoBaselineFacts, RequirementBrief,
    SanitizedRepoFacts, SpecQueryResult, Stage2ChatRole, Stage2ChatTurn, Stage2GrillLedger,
    Stage2SpecSnapshot, TicketDAGDraft, TicketSpec, VerifyReport, ANONYMOUS_PROJECT_NAME,
};
use panel_protocol::state::{AgentRunState, Stage2SubState, TicketStatus, WorkflowStage};
use panel_protocol::wire::{FinalizeAcceptanceMode, WorkerEvent, WorkerEventEnvelope};

use crate::random_hex;

/// Everything that can go wrong while persisting Hub state.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// The SQLite driver or a table constraint rejected the statement.
    #[error("sqlite error: {0}")]
    Sql(#[from] sqlx::Error),
    /// A revoked Worker was offered new work.
    ///
    /// A revoked `Node Token` can no longer authenticate, so binding a project to it would create a
    /// row no Worker can ever serve.
    ///
    /// The refusal is a storage error like any other here: the Web API maps every
    /// [`crate::HubError::Db`] to a `500` today, so `POST /api/v1/projects` naming a revoked Worker
    /// answers `500`, not the `4xx` the condition deserves. Publishing a distinct variant is what
    /// lets the project routes map it (`DbError::is_worker_name_conflict` is the shape to follow), and
    /// that mapping belongs to the Web API rather than to this module.
    #[error("worker `{worker_id}` is revoked")]
    WorkerRevoked {
        /// The Worker the write named.
        worker_id: String,
    },
    /// The database file could not be opened.
    #[error("database io error: {0}")]
    Io(#[from] std::io::Error),
    /// A stored JSON column no longer parses back into its `panel-protocol` type.
    #[error("column `{column}` holds malformed JSON: {source}")]
    Json {
        /// The column that failed to parse.
        column: &'static str,
        /// The serde diagnostic.
        #[source]
        source: serde_json::Error,
    },
    /// A stored state column holds a wire name the protocol crate does not know.
    #[error("column `{column}` holds `{value}`, which is not a known wire state")]
    CorruptState {
        /// The column that failed to parse.
        column: &'static str,
        /// The unrecognised wire name.
        value: String,
    },
}

impl DbError {
    /// Whether this error is the active-worker-name uniqueness guard firing.
    ///
    /// Callers translate it into a `409` instead of a `500`: re-using a name is a legitimate
    /// operator mistake, not a storage fault.
    pub fn is_worker_name_conflict(&self) -> bool {
        match self {
            Self::Sql(err) => err
                .as_database_error()
                .is_some_and(|db_err| db_err.message().contains("workers.name")),
            Self::Io(_)
            | Self::Json { .. }
            | Self::CorruptState { .. }
            | Self::WorkerRevoked { .. } => false,
        }
    }
}

/// Result alias for [`Db`] operations.
pub type Result<T> = std::result::Result<T, DbError>;

/// The eleven core tables the Hub schema guarantees after [`Db::init`].
pub const CORE_TABLES: [&str; 11] = [
    "users",
    "web_sessions",
    "workers",
    "projects",
    "briefs",
    "stage2_rounds",
    "tickets",
    "outbox_commands",
    "attention_cards",
    "worker_event_log",
    "agent_sessions",
];

/// Columns added after the first release, with the `ALTER TABLE` an existing file still needs.
///
/// `CREATE TABLE IF NOT EXISTS` cannot add a column to a table that already exists, so every
/// additive schema change is listed here as `(table, column, ddl)` and [`Db::init`] applies the ones
/// the file is still missing. A fresh file already has the column from [`SCHEMA_SQL`] and the entry
/// becomes a no-op, which is what makes the migration idempotent.
const MIGRATIONS: [(&str, &str, &str); 22] = [
    (
        "projects",
        "default_target_branch",
        "ALTER TABLE projects ADD COLUMN default_target_branch TEXT NOT NULL DEFAULT 'main'",
    ),
    (
        "briefs",
        "stage",
        // A `briefs` row only exists once Stage 1 is frozen, so an existing row is already inside
        // its own Stage 2 lifecycle (`docs/adr/0011-…`).
        "ALTER TABLE briefs ADD COLUMN stage TEXT NOT NULL DEFAULT 'specify'",
    ),
    (
        "tickets",
        "landed_at_ms",
        "ALTER TABLE tickets ADD COLUMN landed_at_ms INTEGER",
    ),
    (
        "worker_event_log",
        "dead_lettered_at_ms",
        "ALTER TABLE worker_event_log ADD COLUMN dead_lettered_at_ms INTEGER",
    ),
    (
        "worker_event_log",
        "last_error",
        "ALTER TABLE worker_event_log ADD COLUMN last_error TEXT",
    ),
    (
        "stage2_rounds",
        "grill_round",
        "ALTER TABLE stage2_rounds ADD COLUMN grill_round INTEGER NOT NULL DEFAULT 1",
    ),
    (
        "stage2_rounds",
        "grill_questions_json",
        "ALTER TABLE stage2_rounds ADD COLUMN grill_questions_json TEXT",
    ),
    (
        "stage2_rounds",
        "grill_ledger_json",
        "ALTER TABLE stage2_rounds ADD COLUMN grill_ledger_json TEXT",
    ),
    (
        "stage2_rounds",
        "domain_doc_draft_json",
        "ALTER TABLE stage2_rounds ADD COLUMN domain_doc_draft_json TEXT",
    ),
    (
        "stage2_rounds",
        "chat_turns_json",
        "ALTER TABLE stage2_rounds ADD COLUMN chat_turns_json TEXT",
    ),
    (
        "stage2_rounds",
        "spec_snapshot_json",
        "ALTER TABLE stage2_rounds ADD COLUMN spec_snapshot_json TEXT",
    ),
    (
        "briefs",
        "implement_flow_ledger_json",
        "ALTER TABLE briefs ADD COLUMN implement_flow_ledger_json TEXT",
    ),
    (
        "briefs",
        "archived_at_ms",
        "ALTER TABLE briefs ADD COLUMN archived_at_ms INTEGER",
    ),
    (
        "spec_queries",
        "error",
        "ALTER TABLE spec_queries ADD COLUMN error TEXT",
    ),
    (
        "projects",
        "is_anonymous",
        "ALTER TABLE projects ADD COLUMN is_anonymous INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "agent_sessions",
        "agent_kind",
        "ALTER TABLE agent_sessions ADD COLUMN agent_kind TEXT",
    ),
    (
        "agent_sessions",
        "session_label",
        "ALTER TABLE agent_sessions ADD COLUMN session_label TEXT",
    ),
    (
        "agent_sessions",
        "tool_started_at_ms",
        "ALTER TABLE agent_sessions ADD COLUMN tool_started_at_ms INTEGER",
    ),
    (
        "attention_cards",
        "session_id",
        "ALTER TABLE attention_cards ADD COLUMN session_id TEXT",
    ),
    (
        "briefs",
        "accepted_at_ms",
        "ALTER TABLE briefs ADD COLUMN accepted_at_ms INTEGER",
    ),
    (
        "briefs",
        "accepted_mode",
        "ALTER TABLE briefs ADD COLUMN accepted_mode TEXT",
    ),
    (
        "attention_cards",
        "worktree_cleanup_targets_json",
        "ALTER TABLE attention_cards ADD COLUMN worktree_cleanup_targets_json TEXT",
    ),
];

/// How long an applied `AgentHeartbeat` ledger row is kept, in milliseconds.
///
/// Heartbeats are pure telemetry and the only event kind whose ledger row has no state-machine
/// effect to replay, so a bounded retention window is all the ledger needs; without it a long-lived
/// Worker grows `worker_event_log` without limit (`P1-3`).
pub const HEARTBEAT_LEDGER_RETENTION_MS: i64 = 60 * 60 * 1_000;

/// Lower-case hex SHA-256 of `value`.
///
/// This is the single hashing primitive for both credential domains: Web sessions persist
/// `session_id_sha256` and Worker `Node Token`s persist `token_sha256`, so neither plaintext
/// credential is ever written to disk (or to a WAL file).
pub fn sha256_hex(value: &str) -> String {
    hex(&Sha256::digest(value.as_bytes()))
}

/// Lower-case hex encoding of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Idempotent schema migration covering every M2 table.
///
/// `IF NOT EXISTS` everywhere means a Hub restart on an existing database is a no-op, and
/// [`Db::init`] can run on every boot without a migration ledger.
///
/// Two deliberate departures from a literal reading of the spec's column list:
///
/// * `workers.name` is unique only while the worker is active (a partial index), so a
///   decommissioned or reimaged workstation can be issued a fresh `Node Token` under the same name
///   while its revoked row stays in the token console.
/// * `outbox_commands.seq_id` exists because the M1 contract's `HubCommandEnvelope` carries the
///   per-worker dispatch sequence the Worker echoes back in `ack_cmd_ids`; it is nullable so
///   M2-T2's enqueue path decides when to assign it.
const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS users (
    user_id           TEXT PRIMARY KEY,
    username          TEXT NOT NULL UNIQUE,
    password_argon2id TEXT NOT NULL,
    created_at_ms     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS web_sessions (
    session_id_sha256 TEXT PRIMARY KEY,
    user_id           TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    csrf_token        TEXT NOT NULL,
    expires_at_ms     INTEGER NOT NULL,
    created_at_ms     INTEGER NOT NULL
);

-- The opportunistic sweep of expired sessions scans by expiry.
CREATE INDEX IF NOT EXISTS idx_web_sessions_expiry
    ON web_sessions (expires_at_ms);

CREATE TABLE IF NOT EXISTS workers (
    worker_id       TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    token_sha256    TEXT NOT NULL UNIQUE,
    last_seen_at_ms INTEGER,
    last_ack_seq_id INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL,
    revoked_at_ms   INTEGER
);

-- One live token per workstation name; revoked rows are exempt so a name can be re-issued.
CREATE UNIQUE INDEX IF NOT EXISTS idx_workers_active_name
    ON workers (name) WHERE revoked_at_ms IS NULL;

CREATE TABLE IF NOT EXISTS projects (
    project_id            TEXT PRIMARY KEY,
    name                  TEXT NOT NULL,
    worker_id             TEXT REFERENCES workers(worker_id),
    current_stage         TEXT NOT NULL,
    default_target_branch TEXT NOT NULL DEFAULT 'main',
    baseline_facts_json   TEXT,
    baseline_commit_sha   TEXT,
    is_anonymous          INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS briefs (
    brief_id                   TEXT PRIMARY KEY,
    project_id                 TEXT NOT NULL REFERENCES projects(project_id),
    requirement_json           TEXT NOT NULL,
    fast_track                 INTEGER NOT NULL,
    stage2_substate            TEXT NOT NULL,
    active_round               INTEGER NOT NULL,
    frozen_spec_json           TEXT,
    acceptance_bundle_json     TEXT,
    implement_flow_ledger_json TEXT,
    stage                      TEXT NOT NULL,
    archived_at_ms             INTEGER,
    accepted_at_ms             INTEGER,
    accepted_mode              TEXT
);

CREATE TABLE IF NOT EXISTS stage2_rounds (
    brief_id               TEXT NOT NULL REFERENCES briefs(brief_id) ON DELETE CASCADE,
    round                  INTEGER NOT NULL,
    head_commit_sha        TEXT,
    repo_facts_json        TEXT,
    worker_proposal_json   TEXT,
    mcp_task_id            TEXT,
    mcp_proposal_json      TEXT,
    comparison_report_json TEXT,
    grill_round            INTEGER NOT NULL DEFAULT 1,
    grill_questions_json   TEXT,
    grill_ledger_json      TEXT,
    domain_doc_draft_json  TEXT,
    chat_turns_json        TEXT,
    spec_snapshot_json     TEXT,
    PRIMARY KEY (brief_id, round)
);

CREATE TABLE IF NOT EXISTS spec_queries (
    query_id         TEXT PRIMARY KEY,
    brief_id         TEXT NOT NULL REFERENCES briefs(brief_id) ON DELETE CASCADE,
    question         TEXT NOT NULL,
    answer           TEXT NOT NULL,
    cited_files_json TEXT NOT NULL,
    answered_at_ms   INTEGER NOT NULL,
    error            TEXT
);

CREATE INDEX IF NOT EXISTS idx_spec_queries_brief
    ON spec_queries (brief_id, answered_at_ms);

CREATE TABLE IF NOT EXISTS tickets (
    ticket_id              TEXT NOT NULL,
    brief_id               TEXT NOT NULL REFERENCES briefs(brief_id) ON DELETE CASCADE,
    depends_on_json        TEXT NOT NULL,
    spec_json              TEXT NOT NULL,
    status                 TEXT NOT NULL,
    retry_count            INTEGER NOT NULL DEFAULT 0,
    verify_report_json     TEXT,
    integration_commit_sha TEXT,
    landed_at_ms           INTEGER,
    PRIMARY KEY (brief_id, ticket_id)
);

CREATE TABLE IF NOT EXISTS outbox_commands (
    cmd_id           TEXT PRIMARY KEY,
    worker_id        TEXT NOT NULL REFERENCES workers(worker_id) ON DELETE CASCADE,
    project_id       TEXT,
    seq_id           INTEGER,
    payload_json     TEXT NOT NULL,
    created_at_ms    INTEGER NOT NULL,
    dispatched_at_ms INTEGER,
    acked_at_ms      INTEGER
);

CREATE INDEX IF NOT EXISTS idx_outbox_pending
    ON outbox_commands (worker_id, acked_at_ms, created_at_ms);

-- The applied-event ledger: one row per ingested Worker event, written by the *same* transaction
-- that acknowledges the batch, so an acknowledged event can never be lost before it is applied.
-- `applied_at_ms` stays NULL until the workflow runtime has consumed the event; a NULL row is
-- replayed on the next ingest, on reconcile, and at Hub boot.
CREATE TABLE IF NOT EXISTS worker_event_log (
    worker_id      TEXT NOT NULL,
    seq_id         INTEGER NOT NULL,
    event_kind     TEXT NOT NULL,
    emitted_at_ms  INTEGER NOT NULL,
    payload_json   TEXT NOT NULL,
    ingested_at_ms INTEGER NOT NULL,
    applied_at_ms  INTEGER,
    dead_lettered_at_ms INTEGER,
    last_error     TEXT,
    PRIMARY KEY (worker_id, seq_id)
);

CREATE INDEX IF NOT EXISTS idx_worker_event_log_unapplied
    ON worker_event_log (applied_at_ms, worker_id, seq_id);

CREATE INDEX IF NOT EXISTS idx_worker_event_log_heartbeats
    ON worker_event_log (event_kind, applied_at_ms);

-- Live agent sessions, persisted so `panel-web`'s Fleet Monitor can heal after a reconnect that
-- missed the `session_ended` frame (`docs/adr/0008` §4). A row is live while `ended_at_ms` is NULL;
-- `AgentHeartbeat` upserts it and `SessionEnded` stamps the end.
CREATE TABLE IF NOT EXISTS agent_sessions (
    session_id         TEXT PRIMARY KEY,
    worker_id          TEXT NOT NULL REFERENCES workers(worker_id) ON DELETE CASCADE,
    managed            INTEGER NOT NULL,
    state              TEXT NOT NULL,
    active_tool        TEXT,
    cwd                TEXT,
    reported_at_ms     INTEGER NOT NULL,
    ended_at_ms        INTEGER,
    agent_kind         TEXT,
    session_label      TEXT,
    tool_started_at_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_agent_sessions_live
    ON agent_sessions (worker_id, ended_at_ms);

CREATE TABLE IF NOT EXISTS attention_cards (
    card_id                  TEXT PRIMARY KEY,
    project_id               TEXT NOT NULL,
    brief_id                 TEXT,
    round                    INTEGER,
    ticket_id                TEXT,
    session_id               TEXT,
    kind                     TEXT NOT NULL,
    tier                     TEXT NOT NULL,
    downstream_blocked_count INTEGER NOT NULL,
    priority_score           REAL NOT NULL,
    batch_group_id           TEXT,
    payload_json             TEXT NOT NULL,
    resolution_json          TEXT,
    status                   TEXT NOT NULL,
    created_at_ms            INTEGER NOT NULL,
    resolved_at_ms           INTEGER,
    worktree_cleanup_targets_json TEXT
);
"#;

/// One stored Web user (Domain A).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRow {
    /// Stable user identifier referenced by `web_sessions.user_id`.
    pub user_id: String,
    /// Login name.
    pub username: String,
    /// Argon2id PHC string (`$argon2id$v=19$...`).
    pub password_argon2id: String,
}

/// One stored Web session, joined with its user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// SHA-256 of the cookie-borne session token.
    pub session_id_sha256: String,
    /// Owning user.
    pub user_id: String,
    /// Login name of the owning user.
    pub username: String,
    /// Token the browser must echo in `X-CSRF-Token` on mutating requests.
    pub csrf_token: String,
    /// Absolute expiry in Unix milliseconds.
    pub expires_at_ms: i64,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
}

/// A session about to be persisted; only the hash of the session token is stored.
#[derive(Debug, Clone, Copy)]
pub struct NewSession<'a> {
    /// SHA-256 of the cookie-borne session token.
    pub session_id_sha256: &'a str,
    /// Owning user.
    pub user_id: &'a str,
    /// CSRF token handed to the browser.
    pub csrf_token: &'a str,
    /// Absolute expiry in Unix milliseconds.
    pub expires_at_ms: i64,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
}

/// One registered Worker node (Domain B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRow {
    /// Stable worker identifier.
    pub worker_id: String,
    /// Human label, e.g. `work-wsl-01`. Unique among *active* workers only.
    pub name: String,
    /// SHA-256 of the `Node Token`; the plaintext is never stored.
    pub token_sha256: String,
    /// Last authenticated request, in Unix milliseconds; `None` until the worker connects.
    pub last_seen_at_ms: Option<i64>,
    /// Highest `seq_id` the worker acknowledged.
    pub last_ack_seq_id: i64,
    /// `active` or `revoked`.
    pub status: String,
    /// Revocation timestamp in Unix milliseconds, when revoked.
    pub revoked_at_ms: Option<i64>,
}

/// One row of the Worker outbox (`outbox_commands`).
///
/// The column set is the envelope's metadata plus the directive itself: `workers`-facing
/// `HubCommandEnvelope`s are assembled from these fields by the worker gateway, so `payload_json`
/// holds the [`panel_protocol::wire::HubCommand`] and never a second copy of the envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxCommandRow {
    /// Stable command identity the Worker echoes back in `ack_cmd_ids`.
    pub cmd_id: String,
    /// The Worker the directive is addressed to.
    pub worker_id: String,
    /// The project the directive belongs to, when it is project-scoped.
    pub project_id: Option<String>,
    /// Per-Worker dispatch sequence, assigned by the insert.
    ///
    /// Optional because the column is nullable: an outbox row written by hand or by an older Hub
    /// carries no sequence, and reading one must not panic. The envelope's `seq_id` falls back to
    /// `0` for such a row (`panel_protocol::wire::HubCommandEnvelope::seq_id`).
    pub seq_id: Option<i64>,
    /// The directive itself, serialized as a `panel_protocol::wire::HubCommand`.
    pub payload_json: String,
    /// Enqueue timestamp in Unix milliseconds; the envelope's `issued_at_ms`.
    pub created_at_ms: i64,
    /// When the long poll first handed the directive out, if it did.
    pub dispatched_at_ms: Option<i64>,
    /// When the Worker acknowledged it, if it did.
    pub acked_at_ms: Option<i64>,
}

/// The outcome of one atomic `POST /api/v1/worker/events` ingestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventIngest {
    /// `workers.last_ack_seq_id` before the batch.
    pub previous_last_ack_seq_id: u64,
    /// `workers.last_ack_seq_id` after it.
    pub last_ack_seq_id: u64,
    /// The `seq_id`s this batch applied, ascending.
    pub applied_seq_ids: Vec<u64>,
    /// The `seq_id`s this batch dropped as already applied, ascending.
    pub ignored_seq_ids: Vec<u64>,
}

/// One bound repository with its Stage 1 baseline cache.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectRow {
    /// Stable project identifier.
    pub project_id: String,
    /// Human-facing project name.
    pub name: String,
    /// The Worker that owns the repository, when one is bound.
    pub worker_id: Option<String>,
    /// The macro stage the project currently sits in.
    pub current_stage: WorkflowStage,
    /// The local branch Stage 3/4 targets when no override is supplied (`ProjectSync`).
    pub default_target_branch: String,
    /// The last scanned [`RepoBaselineFacts`], when a Worker has uploaded them.
    pub baseline_facts: Option<RepoBaselineFacts>,
    /// The commit those facts were scanned at.
    pub baseline_commit_sha: Option<String>,
    /// True when this is a per-Worker `AnonymousProject` (`anon:<worker_id>`).
    pub is_anonymous: bool,
}

/// One live-or-ended agent session (`agent_sessions`), as the Fleet Monitor reads it.
///
/// The Hub persists what `panel-worker` heartbeats rather than keeping it in memory, so a console
/// that reconnects after missing a `session_ended` frame still sees the truth
/// (`docs/adr/0008` §4). A row is live while [`AgentSessionRow::ended_at_ms`] is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionRow {
    /// The session identifier the Worker stamped on the process (`PANEL_SESSION_ID`).
    pub session_id: String,
    /// The Worker that reported it.
    pub worker_id: String,
    /// True for a session `panel-worker` spawned, false for a manual terminal run.
    pub managed: bool,
    /// The run state the last heartbeat reported.
    pub state: AgentRunState,
    /// The tool the agent was inside, when it was inside one.
    pub active_tool: Option<String>,
    /// The `<REPO_ROOT>`-normalized working directory, when the Worker knows it.
    pub cwd: Option<String>,
    /// When the last heartbeat was observed, in Unix milliseconds.
    pub reported_at_ms: i64,
    /// When the session ended, in Unix milliseconds; `None` while it is live.
    pub ended_at_ms: Option<i64>,
    /// Unmanaged runtime (`pi`, `opencode`, `antigravity`), when known.
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized human-readable session label, when known.
    pub session_label: Option<String>,
    /// Active tool start timestamp in Unix milliseconds, when known.
    pub tool_started_at_ms: Option<i64>,
}

/// One heartbeat to record; [`Db::upsert_agent_session`] takes this shape.
#[derive(Debug, Clone, Copy)]
pub struct AgentSessionUpsert<'a> {
    /// The session that reported.
    pub session_id: &'a str,
    /// The Worker that reported it.
    pub worker_id: &'a str,
    /// True for a managed session.
    pub managed: bool,
    /// The run state it reported.
    pub state: AgentRunState,
    /// The tool it is inside, when it is inside one.
    pub active_tool: Option<&'a str>,
    /// Its `<REPO_ROOT>`-normalized working directory, when the Worker knows it.
    pub cwd: Option<&'a str>,
    /// Observation timestamp in Unix milliseconds.
    pub reported_at_ms: i64,
    /// Unmanaged runtime (`pi`, `opencode`, `antigravity`), when known.
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized human-readable session label, when known.
    pub session_label: Option<&'a str>,
    /// Active tool start timestamp in Unix milliseconds, when known.
    pub tool_started_at_ms: Option<i64>,
}

/// One frozen `RequirementBrief` plus where its Stage 2 round stands.
#[derive(Debug, Clone, PartialEq)]
pub struct BriefRow {
    /// The frozen requirement this row tracks.
    pub brief_id: String,
    /// Owning project.
    pub project_id: String,
    /// The frozen Stage 1 output itself.
    pub requirement: RequirementBrief,
    /// Whether Stage 2 skips the blind external proposal.
    pub fast_track: bool,
    /// The Stage 2 sub-state the brief is in.
    pub stage2_substate: Stage2SubState,
    /// The 1-based Stage 2 round in flight.
    pub active_round: u32,
    /// The macro `WorkflowStage` this brief owns (`briefs.stage`, `docs/adr/0011-…`).
    pub stage: WorkflowStage,
    /// When this brief was soft-archived, in Unix milliseconds (`None` while active/visible).
    pub archived_at_ms: Option<i64>,
    /// When Stage 4 `AcceptanceFinalized` completed, in Unix milliseconds (`None` while unaccepted).
    pub accepted_at_ms: Option<i64>,
    /// Stage 4 finalization mode (`local_merge` or `tag_archive`), when accepted.
    pub accepted_mode: Option<FinalizeAcceptanceMode>,
}

/// Persisted verbatim cleanup targets for a [`AttentionKind::WorktreeCleanupFailed`] card.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorktreeCleanupTargets {
    /// Sanitized residual paths to pass verbatim to `HubCommand::RetryWorktreeCleanup`.
    #[serde(default)]
    pub target_paths: Vec<String>,
    /// Residual managed/subagent branches to pass verbatim to `HubCommand::RetryWorktreeCleanup`.
    #[serde(default)]
    pub target_branches: Vec<String>,
}

/// One `(brief_id, round)` Stage 2 round and the artifacts it has produced so far.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stage2RoundRow {
    /// The requirement the round belongs to.
    pub brief_id: String,
    /// The 1-based round number.
    pub round: u32,
    /// Commit the read-only snapshot worktree was detached at.
    pub head_commit_sha: Option<String>,
    /// Stage 2.1 output: the sanitized facts sent to `solution-mcp`.
    pub repo_facts: Option<SanitizedRepoFacts>,
    /// Stage 2.1 output: the Worker's own proposal.
    pub worker_proposal: Option<ProposalBody>,
    /// The `solution-mcp` job solving this round, when one was submitted.
    pub mcp_task_id: Option<String>,
    /// The blind external proposal, once the job succeeded.
    pub mcp_proposal: Option<ProposalBody>,
    /// The validated decision package, once Stage 2.3 finished.
    pub comparison_report: Option<ComparisonReport>,
    /// 1-based `/grill-with-docs` Q&A round within `round`.
    pub grill_round: u32,
    /// Active `/grill-with-docs` questions waiting for the Commander, when in `WaitGrillAnswer`.
    pub grill_questions: Vec<OpenQuestion>,
    /// Accumulated exposed files, Q&A history, and notes across grill rounds.
    pub grill_ledger: Option<Stage2GrillLedger>,
    /// Optional `/grill-with-docs` domain doc updates (`GLOSSARY.md` + `docs/adr/`).
    pub domain_doc_draft: Option<DomainDocDraft>,
    /// Chronological Stage 2 persistent `/grill-with-docs` conversation turns (`ADR-0020`).
    pub chat_turns: Vec<Stage2ChatTurn>,
    /// Read-only Stage 2 wrap-up snapshot (`spec.md`, `issues/*.md`, domain doc diff).
    pub spec_snapshot: Option<Stage2SpecSnapshot>,
}

/// Who recorded one round's Stage 2.1 artifacts; the verdict of
/// [`Db::claim_stage2_explore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExploreClaim {
    /// This call recorded the round's facts and the Worker's proposal.
    Claimed,
    /// The round already carried them: the event was a re-delivery.
    Replayed,
    /// Another driver moved the brief out of `WorkerExploring` first.
    LostRace,
}

/// One Stage 3 ticket row (`tickets`): the frozen spec plus where it stands.
#[derive(Debug, Clone, PartialEq)]
pub struct TicketRow {
    /// Owning requirement.
    pub brief_id: String,
    /// Ticket identifier inherited from the `TicketDAGDraft`.
    pub ticket_id: String,
    /// Ticket identifiers this ticket waits on.
    pub depends_on: Vec<String>,
    /// The instantiated, frozen work item.
    pub spec: TicketSpec,
    /// Lifecycle state the scheduler last recorded.
    pub status: TicketStatus,
    /// How many Phase A/B self-repair rounds the ticket spent.
    pub retry_count: u32,
    /// Verification evidence the Worker reported for the last phase it ran.
    pub verify_report: Option<VerifyReport>,
    /// Commit the ticket landed as on `panel/<brief_id>/integration`.
    pub integration_commit_sha: Option<String>,
    /// When this ticket landed (`Succeeded`), in Unix milliseconds.
    ///
    /// Stamped by [`Db::transition_ticket`] on the `-> Succeeded` edge and never overwritten, so
    /// "the integration head" is the ticket that landed *latest* in time rather than the last one the
    /// DAG happened to declare — a diamond lands in whatever order its tickets finish.
    pub landed_at_ms: Option<i64>,
}

/// One Stage 2 approval to apply as a single transaction by [`Db::freeze_stage2_spec`].
#[derive(Debug)]
pub struct Stage2Freeze<'a> {
    /// The requirement being frozen.
    pub brief_id: &'a str,
    /// The project whose stage advances to `Implement`.
    pub project_id: &'a str,
    /// The Stage 2 round the approval belongs to; a stale round loses the compare-and-set.
    pub round: u32,
    /// The accepted (optionally Commander-adjusted) ticket graph, stored as the frozen spec.
    pub draft: &'a TicketDAGDraft,
    /// The instantiated tickets. Every one starts [`TicketStatus::Pending`]; the scheduler's
    /// topological step ([`Db::mark_tickets_ready`]) is what readies the roots, so a frozen graph has
    /// exactly one path from "recorded" to "dispatchable".
    pub tickets: &'a [TicketSpec],
    /// The Commander's approval, recorded on the card in the same transaction.
    pub resolution: &'a AttentionResolution,
    /// Timestamp stamped on the resolved card.
    pub resolved_at_ms: i64,
}

/// One Stage 3 ticket status change, applied as a compare-and-set by
/// [`Db::transition_ticket`].
#[derive(Debug)]
pub struct TicketTransition<'a> {
    /// Owning requirement.
    pub brief_id: &'a str,
    /// The ticket that moved.
    pub ticket_id: &'a str,
    /// The status the row must still hold; anything else means the event was a replay.
    pub expected: TicketStatus,
    /// The status to record.
    pub next: TicketStatus,
    /// Verification evidence to keep, when the transition ran a phase.
    pub verify_report: Option<&'a VerifyReport>,
    /// The integration commit this ticket landed as, when Phase B advanced the pointer.
    pub integration_commit_sha: Option<&'a str>,
    /// The Worker's Phase A/B repair count, when the report is a repair edge.
    ///
    /// `None` leaves `tickets.retry_count` untouched, so the count only ever advances on the one
    /// report that actually spent a repair (`TicketStatusChangedEvent::repair_count`).
    pub retry_count: Option<u32>,
}

impl<'a> TicketTransition<'a> {
    /// The `Blocked → Running` edge an answered escalation resumes `row` with.
    ///
    /// The Hub's own edge, and the only one it writes without a Worker report behind it: the
    /// session that asked is inside `/ipc/v1/human/ask` and simply continues, or it is already gone
    /// and a re-dispatched session takes over. It carries no evidence, so every optional column is
    /// left alone — in particular `retry_count`, which only a repair report may advance.
    pub fn resume(row: &'a TicketRow) -> Self {
        Self {
            brief_id: &row.brief_id,
            ticket_id: &row.ticket_id,
            expected: TicketStatus::Blocked,
            next: TicketStatus::Running,
            verify_report: None,
            integration_commit_sha: None,
            retry_count: None,
        }
    }
}

/// One ticket an answered `AttentionCard` resumed, named so the pair cannot be swapped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumedTicket {
    /// The requirement the ticket belongs to.
    pub brief_id: String,
    /// The ticket that moved `Blocked → Running`.
    pub ticket_id: String,
}

/// One Stage 4 acceptance to apply as a single transaction by [`Db::enter_accept_stage`].
#[derive(Debug)]
pub struct EnterAcceptStage<'a> {
    /// The project whose stage advances to `Accept`.
    pub project_id: &'a str,
    /// The requirement being accepted.
    pub brief_id: &'a str,
    /// The stage the project must still be in.
    pub expected: WorkflowStage,
    /// The stage to record.
    pub next: WorkflowStage,
    /// The sanitized sign-off package the Worker uploaded.
    pub bundle: &'a AcceptanceBundle,
    /// The `Stage4SignOff` card the acceptance opens.
    pub card: &'a AttentionCard,
}

/// One Stage 2.1 upload to claim.
#[derive(Debug)]
pub struct Stage2ExploreClaim<'a> {
    /// The requirement the upload belongs to.
    pub brief_id: &'a str,
    /// The 1-based round being explored.
    pub round: u32,
    /// Whether the round skips the blind external proposal.
    ///
    /// A fast-track round stays in `WorkerExploring` after the claim (the transition matrix has no
    /// `WorkerExploring -> WorkerComparing` edge); a standard round advances to `McpSolving`.
    pub fast_track: bool,
    /// The sanitized facts Stage 2.2 would send to `solution-mcp`.
    pub repo_facts: &'a SanitizedRepoFacts,
    /// The Worker's own proposal.
    pub worker_proposal: &'a ProposalBody,
    /// Optional accumulated grill ledger (e.g. exposed files from this exploration).
    pub grill_ledger: Option<&'a Stage2GrillLedger>,
    /// Optional domain doc draft produced during Stage 2 exploration.
    pub domain_doc_draft: Option<&'a DomainDocDraft>,
}

/// Stage 2.1 artifacts carried into the next round by `Refine MCP Solution`.
#[derive(Debug)]
pub struct CarriedStage2Explore<'a> {
    /// The sanitized facts of the round being refined.
    pub repo_facts: &'a SanitizedRepoFacts,
    /// The Worker's own proposal of the round being refined.
    pub worker_proposal: &'a ProposalBody,
    /// Optional grill ledger accumulated prior to refinement.
    pub grill_ledger: Option<&'a Stage2GrillLedger>,
    /// Optional domain doc draft produced during Stage 2.1 exploration.
    pub domain_doc_draft: Option<&'a DomainDocDraft>,
}

/// One `round + 1` advance, applied as a single transaction by [`Db::advance_stage2_round`].
#[derive(Debug)]
pub struct Stage2RoundAdvance<'a> {
    /// The requirement whose round advances.
    pub brief_id: &'a str,
    /// The round the decision belongs to.
    pub from_round: u32,
    /// The sub-state the brief must still be in; anything else means another driver won.
    pub expected: Stage2SubState,
    /// The sub-state the new round starts in.
    pub next: Stage2SubState,
    /// The new active round, `from_round + 1`.
    pub next_round: u32,
    /// Commit the new round's read-only snapshot worktree detaches at.
    pub head_commit_sha: &'a str,
    /// Stage 2.1 artifacts the new round inherits, for a refinement that keeps the Worker's side.
    pub carried: Option<CarriedStage2Explore<'a>>,
    /// Optional resolution of the gate card that triggered this round advance.
    pub resolution: Option<&'a AttentionResolution>,
    /// Timestamp stamped on the cards the advance supersedes.
    pub resolved_at_ms: i64,
}

/// One Stage 2 write: a sub-state change plus the artifacts and card it carries.
///
/// Private to this module so every transition the Hub performs goes through a named method
/// ([`Db::begin_stage2_comparison`], [`Db::complete_stage2_comparison`],
/// [`Db::begin_stage2_degradation`], [`Db::resolve_stage2_decision`]) that states which
/// `(expected, next)` pair it means.
struct Stage2Write<'a> {
    /// The requirement being advanced.
    brief_id: &'a str,
    /// The round being advanced.
    round: u32,
    /// The sub-state the brief must still be in.
    expected: Stage2SubState,
    /// The sub-state to enter.
    next: Stage2SubState,
    /// The blind external proposal to record, when this write finishes Stage 2.2.
    mcp_proposal: Option<&'a ProposalBody>,
    /// The validated decision package to record, when this write finishes Stage 2.3.
    comparison_report: Option<&'a ComparisonReport>,
    /// The card this write opens.
    open_card: Option<&'a AttentionCard>,
    /// The Commander's card this write closes.
    resolve: Option<&'a AttentionResolution>,
    /// Timestamp stamped on the resolved card.
    resolved_at_ms: i64,
}

/// Handle to the Hub's SQLite database.
#[derive(Debug, Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    /// Open (or create) the database at `path` with the Hub's WAL pragmas applied to every
    /// pooled connection.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path.as_ref())
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;
        Ok(Self { pool })
    }

    /// Create every core table if it does not exist, and add any column an older file is missing.
    ///
    /// Safe to call on every boot: the schema is `IF NOT EXISTS` and each entry of [`MIGRATIONS`] is
    /// applied only when the column is absent.
    ///
    /// The migrations run **before** [`SCHEMA_SQL`], not after: on an existing file the tables are
    /// already there, so the columns are added first and anything the schema goes on to create — an
    /// index over a migrated column, for instance — finds the column it names. On a fresh file no
    /// table exists yet, so every migration is a no-op and `SCHEMA_SQL` creates each table complete.
    pub async fn init(&self) -> Result<()> {
        for (table, column, ddl) in MIGRATIONS {
            self.ensure_column(table, column, ddl).await?;
        }
        let mut tx = self.pool.begin().await?;
        sqlx::raw_sql(SCHEMA_SQL).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Apply `ddl` unless `table` already carries `column`.
    ///
    /// A table that does not exist yet is skipped: [`SCHEMA_SQL`] is about to create it with every
    /// column already in place, and `ALTER TABLE` on a missing table would fail.
    async fn ensure_column(&self, table: &str, column: &str, ddl: &str) -> Result<()> {
        let exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&self.pool)
        .await?;
        if exists == 0 {
            return Ok(());
        }
        let present: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
                .bind(table)
                .bind(column)
                .fetch_one(&self.pool)
                .await?;
        if present == 0 {
            sqlx::raw_sql(ddl).execute(&self.pool).await?;
        }
        Ok(())
    }

    /// The effective journal mode of the live connection (`wal` in production and tests).
    pub async fn journal_mode(&self) -> Result<String> {
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode;")
            .fetch_one(&self.pool)
            .await?;
        Ok(mode.to_lowercase())
    }

    /// The effective `synchronous` level; `1` is `NORMAL`.
    pub async fn synchronous(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("PRAGMA synchronous;")
            .fetch_one(&self.pool)
            .await?)
    }

    /// The effective `foreign_keys` flag; `1` means enforcement is on.
    pub async fn foreign_keys(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("PRAGMA foreign_keys;")
            .fetch_one(&self.pool)
            .await?)
    }

    /// Every user table currently in the database.
    pub async fn table_names(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    // -- Domain A: users and web sessions -----------------------------------

    /// Insert a Web user and return its generated `user_id`.
    pub async fn create_user(
        &self,
        username: &str,
        password_argon2id: &str,
        now_ms: i64,
    ) -> Result<String> {
        let user_id = format!("user_{}", random_hex(8));
        sqlx::query(
            "INSERT INTO users (user_id, username, password_argon2id, created_at_ms) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&user_id)
        .bind(username)
        .bind(password_argon2id)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        Ok(user_id)
    }

    /// Return the existing user with `username`, creating it when absent.
    ///
    /// Used by [`crate::bootstrap_admin_user`] so restarting the Hub never rewrites a password.
    pub async fn ensure_user(
        &self,
        username: &str,
        password_argon2id: &str,
        now_ms: i64,
    ) -> Result<String> {
        if let Some(user) = self.user_by_username(username).await? {
            return Ok(user.user_id);
        }
        self.create_user(username, password_argon2id, now_ms).await
    }

    /// Look up a user by login name.
    pub async fn user_by_username(&self, username: &str) -> Result<Option<UserRow>> {
        let row = sqlx::query(
            "SELECT user_id, username, password_argon2id FROM users WHERE username = ?",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| UserRow {
            user_id: row.get("user_id"),
            username: row.get("username"),
            password_argon2id: row.get("password_argon2id"),
        }))
    }

    /// Persist a Web session keyed by the SHA-256 of its cookie token.
    pub async fn insert_session(&self, session: NewSession<'_>) -> Result<()> {
        sqlx::query(
            "INSERT INTO web_sessions \
             (session_id_sha256, user_id, csrf_token, expires_at_ms, created_at_ms) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(session.session_id_sha256)
        .bind(session.user_id)
        .bind(session.csrf_token)
        .bind(session.expires_at_ms)
        .bind(session.created_at_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Load a session by token hash, ignoring sessions that expired before `now_ms`.
    pub async fn session_by_hash(
        &self,
        session_id_sha256: &str,
        now_ms: i64,
    ) -> Result<Option<SessionRow>> {
        let row = sqlx::query(
            "SELECT s.session_id_sha256, s.user_id, u.username, s.csrf_token, \
                    s.expires_at_ms, s.created_at_ms \
             FROM web_sessions s JOIN users u ON u.user_id = s.user_id \
             WHERE s.session_id_sha256 = ? AND s.expires_at_ms > ?",
        )
        .bind(session_id_sha256)
        .bind(now_ms)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| SessionRow {
            session_id_sha256: row.get("session_id_sha256"),
            user_id: row.get("user_id"),
            username: row.get("username"),
            csrf_token: row.get("csrf_token"),
            expires_at_ms: row.get("expires_at_ms"),
            created_at_ms: row.get("created_at_ms"),
        }))
    }

    /// Delete every session that expired before `now_ms`; returns how many rows went.
    ///
    /// `web_sessions` is keyed by the SHA-256 of a cookie token the browser discards, so nothing else
    /// would ever remove an expired row: the table would grow for the lifetime of the deployment.
    /// Login calls this opportunistically, which is the one moment sessions are created.
    pub async fn prune_expired_sessions(&self, now_ms: i64) -> Result<u64> {
        let result = sqlx::query("DELETE FROM web_sessions WHERE expires_at_ms <= ?")
            .bind(now_ms)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// How many session rows the table holds, expired ones included (liveness check, diagnostics).
    pub async fn session_count(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT COUNT(*) FROM web_sessions")
            .fetch_one(&self.pool)
            .await?)
    }

    /// Delete a session; returns whether a row was removed (logout is idempotent).
    pub async fn delete_session(&self, session_id_sha256: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM web_sessions WHERE session_id_sha256 = ?")
            .bind(session_id_sha256)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    // -- Domain B: worker nodes ---------------------------------------------

    /// Register a Worker node with the SHA-256 of its `Node Token`.
    ///
    /// `last_seen_at_ms` starts `NULL`: liveness is only ever set by an authenticated request, so
    /// the token console can tell a freshly issued token from a connected workstation.
    pub async fn insert_worker(&self, name: &str, token_sha256: &str) -> Result<String> {
        let worker_id = format!("worker_{}", random_hex(8));
        sqlx::query(
            "INSERT INTO workers \
             (worker_id, name, token_sha256, last_seen_at_ms, last_ack_seq_id, status, revoked_at_ms) \
             VALUES (?, ?, ?, NULL, 0, 'active', NULL)",
        )
        .bind(&worker_id)
        .bind(name)
        .bind(token_sha256)
        .execute(&self.pool)
        .await?;
        Ok(worker_id)
    }

    /// Every registered Worker, revoked ones included, for the token console.
    pub async fn workers(&self) -> Result<Vec<WorkerRow>> {
        let rows = sqlx::query(
            "SELECT worker_id, name, token_sha256, last_seen_at_ms, last_ack_seq_id, \
                    status, revoked_at_ms \
             FROM workers ORDER BY name ASC, revoked_at_ms IS NOT NULL ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(worker_from_row).collect())
    }

    /// Look up one Worker by identifier.
    pub async fn worker_by_id(&self, worker_id: &str) -> Result<Option<WorkerRow>> {
        let row = sqlx::query(
            "SELECT worker_id, name, token_sha256, last_seen_at_ms, last_ack_seq_id, \
                    status, revoked_at_ms \
             FROM workers WHERE worker_id = ?",
        )
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(worker_from_row))
    }

    /// The live (non-revoked) Worker currently holding `name`.
    pub async fn active_worker_by_name(&self, name: &str) -> Result<Option<WorkerRow>> {
        let row = sqlx::query(
            "SELECT worker_id, name, token_sha256, last_seen_at_ms, last_ack_seq_id, \
                    status, revoked_at_ms \
             FROM workers WHERE name = ? AND revoked_at_ms IS NULL",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(worker_from_row))
    }

    /// Authenticate a `Node Token` by its SHA-256 digest against non-revoked workers.
    pub async fn active_worker_by_token_sha256(
        &self,
        token_sha256: &str,
    ) -> Result<Option<WorkerRow>> {
        let row = sqlx::query(
            "SELECT worker_id, name, token_sha256, last_seen_at_ms, last_ack_seq_id, \
                    status, revoked_at_ms \
             FROM workers WHERE token_sha256 = ? AND revoked_at_ms IS NULL",
        )
        .bind(token_sha256)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(worker_from_row))
    }

    /// Record an authenticated request from a Worker.
    pub async fn touch_worker(&self, worker_id: &str, now_ms: i64) -> Result<()> {
        sqlx::query("UPDATE workers SET last_seen_at_ms = ? WHERE worker_id = ?")
            .bind(now_ms)
            .bind(worker_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Revoke a Worker's token; returns whether this call performed the revocation.
    pub async fn revoke_worker(&self, worker_id: &str, now_ms: i64) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE workers SET revoked_at_ms = ?, status = 'revoked' \
             WHERE worker_id = ? AND revoked_at_ms IS NULL",
        )
        .bind(now_ms)
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // -- Domain B: the Worker outbox and event ledger -----------------------

    /// Append one directive to `worker_id`'s persistent outbox and return the stored row.
    ///
    /// The per-Worker `seq_id` is allocated by the same transaction as the insert
    /// (`COALESCE(MAX(seq_id), 0) + 1`), so two concurrent enqueues can never share a dispatch
    /// sequence. The first statement of the transaction is a no-op `UPDATE` on the Worker row,
    /// which takes SQLite's write lock up front: a `DEFERRED` read-then-write would otherwise be
    /// able to fail with `SQLITE_BUSY_SNAPSHOT` under the gateway's concurrent polls.
    pub async fn enqueue_outbox_command(
        &self,
        cmd_id: &str,
        worker_id: &str,
        project_id: Option<&str>,
        payload_json: &str,
        created_at_ms: i64,
    ) -> Result<OutboxCommandRow> {
        let mut tx = self.pool.begin().await?;
        begin_write(&mut tx, worker_id).await?;
        let seq_id: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq_id), 0) + 1 FROM outbox_commands WHERE worker_id = ?",
        )
        .bind(worker_id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO outbox_commands \
             (cmd_id, worker_id, project_id, seq_id, payload_json, created_at_ms, \
              dispatched_at_ms, acked_at_ms) \
             VALUES (?, ?, ?, ?, ?, ?, NULL, NULL)",
        )
        .bind(cmd_id)
        .bind(worker_id)
        .bind(project_id)
        .bind(seq_id)
        .bind(payload_json)
        .bind(created_at_ms)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(OutboxCommandRow {
            cmd_id: cmd_id.to_string(),
            worker_id: worker_id.to_string(),
            project_id: project_id.map(str::to_string),
            seq_id: Some(seq_id),
            payload_json: payload_json.to_string(),
            created_at_ms,
            dispatched_at_ms: None,
            acked_at_ms: None,
        })
    }

    /// Every directive `worker_id` has not acknowledged yet, in dispatch order.
    ///
    /// This is the *outbox* answer, not the *delivery* answer: it deliberately includes commands
    /// already in flight, because reconcile has to resolve them (keep waiting, or requeue). The
    /// long poll calls [`Self::claim_deliverable_outbox_commands`] instead.
    pub async fn unacked_outbox_commands(&self, worker_id: &str) -> Result<Vec<OutboxCommandRow>> {
        let rows = sqlx::query(
            "SELECT cmd_id, worker_id, project_id, seq_id, payload_json, created_at_ms, \
                    dispatched_at_ms, acked_at_ms \
             FROM outbox_commands WHERE worker_id = ? AND acked_at_ms IS NULL \
             ORDER BY COALESCE(seq_id, 0) ASC, created_at_ms ASC",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(outbox_from_row).collect())
    }

    /// Claim every directive `worker_id` may be handed out now, and make them in flight.
    ///
    /// The predicate is the whole P0-5 fix: only `dispatched_at_ms IS NULL AND acked_at_ms IS NULL`
    /// is *pending*. A command the poll already returned is in flight and stays out of this result
    /// until either the Worker acks it or reconcile hands it back through
    /// [`Self::requeue_outbox_command`]. Without that, a long poll re-delivered a Stage 2 dispatch on
    /// every round trip and the real daemon started the same read-only snapshot twice.
    ///
    /// The read and the `dispatched_at_ms` stamp are one transaction that first takes the write
    /// lock, so two concurrent polls of the same Worker cannot both claim the same row. That
    /// transaction is only opened when there is something to claim: an idle long poll — the common
    /// case, once per Worker per 25 s — is answered by a read-only probe, because taking SQLite's
    /// single write lock to report "nothing to do" is the contention this module avoids elsewhere
    /// (`auth::WORKER_LIVENESS_THROTTLE_MS` is the same trade for the same reason). The probe is a
    /// hint, never the decision: the claiming transaction re-checks the predicate under the write
    /// lock, which is what keeps the claim exactly-once.
    pub async fn claim_deliverable_outbox_commands(
        &self,
        worker_id: &str,
        now_ms: i64,
    ) -> Result<Vec<OutboxCommandRow>> {
        if !self.has_deliverable_outbox_command(worker_id).await? {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await?;
        begin_write(&mut tx, worker_id).await?;
        let rows = sqlx::query(
            "SELECT cmd_id, worker_id, project_id, seq_id, payload_json, created_at_ms, \
                    dispatched_at_ms, acked_at_ms \
             FROM outbox_commands \
             WHERE worker_id = ? AND dispatched_at_ms IS NULL AND acked_at_ms IS NULL \
             ORDER BY COALESCE(seq_id, 0) ASC, created_at_ms ASC",
        )
        .bind(worker_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut claimed: Vec<OutboxCommandRow> = rows.iter().map(outbox_from_row).collect();
        if !claimed.is_empty() {
            sqlx::query(
                "UPDATE outbox_commands SET dispatched_at_ms = ? \
                 WHERE worker_id = ? AND dispatched_at_ms IS NULL AND acked_at_ms IS NULL",
            )
            .bind(now_ms)
            .bind(worker_id)
            .execute(&mut *tx)
            .await?;
            for row in &mut claimed {
                row.dispatched_at_ms = Some(now_ms);
            }
        }
        tx.commit().await?;
        Ok(claimed)
    }

    /// Whether `worker_id` has at least one pending directive.
    ///
    /// Read-only by construction: it never opens a write transaction, so the idle long poll costs a
    /// WAL read instead of the database's single write lock.
    async fn has_deliverable_outbox_command(&self, worker_id: &str) -> Result<bool> {
        let pending: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM outbox_commands \
             WHERE worker_id = ? AND dispatched_at_ms IS NULL AND acked_at_ms IS NULL LIMIT 1",
        )
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(pending.is_some())
    }

    /// Retire `cmd_ids` from `worker_id`'s outbox as acknowledged at `now_ms`.
    pub async fn ack_outbox_commands(
        &self,
        worker_id: &str,
        cmd_ids: &[String],
        now_ms: i64,
    ) -> Result<()> {
        if cmd_ids.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for cmd_id in cmd_ids {
            sqlx::query(
                "UPDATE outbox_commands SET acked_at_ms = COALESCE(acked_at_ms, ?) \
                 WHERE worker_id = ? AND cmd_id = ?",
            )
            .bind(now_ms)
            .bind(worker_id)
            .bind(cmd_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Hand a command back to the poll queue: it is still unacknowledged, but no longer in flight.
    ///
    /// Used by reconcile for a command whose session the Worker lost. Returns whether the row
    /// existed and was still unacknowledged.
    pub async fn requeue_outbox_command(&self, cmd_id: &str) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE outbox_commands SET dispatched_at_ms = NULL \
             WHERE cmd_id = ? AND acked_at_ms IS NULL",
        )
        .bind(cmd_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Ingest one Worker batch as a single transaction: retire `ack_cmd_ids`, durably record every
    /// newly applied event in `worker_event_log`, then advance `workers.last_ack_seq_id`.
    ///
    /// The batch's envelopes are sorted here so "applied in order" is a property of this function
    /// rather than of the caller. The deduplication read (`last_ack_seq_id`), the ledger insert and
    /// the sequence advance all happen inside the write transaction, so two concurrent retries of
    /// the same batch cannot both apply it — and, because the ledger row commits with the ack, an
    /// acknowledged event is never lost between ingestion and application.
    pub async fn ingest_event_batch(
        &self,
        worker_id: &str,
        ack_cmd_ids: &[String],
        events: &[WorkerEventEnvelope],
        now_ms: i64,
    ) -> Result<EventIngest> {
        let mut tx = self.pool.begin().await?;
        begin_write(&mut tx, worker_id).await?;

        for cmd_id in ack_cmd_ids {
            sqlx::query(
                "UPDATE outbox_commands SET acked_at_ms = COALESCE(acked_at_ms, ?) \
                 WHERE worker_id = ? AND cmd_id = ?",
            )
            .bind(now_ms)
            .bind(worker_id)
            .bind(cmd_id)
            .execute(&mut *tx)
            .await?;
        }

        let previous: i64 =
            sqlx::query_scalar("SELECT last_ack_seq_id FROM workers WHERE worker_id = ?")
                .bind(worker_id)
                .fetch_one(&mut *tx)
                .await?;
        let previous_last_ack_seq_id = previous.max(0) as u64;

        let mut applied_seq_ids = Vec::new();
        let mut ignored_seq_ids = Vec::new();
        let mut last_ack_seq_id = previous_last_ack_seq_id;
        for envelope in sorted_events(events) {
            if envelope.seq_id > last_ack_seq_id {
                let payload_json =
                    serde_json::to_string(&envelope.event).map_err(|source| DbError::Json {
                        column: "worker_event_log.payload_json",
                        source,
                    })?;
                insert_worker_event_tx(&mut tx, worker_id, envelope, &payload_json, now_ms).await?;
                applied_seq_ids.push(envelope.seq_id);
                last_ack_seq_id = envelope.seq_id;
            } else {
                ignored_seq_ids.push(envelope.seq_id);
            }
        }

        if last_ack_seq_id > previous_last_ack_seq_id {
            sqlx::query("UPDATE workers SET last_ack_seq_id = ? WHERE worker_id = ?")
                .bind(last_ack_seq_id as i64)
                .bind(worker_id)
                .execute(&mut *tx)
                .await?;
        }
        // Telemetry housekeeping rides along with the batch it belongs to, so the ledger stays
        // bounded without a timer of its own.
        prune_applied_heartbeats_tx(&mut tx, now_ms).await?;
        tx.commit().await?;

        Ok(EventIngest {
            previous_last_ack_seq_id,
            last_ack_seq_id,
            applied_seq_ids,
            ignored_seq_ids,
        })
    }

    /// Every ingested event the workflow runtime has not applied yet, in dispatch order.
    ///
    /// `worker_id` filters to one Worker; `None` answers for the whole Hub, which is what a boot
    /// replay needs. Rows only disappear from this result through
    /// [`Self::mark_worker_events_applied`] or [`Self::dead_letter_worker_event`], so a Hub that dies
    /// between ingestion and application replays exactly the events it owed — and a permanently
    /// unappliable one leaves the replay set the moment it is dead-lettered instead of blocking it
    /// for ever.
    pub async fn pending_worker_events(
        &self,
        worker_id: Option<&str>,
    ) -> Result<Vec<WorkerEventEnvelope>> {
        let rows = match worker_id {
            Some(worker_id) => {
                sqlx::query(
                    "SELECT worker_id, seq_id, emitted_at_ms, payload_json \
                     FROM worker_event_log \
                     WHERE applied_at_ms IS NULL AND dead_lettered_at_ms IS NULL AND worker_id = ? \
                     ORDER BY worker_id ASC, seq_id ASC",
                )
                .bind(worker_id)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT worker_id, seq_id, emitted_at_ms, payload_json \
                     FROM worker_event_log \
                     WHERE applied_at_ms IS NULL AND dead_lettered_at_ms IS NULL \
                     ORDER BY worker_id ASC, seq_id ASC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(worker_event_from_row).collect()
    }

    /// Record that the workflow runtime consumed `seq_ids` of `worker_id`.
    ///
    /// Returns how many rows this call closed. The ledger is the only place the Hub records that
    /// an event's state-machine effect landed, so `applied_at_ms` must be written *after* the effect
    /// committed — never before.
    pub async fn mark_worker_events_applied(
        &self,
        worker_id: &str,
        seq_ids: &[u64],
        now_ms: i64,
    ) -> Result<u64> {
        let mut applied = 0;
        let mut tx = self.pool.begin().await?;
        for seq_id in seq_ids {
            let result = sqlx::query(
                "UPDATE worker_event_log SET applied_at_ms = COALESCE(applied_at_ms, ?) \
                 WHERE worker_id = ? AND seq_id = ?",
            )
            .bind(now_ms)
            .bind(worker_id)
            .bind(*seq_id as i64)
            .execute(&mut *tx)
            .await?;
            applied += result.rows_affected();
        }
        tx.commit().await?;
        Ok(applied)
    }

    /// Give up on one ingested event: record why, and never replay it again.
    ///
    /// Dead-lettering is for *permanent* failures — a `Stage 4` bundle that does not cover the
    /// brief's tickets, an event naming a brief or project the Hub does not have, an edge the ticket
    /// has already left. Retrying those forever kept the ledger row in every replay, so every later
    /// event of that Worker was applied behind a poison entry and Stage 4 never opened.
    ///
    /// Returns whether this call dead-lettered the row: a second attempt is a no-op, and the first
    /// diagnostic is the one kept.
    pub async fn dead_letter_worker_event(
        &self,
        worker_id: &str,
        seq_id: u64,
        error: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE worker_event_log \
             SET dead_lettered_at_ms = COALESCE(dead_lettered_at_ms, ?), last_error = ? \
             WHERE worker_id = ? AND seq_id = ? \
               AND applied_at_ms IS NULL AND dead_lettered_at_ms IS NULL",
        )
        .bind(crate::now_ms())
        .bind(error)
        .bind(worker_id)
        .bind(seq_id as i64)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Drop the applied `AgentHeartbeat` ledger rows that fell out of the retention window.
    ///
    /// A heartbeat carries no state-machine effect to replay, so once it is applied its ledger row is
    /// only history — and a Worker heartbeating every few seconds would grow `worker_event_log` for
    /// ever. [`Self::ingest_event_batch`] runs this on every batch, so the bound holds without a
    /// background job. Returns how many rows were pruned.
    pub async fn prune_applied_heartbeats(&self, now_ms: i64) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let pruned = prune_applied_heartbeats_tx(&mut tx, now_ms).await?;
        tx.commit().await?;
        Ok(pruned)
    }

    /// How many ingested events of `worker_id` are still waiting for their state-machine effect.
    ///
    /// A dead-lettered row is not waiting: it was applied as far as it ever will be.
    pub async fn unapplied_worker_event_count(&self, worker_id: &str) -> Result<i64> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM worker_event_log \
             WHERE worker_id = ? AND applied_at_ms IS NULL AND dead_lettered_at_ms IS NULL",
        )
        .bind(worker_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// The Hub's current `last_ack_seq_id` for `worker_id`, as reconcile reports it back.
    pub async fn last_ack_seq_id(&self, worker_id: &str) -> Result<Option<u64>> {
        let last: Option<i64> =
            sqlx::query_scalar("SELECT last_ack_seq_id FROM workers WHERE worker_id = ?")
                .bind(worker_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(last.map(|value| value.max(0) as u64))
    }

    // -- Live agent sessions (the Fleet Monitor's persisted view) -------------

    /// Record one heartbeat as the current state of a session, or refresh the row.
    ///
    /// The upsert is a heartbeat's whole job: a session is registered by its first report and every
    /// later one moves the state, the active tool and the timestamp without a second row. Two details
    /// are deliberate:
    ///
    /// * `cwd` is `COALESCE`d, so a Worker that stops reporting the directory does not erase the one
    ///   it already sent (`AgentHeartbeatEvent::cwd` is optional for pre-upgrade Workers);
    /// * an **ended** row is never revived. The `ended_at_ms IS NULL` predicate makes a late or
    ///   re-delivered heartbeat a no-op, because a "live" row for a session that already ended is
    ///   exactly the phantom `docs/adr/0008` §4 is about.
    pub async fn upsert_agent_session(&self, session: AgentSessionUpsert<'_>) -> Result<()> {
        let agent_kind_wire = session
            .agent_kind
            .map(|k| wire(&k, "agent_sessions.agent_kind"))
            .transpose()?;
        sqlx::query(
            "INSERT INTO agent_sessions \
             (session_id, worker_id, managed, state, active_tool, cwd, reported_at_ms, ended_at_ms, \
              agent_kind, session_label, tool_started_at_ms) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?) \
             ON CONFLICT (session_id) DO UPDATE SET \
                 worker_id = excluded.worker_id, \
                 managed = excluded.managed, \
                 state = excluded.state, \
                 active_tool = excluded.active_tool, \
                 cwd = COALESCE(excluded.cwd, agent_sessions.cwd), \
                 reported_at_ms = excluded.reported_at_ms, \
                 agent_kind = COALESCE(excluded.agent_kind, agent_sessions.agent_kind), \
                 session_label = COALESCE(excluded.session_label, agent_sessions.session_label), \
                 tool_started_at_ms = excluded.tool_started_at_ms \
             WHERE agent_sessions.ended_at_ms IS NULL",
        )
        .bind(session.session_id)
        .bind(session.worker_id)
        .bind(i64::from(session.managed))
        .bind(wire(&session.state, "agent_sessions.state")?)
        .bind(session.active_tool)
        .bind(session.cwd)
        .bind(session.reported_at_ms)
        .bind(agent_kind_wire)
        .bind(session.session_label)
        .bind(session.tool_started_at_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Stamp one session as ended; returns whether this call ended a live row.
    ///
    /// Scoped by `worker_id` so one Worker's `SessionEnded` cannot retire another Worker's session,
    /// and idempotent: an already-ended row keeps its first timestamp.
    pub async fn end_agent_session(
        &self,
        worker_id: &str,
        session_id: &str,
        ended_at_ms: i64,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE agent_sessions SET ended_at_ms = ? \
             WHERE worker_id = ? AND session_id = ? AND ended_at_ms IS NULL",
        )
        .bind(ended_at_ms)
        .bind(worker_id)
        .bind(session_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Every session that has not ended, newest heartbeat first.
    ///
    /// `worker_id` narrows to one Worker (a reconnect's own fleet); `None` is the whole Hub, which is
    /// what `GET /api/v1/sessions` renders.
    pub async fn active_agent_sessions(
        &self,
        worker_id: Option<&str>,
    ) -> Result<Vec<AgentSessionRow>> {
        let rows = match worker_id {
            Some(worker_id) => {
                sqlx::query(
                    "SELECT session_id, worker_id, managed, state, active_tool, cwd, \
                            reported_at_ms, ended_at_ms, agent_kind, session_label, tool_started_at_ms \
                     FROM agent_sessions WHERE ended_at_ms IS NULL AND worker_id = ? \
                     ORDER BY reported_at_ms DESC, session_id ASC",
                )
                .bind(worker_id)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT session_id, worker_id, managed, state, active_tool, cwd, \
                            reported_at_ms, ended_at_ms, agent_kind, session_label, tool_started_at_ms \
                     FROM agent_sessions WHERE ended_at_ms IS NULL \
                     ORDER BY reported_at_ms DESC, session_id ASC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(agent_session_from_row).collect()
    }

    /// One stored session, ended or not.
    pub async fn agent_session(&self, session_id: &str) -> Result<Option<AgentSessionRow>> {
        let row = sqlx::query(
            "SELECT session_id, worker_id, managed, state, active_tool, cwd, \
                    reported_at_ms, ended_at_ms, agent_kind, session_label, tool_started_at_ms \
             FROM agent_sessions WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(agent_session_from_row).transpose()
    }

    // -- Stage 1 -> Stage 2: projects, briefs, rounds and attention cards --
    //
    // Written for `workflow_engine` (M2-T3), which owns the Stage 2 state machine but no SQL: the
    // engine decides *which* row changes and this module decides *how*, exactly as the Worker
    // gateway does for the outbox.

    /// Persist a bound repository as a `projects` row and return its `project_id`.
    ///
    /// A *revoked* Worker is refused ([`DbError::WorkerRevoked`]): its `Node Token` no longer
    /// authenticates, so a project bound to it could never be scanned or dispatched and the console
    /// would list a repository that can never move.
    pub async fn insert_project(&self, name: &str, worker_id: &str) -> Result<String> {
        let project_id = format!("project_{}", random_hex(8));
        let mut tx = self.pool.begin().await?;
        ensure_worker_live_tx(&mut tx, worker_id).await?;
        sqlx::query(
            "INSERT INTO projects \
             (project_id, name, worker_id, current_stage, default_target_branch, baseline_facts_json, baseline_commit_sha) \
             VALUES (?, ?, ?, ?, 'main', NULL, NULL)",
        )
        .bind(&project_id)
        .bind(name)
        .bind(worker_id)
        .bind(wire(&WorkflowStage::Discuss, "projects.current_stage")?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(project_id)
    }

    /// Rebind an existing project to `worker_id` (`PATCH /api/v1/projects/{project_id}`).
    ///
    /// Returns whether the project existed. A revoked Worker is refused for the same reason
    /// [`Self::insert_project`] refuses it.
    pub async fn update_project_worker(&self, project_id: &str, worker_id: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        ensure_worker_live_tx(&mut tx, worker_id).await?;
        let moved = sqlx::query("UPDATE projects SET worker_id = ? WHERE project_id = ?")
            .bind(worker_id)
            .bind(project_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(moved)
    }

    /// Register or re-sync one project a multi-project Worker declares
    /// (`WorkerEvent::ProjectSync`), returning whether this call created the row.
    ///
    /// Two properties matter and neither is optional:
    ///
    /// * the key is the *Hub's* `project_id` — the Worker's own descriptor carries no filesystem
    ///   path — so a re-sync must land on the existing row rather than create a duplicate;
    /// * `baseline_facts_json`/`baseline_commit_sha` are never touched here. The declared name and
    ///   binding are cheap to correct, whereas the sanitized baseline is a scan the Worker paid for,
    ///   and overwriting it with `NULL` on every reconnect would empty the Stage 1 cache.
    pub async fn upsert_worker_project(
        &self,
        worker_id: &str,
        project_id: &str,
        name: &str,
        default_target_branch: &str,
    ) -> Result<bool> {
        let target_branch = if default_target_branch.trim().is_empty() {
            "main"
        } else {
            default_target_branch.trim()
        };
        let mut tx = self.pool.begin().await?;
        ensure_worker_live_tx(&mut tx, worker_id).await?;
        let created = sqlx::query(
            "INSERT INTO projects \
             (project_id, name, worker_id, current_stage, default_target_branch, baseline_facts_json, baseline_commit_sha) \
             VALUES (?, ?, ?, ?, ?, NULL, NULL) \
             ON CONFLICT (project_id) DO NOTHING",
        )
        .bind(project_id)
        .bind(name)
        .bind(worker_id)
        .bind(wire(&WorkflowStage::Discuss, "projects.current_stage")?)
        .bind(target_branch)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !created {
            sqlx::query(
                "UPDATE projects SET name = ?, worker_id = ?, default_target_branch = ? WHERE project_id = ?",
            )
            .bind(name)
            .bind(worker_id)
            .bind(target_branch)
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(created)
    }

    /// Persist a repository that no Worker owns yet, returning its `project_id`.
    ///
    /// A project is usually bound to a Worker at creation; this is the path for the console
    /// registering a repository before the workstation that holds it has been issued a token.
    pub async fn insert_project_unbound(&self, name: &str) -> Result<String> {
        let project_id = format!("project_{}", random_hex(8));
        sqlx::query(
            "INSERT INTO projects \
             (project_id, name, worker_id, current_stage, default_target_branch, baseline_facts_json, baseline_commit_sha) \
             VALUES (?, ?, NULL, ?, 'main', NULL, NULL)",
        )
        .bind(&project_id)
        .bind(name)
        .bind(wire(&WorkflowStage::Discuss, "projects.current_stage")?)
        .execute(&self.pool)
        .await?;
        Ok(project_id)
    }

    /// Group live (`ended_at_ms IS NULL`) sessions by `worker_id` for Worker-offline checks.
    pub async fn live_worker_sessions_summary(&self) -> Result<Vec<(String, usize, i64)>> {
        let rows = sqlx::query(
            "SELECT worker_id, COUNT(*) AS cnt, MAX(reported_at_ms) AS max_ts \
             FROM agent_sessions WHERE ended_at_ms IS NULL GROUP BY worker_id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<String, _>("worker_id"),
                    usize::try_from(r.get::<i64, _>("cnt")).unwrap_or(0),
                    r.get::<i64, _>("max_ts"),
                )
            })
            .collect())
    }

    /// Ensure a Worker's `AnonymousProject` (`anon:<worker_id>`) exists in `projects`.
    pub async fn ensure_anonymous_project(&self, worker_id: &str) -> Result<String> {
        let project_id = anonymous_project_id(worker_id);
        sqlx::query(
            "INSERT INTO projects (project_id, name, worker_id, current_stage, default_target_branch, is_anonymous) \
             VALUES (?, ?, ?, ?, 'main', 1) \
             ON CONFLICT (project_id) DO UPDATE SET is_anonymous = 1",
        )
        .bind(&project_id)
        .bind(ANONYMOUS_PROJECT_NAME)
        .bind(worker_id)
        .bind(wire(&WorkflowStage::Discuss, "projects.current_stage")?)
        .execute(&self.pool)
        .await?;
        Ok(project_id)
    }

    /// Load one project with its Stage 1 baseline cache.
    pub async fn project(&self, project_id: &str) -> Result<Option<ProjectRow>> {
        let row = sqlx::query(
            "SELECT project_id, name, worker_id, current_stage, default_target_branch, \
                    baseline_facts_json, baseline_commit_sha, is_anonymous \
             FROM projects WHERE project_id = ?",
        )
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(project_from_row).transpose()
    }

    /// Every bound project, in bind order — the `GET /api/v1/projects` read model.
    pub async fn projects(&self) -> Result<Vec<ProjectRow>> {
        let rows = sqlx::query(
            "SELECT project_id, name, worker_id, current_stage, default_target_branch, \
                    baseline_facts_json, baseline_commit_sha, is_anonymous \
             FROM projects ORDER BY rowid ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(project_from_row).collect()
    }

    /// Store freshly scanned [`RepoBaselineFacts`] on an existing project.
    ///
    /// Returns `false` when no such project is bound, so the caller can reject a baseline upload
    /// for a project that does not exist rather than silently inventing one.
    pub async fn record_project_baseline(
        &self,
        project_id: &str,
        facts: &RepoBaselineFacts,
    ) -> Result<bool> {
        let facts_json = serde_json::to_string(facts).map_err(|source| DbError::Json {
            column: "projects.baseline_facts_json",
            source,
        })?;
        let result = sqlx::query(
            "UPDATE projects SET baseline_facts_json = ?, baseline_commit_sha = ? \
             WHERE project_id = ?",
        )
        .bind(facts_json)
        .bind(&facts.head_commit_sha)
        .bind(project_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Move the project to `stage`; the caller has already run the `WorkflowStage` guard.
    pub async fn set_project_stage(&self, project_id: &str, stage: WorkflowStage) -> Result<()> {
        sqlx::query("UPDATE projects SET current_stage = ? WHERE project_id = ?")
            .bind(wire(&stage, "projects.current_stage")?)
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Freeze a Stage 1 `RequirementBrief` and open its first Stage 2 round.
    ///
    /// The `briefs` row and the `stage2_rounds` row are written in one transaction: a brief that
    /// exists without its round would have nowhere to record the artifacts every later step reads
    /// (`head_commit_sha`, the sanitized facts, the Worker's proposal).
    ///
    /// The brief's own `stage` starts at [`WorkflowStage::Specify`]: a `briefs` row only exists once
    /// Stage 1 is frozen, and freeze is what starts Stage 2 (`docs/adr/0011-…`). From here the stage
    /// moves per brief through [`Self::transition_brief_stage`], deliberately independent of
    /// `projects.current_stage` — the project's column is a display field now, so a second
    /// requirement on the same repository is never blocked by the first one's macro stage.
    pub async fn insert_brief(
        &self,
        brief: &RequirementBrief,
        stage2_substate: &Stage2SubState,
        head_commit_sha: &str,
    ) -> Result<()> {
        let requirement_json = serde_json::to_string(brief).map_err(|source| DbError::Json {
            column: "briefs.requirement_json",
            source,
        })?;
        let first_round = 1u32;

        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO briefs \
             (brief_id, project_id, requirement_json, fast_track, stage2_substate, active_round, \
              frozen_spec_json, acceptance_bundle_json, stage) \
             VALUES (?, ?, ?, ?, ?, ?, NULL, NULL, ?)",
        )
        .bind(&brief.brief_id)
        .bind(&brief.project_id)
        .bind(requirement_json)
        .bind(i64::from(brief.fast_track))
        .bind(wire(stage2_substate, "briefs.stage2_substate")?)
        .bind(i64::from(first_round))
        .bind(wire(&WorkflowStage::Specify, "briefs.stage")?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO stage2_rounds (brief_id, round, head_commit_sha) VALUES (?, ?, ?)",
        )
        .bind(&brief.brief_id)
        .bind(i64::from(first_round))
        .bind(head_commit_sha)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Look up the most recent non-null `brief_id` linked to `session_id` via `attention_cards`.
    pub async fn brief_id_for_session(&self, session_id: &str) -> Result<Option<String>> {
        let brief_id: Option<String> = sqlx::query_scalar(
            "SELECT brief_id FROM attention_cards \
             WHERE session_id = ? AND brief_id IS NOT NULL \
             ORDER BY rowid DESC LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(brief_id)
    }

    /// Load one frozen brief and where its Stage 2 round stands.
    pub async fn brief(&self, brief_id: &str) -> Result<Option<BriefRow>> {
        let row = sqlx::query(
            "SELECT brief_id, project_id, requirement_json, fast_track, stage2_substate, \
                    active_round, stage, archived_at_ms, accepted_at_ms, accepted_mode \
             FROM briefs WHERE brief_id = ?",
        )
        .bind(brief_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(brief_from_row).transpose()
    }

    /// Every unarchived brief of `project_id`, newest last — the Stage 1 list read model.
    pub async fn briefs(&self, project_id: &str) -> Result<Vec<BriefRow>> {
        self.briefs_with_options(project_id, false).await
    }

    /// Every brief of `project_id`, newest last; archived briefs are included only when
    /// `include_archived` is `true`.
    pub async fn briefs_with_options(
        &self,
        project_id: &str,
        include_archived: bool,
    ) -> Result<Vec<BriefRow>> {
        let rows = sqlx::query(
            "SELECT brief_id, project_id, requirement_json, fast_track, stage2_substate, \
                    active_round, stage, archived_at_ms, accepted_at_ms, accepted_mode \
             FROM briefs \
             WHERE project_id = ?1 AND (?2 = 1 OR archived_at_ms IS NULL) \
             ORDER BY rowid ASC",
        )
        .bind(project_id)
        .bind(i64::from(include_archived))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(brief_from_row).collect()
    }

    /// Per-project unarchived `brief_id` allowlist for all non-anonymous projects bound to `worker_id`.
    ///
    /// Every bound non-anonymous project is included as a key even when it currently has zero
    /// unarchived briefs (`project_id -> vec![]`), authorizing Worker-side orphan GC (`ADR-0024`).
    pub async fn retained_briefs_by_project(
        &self,
        worker_id: &str,
    ) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
        let project_ids: Vec<String> = sqlx::query_scalar(
            "SELECT project_id FROM projects \
             WHERE worker_id = ? AND is_anonymous = 0 \
             ORDER BY project_id ASC",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;

        let mut map = std::collections::BTreeMap::new();
        for project_id in project_ids {
            map.insert(project_id, Vec::new());
        }

        let brief_rows = sqlx::query(
            "SELECT b.project_id, b.brief_id \
             FROM briefs b \
             JOIN projects p ON p.project_id = b.project_id \
             WHERE p.worker_id = ? AND p.is_anonymous = 0 AND b.archived_at_ms IS NULL \
             ORDER BY b.project_id ASC, b.brief_id ASC",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;

        for row in brief_rows {
            let project_id: String = row.get("project_id");
            let brief_id: String = row.get("brief_id");
            map.entry(project_id).or_default().push(brief_id);
        }

        Ok(map)
    }

    /// All active Stage 2 briefs in `WorkerExploring` or `WrappingUp` assigned to `worker_id`,
    /// paired with the project's `default_target_branch` (`ADR-0020` reconnect recovery).
    pub async fn active_stage2_grill_briefs_for_worker(
        &self,
        worker_id: &str,
    ) -> Result<Vec<(BriefRow, String)>> {
        let rows = sqlx::query(
            "SELECT b.brief_id, b.project_id, b.requirement_json, b.fast_track, b.stage2_substate, \
                    b.active_round, b.stage, b.archived_at_ms, b.accepted_at_ms, b.accepted_mode, \
                    p.default_target_branch \
             FROM briefs b \
             JOIN projects p ON p.project_id = b.project_id \
             WHERE p.worker_id = ? \
               AND b.stage = 'specify' \
               AND b.stage2_substate IN ('worker_exploring', 'wrapping_up') \
             ORDER BY b.brief_id ASC",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let brief = brief_from_row(row)?;
            let target_branch: String = row.get("default_target_branch");
            out.push((brief, target_branch));
        }
        Ok(out)
    }

    /// Soft-archive `brief_id` if not already archived, returning whether a row was updated.
    pub async fn archive_brief(&self, brief_id: &str, archived_at_ms: i64) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE briefs SET archived_at_ms = ? WHERE brief_id = ? AND archived_at_ms IS NULL",
        )
        .bind(archived_at_ms)
        .bind(brief_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Record Stage 4 `AcceptanceFinalized` on `brief_id` and soft-archive it if not yet archived.
    /// Returns `true` when `archived_at_ms` transitioned from `NULL` to `Some(accepted_at_ms)`.
    pub async fn mark_brief_accepted_and_archive(
        &self,
        brief_id: &str,
        accepted_at_ms: i64,
        accepted_mode: FinalizeAcceptanceMode,
    ) -> Result<bool> {
        let accepted_mode = wire(&accepted_mode, "briefs.accepted_mode")?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE briefs \
             SET accepted_at_ms = COALESCE(accepted_at_ms, ?), \
                 accepted_mode = COALESCE(accepted_mode, ?) \
             WHERE brief_id = ?",
        )
        .bind(accepted_at_ms)
        .bind(accepted_mode)
        .bind(brief_id)
        .execute(&mut *tx)
        .await?;
        let archived = sqlx::query(
            "UPDATE briefs SET archived_at_ms = ? WHERE brief_id = ? AND archived_at_ms IS NULL",
        )
        .bind(accepted_at_ms)
        .bind(brief_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(archived.rows_affected() > 0)
    }

    #[cfg(test)]
    pub(crate) async fn mark_brief_accepted_only(
        &self,
        brief_id: &str,
        accepted_at_ms: i64,
    ) -> Result<()> {
        sqlx::query("UPDATE briefs SET accepted_at_ms = ? WHERE brief_id = ?")
            .bind(accepted_at_ms)
            .bind(brief_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The `WorkflowStage` `brief_id` owns, or `None` when the identifier is unknown.
    ///
    /// `briefs.stage` is the per-requirement macro stage (`docs/adr/0011-…`), not
    /// `projects.current_stage`: one repository can host several briefs, each at its own stage.
    pub async fn brief_stage(&self, brief_id: &str) -> Result<Option<WorkflowStage>> {
        let stage: Option<String> =
            sqlx::query_scalar("SELECT stage FROM briefs WHERE brief_id = ?")
                .bind(brief_id)
                .fetch_optional(&self.pool)
                .await?;
        stage
            .map(|stage| from_wire("briefs.stage", &stage))
            .transpose()
    }

    /// Move `brief_id` to `stage`; the caller has already run the `WorkflowStage` guard.
    ///
    /// Returns whether a row moved, so a caller that raced a deleted brief learns it.
    pub async fn set_brief_stage(&self, brief_id: &str, stage: WorkflowStage) -> Result<bool> {
        let result = sqlx::query("UPDATE briefs SET stage = ? WHERE brief_id = ?")
            .bind(wire(&stage, "briefs.stage")?)
            .bind(brief_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Transition `brief_id` to `WorkflowStage::Cancelled`, set `archived_at_ms` if unset, and
    /// supersede all `Open` workflow attention cards belonging to it (keeping any open
    /// `WorktreeCleanupFailed` alert card open) in one transaction.
    ///
    /// Returns `(superseded_cards, newly_archived)`.
    pub async fn cancel_brief(
        &self,
        brief_id: &str,
        cancelled_at_ms: i64,
    ) -> Result<(Vec<AttentionCard>, bool)> {
        let mut tx = self.pool.begin().await?;
        // Acquire the WAL write lock on the first statement so SQLite's busy_timeout applies
        // rather than hitting immediate SQLITE_BUSY on a deferred read->write upgrade.
        sqlx::query("UPDATE briefs SET stage = ? WHERE brief_id = ?")
            .bind(wire(&WorkflowStage::Cancelled, "briefs.stage")?)
            .bind(brief_id)
            .execute(&mut *tx)
            .await?;
        let archive_res = sqlx::query(
            "UPDATE briefs SET archived_at_ms = ? WHERE brief_id = ? AND archived_at_ms IS NULL",
        )
        .bind(cancelled_at_ms)
        .bind(brief_id)
        .execute(&mut *tx)
        .await?;
        let newly_archived = archive_res.rows_affected() > 0;

        let cleanup_kind_wire = wire(
            &AttentionKind::WorktreeCleanupFailed,
            "attention_cards.kind",
        )?;
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let superseded_wire = wire(&AttentionStatus::Superseded, "attention_cards.status")?;

        let open_rows = sqlx::query(
            "SELECT payload_json, status, resolved_at_ms FROM attention_cards \
             WHERE brief_id = ? AND status = ? AND kind != ? ORDER BY created_at_ms ASC, card_id ASC",
        )
        .bind(brief_id)
        .bind(&open_wire)
        .bind(&cleanup_kind_wire)
        .fetch_all(&mut *tx)
        .await?;
        let cards: Vec<AttentionCard> = open_rows
            .iter()
            .map(card_from_row)
            .collect::<Result<Vec<_>>>()?;

        sqlx::query(
            "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
             WHERE brief_id = ? AND status = ? AND kind != ?",
        )
        .bind(&superseded_wire)
        .bind(cancelled_at_ms)
        .bind(brief_id)
        .bind(&open_wire)
        .bind(&cleanup_kind_wire)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok((cards, newly_archived))
    }

    /// Move `brief_id` from `expected` to `next` as a compare-and-set.
    ///
    /// `false` means the brief was not where the caller read it — another driver (or a replay of the
    /// same event) already moved it — so the caller records nothing else. This is the storage half of
    /// [`WorkflowStage::can_transition_to`]; the guard itself belongs to the caller.
    pub async fn transition_brief_stage(
        &self,
        brief_id: &str,
        expected: WorkflowStage,
        next: WorkflowStage,
    ) -> Result<bool> {
        let result = sqlx::query("UPDATE briefs SET stage = ? WHERE brief_id = ? AND stage = ?")
            .bind(wire(&next, "briefs.stage")?)
            .bind(brief_id)
            .bind(wire(&expected, "briefs.stage")?)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Claim one `(brief_id, round)` for the uploader of the Stage 2.1 artifacts.
    ///
    /// A Stage 2.1 event can be re-delivered (the Worker retries its batch), and in `fast_track`
    /// mode the brief *stays* in `WorkerExploring` until the report arrives, so the sub-state alone
    /// cannot tell a first delivery from a replay. The claim is therefore the conditional write of
    /// `worker_proposal_json` itself: whichever caller writes it first owns the round, and every
    /// later delivery is told so (see [`ExploreClaim`]).
    ///
    /// The claim and the sub-state change are one transaction: a round that recorded its artifacts
    /// but never left `WorkerExploring` would be a round nothing can retry.
    pub async fn claim_stage2_explore(
        &self,
        claim: Stage2ExploreClaim<'_>,
    ) -> Result<ExploreClaim> {
        let facts_json =
            serde_json::to_string(claim.repo_facts).map_err(|source| DbError::Json {
                column: "stage2_rounds.repo_facts_json",
                source,
            })?;
        let proposal_json =
            serde_json::to_string(claim.worker_proposal).map_err(|source| DbError::Json {
                column: "stage2_rounds.worker_proposal_json",
                source,
            })?;
        let ledger_json = claim
            .grill_ledger
            .map(|ledger| {
                serde_json::to_string(ledger).map_err(|source| DbError::Json {
                    column: "stage2_rounds.grill_ledger_json",
                    source,
                })
            })
            .transpose()?;
        let domain_doc_draft_json = claim
            .domain_doc_draft
            .map(|draft| {
                serde_json::to_string(draft).map_err(|source| DbError::Json {
                    column: "stage2_rounds.domain_doc_draft_json",
                    source,
                })
            })
            .transpose()?;
        let next_substate = if claim.fast_track {
            Stage2SubState::WorkerExploring
        } else {
            Stage2SubState::McpSolving
        };

        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE stage2_rounds \
             SET repo_facts_json = ?, worker_proposal_json = ?, grill_questions_json = NULL, \
                 grill_ledger_json = COALESCE(?, grill_ledger_json), \
                 domain_doc_draft_json = COALESCE(?, domain_doc_draft_json) \
             WHERE brief_id = ? AND round = ? AND worker_proposal_json IS NULL",
        )
        .bind(facts_json)
        .bind(proposal_json)
        .bind(ledger_json)
        .bind(domain_doc_draft_json)
        .bind(claim.brief_id)
        .bind(i64::from(claim.round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !claimed {
            tx.rollback().await?;
            return Ok(ExploreClaim::Replayed);
        }

        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(&next_substate, "briefs.stage2_substate")?)
        .bind(claim.brief_id)
        .bind(wire(
            &Stage2SubState::WorkerExploring,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(claim.round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(ExploreClaim::LostRace);
        }

        tx.commit().await?;
        Ok(ExploreClaim::Claimed)
    }

    /// Release a round's Stage 2.1 claim so a resumed exploration can be recorded again.
    ///
    /// Used when a lost Stage 2.1 session is re-dispatched: without clearing the claim the Worker's
    /// fresh upload would look like a replay of the failed attempt and be dropped.
    pub async fn clear_stage2_explore(&self, brief_id: &str, round: u32) -> Result<()> {
        sqlx::query(
            "UPDATE stage2_rounds SET repo_facts_json = NULL, worker_proposal_json = NULL \
             WHERE brief_id = ? AND round = ?",
        )
        .bind(brief_id)
        .bind(i64::from(round))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Stage 2.1 surfaced `/grill-with-docs` questions: record the round's facts, proposal,
    /// questions, and updated ledger, move the brief to `WaitGrillAnswer`, and open the grill card.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_stage2_grill_round(
        &self,
        brief_id: &str,
        round: u32,
        repo_facts: &SanitizedRepoFacts,
        worker_proposal: &ProposalBody,
        grill_questions: &[OpenQuestion],
        grill_ledger: &Stage2GrillLedger,
        domain_doc_draft: Option<&DomainDocDraft>,
        card: &AttentionCard,
    ) -> Result<bool> {
        let facts_json = serde_json::to_string(repo_facts).map_err(|source| DbError::Json {
            column: "stage2_rounds.repo_facts_json",
            source,
        })?;
        let proposal_json =
            serde_json::to_string(worker_proposal).map_err(|source| DbError::Json {
                column: "stage2_rounds.worker_proposal_json",
                source,
            })?;
        let questions_json =
            serde_json::to_string(grill_questions).map_err(|source| DbError::Json {
                column: "stage2_rounds.grill_questions_json",
                source,
            })?;
        let ledger_json = serde_json::to_string(grill_ledger).map_err(|source| DbError::Json {
            column: "stage2_rounds.grill_ledger_json",
            source,
        })?;
        let domain_doc_draft_json = domain_doc_draft
            .map(|draft| {
                serde_json::to_string(draft).map_err(|source| DbError::Json {
                    column: "stage2_rounds.domain_doc_draft_json",
                    source,
                })
            })
            .transpose()?;

        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(
            &Stage2SubState::WaitGrillAnswer,
            "briefs.stage2_substate",
        )?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WorkerExploring,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        sqlx::query(
            "UPDATE stage2_rounds \
             SET repo_facts_json = ?, worker_proposal_json = ?, grill_questions_json = ?, \
                 grill_ledger_json = ?, \
                 domain_doc_draft_json = COALESCE(?, domain_doc_draft_json) \
             WHERE brief_id = ? AND round = ?",
        )
        .bind(facts_json)
        .bind(proposal_json)
        .bind(questions_json)
        .bind(ledger_json)
        .bind(domain_doc_draft_json)
        .bind(brief_id)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?;

        insert_attention_card_tx(&mut tx, card).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Commander answered a grill round and asked to dig deeper (`WaitGrillAnswer -> WorkerExploring`).
    pub async fn continue_stage2_grill(
        &self,
        brief_id: &str,
        round: u32,
        next_grill_round: u32,
        grill_ledger: &Stage2GrillLedger,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<bool> {
        let ledger_json = serde_json::to_string(grill_ledger).map_err(|source| DbError::Json {
            column: "stage2_rounds.grill_ledger_json",
            source,
        })?;

        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(
            &Stage2SubState::WorkerExploring,
            "briefs.stage2_substate",
        )?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WaitGrillAnswer,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        sqlx::query(
            "UPDATE stage2_rounds \
             SET grill_round = ?, grill_questions_json = NULL, grill_ledger_json = ?, \
                 worker_proposal_json = NULL \
             WHERE brief_id = ? AND round = ?",
        )
        .bind(i64::from(next_grill_round))
        .bind(ledger_json)
        .bind(brief_id)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?;

        resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Commander finalized the grill Q&A ledger (`WaitGrillAnswer -> McpSolving | WorkerComparing`).
    pub async fn finish_stage2_grill(
        &self,
        brief_id: &str,
        round: u32,
        next: Stage2SubState,
        grill_ledger: &Stage2GrillLedger,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<bool> {
        let ledger_json = serde_json::to_string(grill_ledger).map_err(|source| DbError::Json {
            column: "stage2_rounds.grill_ledger_json",
            source,
        })?;

        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(&next, "briefs.stage2_substate")?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WaitGrillAnswer,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        sqlx::query(
            "UPDATE stage2_rounds \
             SET grill_questions_json = NULL, grill_ledger_json = ? \
             WHERE brief_id = ? AND round = ?",
        )
        .bind(ledger_json)
        .bind(brief_id)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?;

        resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Record an Assistant turn from `Stage2GrillTurnCompleted` and transition
    /// `WorkerExploring -> WaitGrillAnswer` (`ADR-0020`).
    pub async fn record_stage2_grill_turn(
        &self,
        brief_id: &str,
        round: u32,
        turn: Stage2ChatTurn,
    ) -> Result<Option<Vec<Stage2ChatTurn>>> {
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(
            &Stage2SubState::WaitGrillAnswer,
            "briefs.stage2_substate",
        )?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WorkerExploring,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(None);
        }

        let existing_json: Option<String> = sqlx::query_scalar(
            "SELECT chat_turns_json FROM stage2_rounds WHERE brief_id = ? AND round = ?",
        )
        .bind(brief_id)
        .bind(i64::from(round))
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        let mut turns: Vec<Stage2ChatTurn> =
            optional_json_column("stage2_rounds.chat_turns_json", existing_json)?
                .unwrap_or_default();
        turns.push(turn);
        let turns_json = serde_json::to_string(&turns).map_err(|source| DbError::Json {
            column: "stage2_rounds.chat_turns_json",
            source,
        })?;

        sqlx::query(
            "UPDATE stage2_rounds \
             SET chat_turns_json = ?, grill_round = grill_round + 1 \
             WHERE brief_id = ? AND round = ?",
        )
        .bind(turns_json)
        .bind(brief_id)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(Some(turns))
    }

    /// Append a Commander reply and transition `WaitGrillAnswer -> WorkerExploring` (`ADR-0020`).
    pub async fn reply_stage2_grill_turn(
        &self,
        brief_id: &str,
        round: u32,
        commander_message: &str,
        created_at_ms: i64,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<Option<Vec<Stage2ChatTurn>>> {
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(
            &Stage2SubState::WorkerExploring,
            "briefs.stage2_substate",
        )?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WaitGrillAnswer,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(None);
        }

        let turns = append_chat_turn_tx(
            &mut tx,
            brief_id,
            round,
            Stage2ChatRole::Commander,
            commander_message.to_string(),
            created_at_ms,
        )
        .await?;

        resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await?;
        tx.commit().await?;
        Ok(Some(turns))
    }

    /// Transition `WaitGrillAnswer -> WrappingUp` and optionally record a closing Commander note.
    pub async fn start_stage2_wrap_up(
        &self,
        brief_id: &str,
        round: u32,
        note: Option<&str>,
        created_at_ms: i64,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<Option<Vec<Stage2ChatTurn>>> {
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(&Stage2SubState::WrappingUp, "briefs.stage2_substate")?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WaitGrillAnswer,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(None);
        }

        let turns = if let Some(trimmed) = note.map(str::trim).filter(|s| !s.is_empty()) {
            append_chat_turn_tx(
                &mut tx,
                brief_id,
                round,
                Stage2ChatRole::Commander,
                trimmed.to_string(),
                created_at_ms,
            )
            .await?
        } else {
            load_chat_turns_tx(&mut tx, brief_id, round).await?
        };

        resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await?;
        tx.commit().await?;
        Ok(Some(turns))
    }

    /// Persist `Stage2SpecSnapshot` and transition `WrappingUp -> WaitDecision` (`ADR-0020`).
    pub async fn record_stage2_wrap_up_snapshot(
        &self,
        brief_id: &str,
        round: u32,
        snapshot: &Stage2SpecSnapshot,
    ) -> Result<bool> {
        let snapshot_json = serde_json::to_string(snapshot).map_err(|source| DbError::Json {
            column: "stage2_rounds.spec_snapshot_json",
            source,
        })?;

        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(
            &Stage2SubState::WaitDecision,
            "briefs.stage2_substate",
        )?)
        .bind(brief_id)
        .bind(wire(&Stage2SubState::WrappingUp, "briefs.stage2_substate")?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        sqlx::query(
            "UPDATE stage2_rounds SET spec_snapshot_json = ?, head_commit_sha = ? \
             WHERE brief_id = ? AND round = ?",
        )
        .bind(snapshot_json)
        .bind(&snapshot.head_commit_sha)
        .bind(brief_id)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(true)
    }

    /// Return from `WaitDecision` to `WorkerExploring` with mandatory Commander revision feedback.
    pub async fn return_stage2_snapshot_to_grill(
        &self,
        brief_id: &str,
        round: u32,
        feedback: &str,
        created_at_ms: i64,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<Option<Vec<Stage2ChatTurn>>> {
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(
            &Stage2SubState::WorkerExploring,
            "briefs.stage2_substate",
        )?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WaitDecision,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(None);
        }

        let turns = append_chat_turn_tx(
            &mut tx,
            brief_id,
            round,
            Stage2ChatRole::Commander,
            feedback.to_string(),
            created_at_ms,
        )
        .await?;

        resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await?;
        tx.commit().await?;
        Ok(Some(turns))
    }

    /// Freeze `Stage2SpecSnapshot` (`WaitDecision -> SpecFrozen` and `Specify -> Implement`).
    pub async fn freeze_stage2_spec_snapshot(
        &self,
        brief_id: &str,
        round: u32,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ?, stage = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND stage = ? AND active_round = ?",
        )
        .bind(wire(&Stage2SubState::SpecFrozen, "briefs.stage2_substate")?)
        .bind(wire(&WorkflowStage::Implement, "briefs.stage")?)
        .bind(brief_id)
        .bind(wire(
            &Stage2SubState::WaitDecision,
            "briefs.stage2_substate",
        )?)
        .bind(wire(&WorkflowStage::Specify, "briefs.stage")?)
        .bind(i64::from(round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Stage 2.2 succeeded: record the blind proposal and move the round to `WorkerComparing`.
    ///
    /// Returns whether this call performed the transition; `false` means the round was superseded
    /// while the external job ran, and nothing was written.
    pub async fn begin_stage2_comparison(
        &self,
        brief_id: &str,
        round: u32,
        mcp_proposal: &ProposalBody,
    ) -> Result<bool> {
        self.apply_stage2_write(Stage2Write {
            brief_id,
            round,
            expected: Stage2SubState::McpSolving,
            next: Stage2SubState::WorkerComparing,
            mcp_proposal: Some(mcp_proposal),
            comparison_report: None,
            open_card: None,
            resolve: None,
            resolved_at_ms: 0,
        })
        .await
    }

    /// Stage 2.3 finished: record the validated `ComparisonReport` and open the decision card.
    ///
    /// The report write, the `-> WaitDecision` transition and the card insert are one transaction.
    /// Splitting them would let a failed insert leave the brief in `WaitDecision` with no gate card
    /// — a round no later delivery could reopen, because the report would then be treated as a
    /// replay.
    ///
    /// `expected` is the sub-state the report was produced in: `WorkerComparing` for a standard
    /// round, `WorkerExploring` for a `fast_track` one (the matrix has no
    /// `WorkerExploring -> WorkerComparing` edge, so a fast-track round waits for its report where
    /// it is).
    pub async fn complete_stage2_comparison(
        &self,
        brief_id: &str,
        round: u32,
        expected: Stage2SubState,
        report: &ComparisonReport,
        card: &AttentionCard,
    ) -> Result<bool> {
        self.apply_stage2_write(Stage2Write {
            brief_id,
            round,
            expected,
            next: Stage2SubState::WaitDecision,
            mcp_proposal: None,
            comparison_report: Some(report),
            open_card: Some(card),
            resolve: None,
            resolved_at_ms: 0,
        })
        .await
    }

    /// `McpSolving -> FailedDegraded` together with the recovery card it opens.
    ///
    /// One transaction, so a degraded round always has the card the Commander acts on. A retry
    /// that degrades again closes the Commander's card first
    /// ([`Self::resolve_stage2_decision`]), so the round never carries two open recovery cards.
    pub async fn begin_stage2_degradation(
        &self,
        brief_id: &str,
        round: u32,
        card: &AttentionCard,
    ) -> Result<bool> {
        self.apply_stage2_write(Stage2Write {
            brief_id,
            round,
            expected: Stage2SubState::McpSolving,
            next: Stage2SubState::FailedDegraded,
            mcp_proposal: None,
            comparison_report: None,
            open_card: Some(card),
            resolve: None,
            resolved_at_ms: 0,
        })
        .await
    }

    /// Apply a Commander's decision that changes the sub-state and closes their card.
    ///
    /// One transaction, so the card can never be `Resolved` while the round it decided has not
    /// moved (or the reverse).
    pub async fn resolve_stage2_decision(
        &self,
        brief_id: &str,
        round: u32,
        expected: Stage2SubState,
        next: Stage2SubState,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<bool> {
        self.apply_stage2_write(Stage2Write {
            brief_id,
            round,
            expected,
            next,
            mcp_proposal: None,
            comparison_report: None,
            open_card: None,
            resolve: Some(resolution),
            resolved_at_ms,
        })
        .await
    }

    /// Open the next Stage 2 round: `active_round = round + 1`, the new `stage2_rounds` row, and
    /// the previous round's open cards marked `Superseded` — one transaction.
    ///
    /// This is the `round + 1` rule of `docs/specs/stage2-dual-proposal.md` §1. Doing it in
    /// separate statements would let a crash leave the brief on a round with no row, or a
    /// superseded gate with no new round behind it.
    pub async fn advance_stage2_round(&self, advance: Stage2RoundAdvance<'_>) -> Result<bool> {
        let carried = match advance.carried {
            Some(carried) => Some((
                serde_json::to_string(carried.repo_facts).map_err(|source| DbError::Json {
                    column: "stage2_rounds.repo_facts_json",
                    source,
                })?,
                serde_json::to_string(carried.worker_proposal).map_err(|source| DbError::Json {
                    column: "stage2_rounds.worker_proposal_json",
                    source,
                })?,
                carried
                    .grill_ledger
                    .map(|ledger| {
                        serde_json::to_string(ledger).map_err(|source| DbError::Json {
                            column: "stage2_rounds.grill_ledger_json",
                            source,
                        })
                    })
                    .transpose()?,
                carried
                    .domain_doc_draft
                    .map(|draft| {
                        serde_json::to_string(draft).map_err(|source| DbError::Json {
                            column: "stage2_rounds.domain_doc_draft_json",
                            source,
                        })
                    })
                    .transpose()?,
            )),
            None => None,
        };

        let resolution_pair = advance
            .resolution
            .map(|resolution| {
                serde_json::to_string(resolution)
                    .map(|json| (&resolution.card_id, json))
                    .map_err(|source| DbError::Json {
                        column: "attention_cards.resolution_json",
                        source,
                    })
            })
            .transpose()?;

        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ?, active_round = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(&advance.next, "briefs.stage2_substate")?)
        .bind(i64::from(advance.next_round))
        .bind(advance.brief_id)
        .bind(wire(&advance.expected, "briefs.stage2_substate")?)
        .bind(i64::from(advance.from_round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        sqlx::query(
            "INSERT INTO stage2_rounds (brief_id, round, head_commit_sha) VALUES (?, ?, ?) \
             ON CONFLICT (brief_id, round) DO UPDATE SET head_commit_sha = excluded.head_commit_sha",
        )
        .bind(advance.brief_id)
        .bind(i64::from(advance.next_round))
        .bind(advance.head_commit_sha)
        .execute(&mut *tx)
        .await?;

        if let Some((facts_json, proposal_json, grill_json, draft_json)) = carried {
            sqlx::query(
                "UPDATE stage2_rounds SET repo_facts_json = ?, worker_proposal_json = ?, \
                 grill_ledger_json = ?, domain_doc_draft_json = ? \
                 WHERE brief_id = ? AND round = ?",
            )
            .bind(facts_json)
            .bind(proposal_json)
            .bind(grill_json)
            .bind(draft_json)
            .bind(advance.brief_id)
            .bind(i64::from(advance.next_round))
            .execute(&mut *tx)
            .await?;
        }

        if let Some((card_id, resolution_json)) = resolution_pair {
            // Persist the triggering gate card's resolution before superseding all open cards of
            // `from_round`, so round history can read `chosen_option_id` while the card's
            // status remains `Superseded`.
            sqlx::query("UPDATE attention_cards SET resolution_json = ? WHERE card_id = ?")
                .bind(resolution_json)
                .bind(card_id)
                .execute(&mut *tx)
                .await?;
        }

        supersede_attention_cards_tx(
            &mut tx,
            advance.brief_id,
            advance.from_round,
            advance.resolved_at_ms,
        )
        .await?;

        tx.commit().await?;
        Ok(true)
    }

    /// One Stage 2 sub-state change plus the artifacts and card it carries, in one transaction.
    ///
    /// Kept private: [`Self::begin_stage2_comparison`], [`Self::complete_stage2_comparison`],
    /// [`Self::begin_stage2_degradation`] and [`Self::resolve_stage2_decision`] are the four
    /// transitions this Hub performs, and naming them keeps the call sites honest about which
    /// `(expected, next)` pair they mean.
    async fn apply_stage2_write(&self, write: Stage2Write<'_>) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE briefs SET stage2_substate = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(&write.next, "briefs.stage2_substate")?)
        .bind(write.brief_id)
        .bind(wire(&write.expected, "briefs.stage2_substate")?)
        .bind(i64::from(write.round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        if let Some(mcp_proposal) = write.mcp_proposal {
            let proposal_json =
                serde_json::to_string(mcp_proposal).map_err(|source| DbError::Json {
                    column: "stage2_rounds.mcp_proposal_json",
                    source,
                })?;
            sqlx::query(
                "UPDATE stage2_rounds SET mcp_proposal_json = ? \
                 WHERE brief_id = ? AND round = ?",
            )
            .bind(proposal_json)
            .bind(write.brief_id)
            .bind(i64::from(write.round))
            .execute(&mut *tx)
            .await?;
        }

        if let Some(report) = write.comparison_report {
            let report_json = serde_json::to_string(report).map_err(|source| DbError::Json {
                column: "stage2_rounds.comparison_report_json",
                source,
            })?;
            let domain_doc_draft_json = report
                .domain_doc_draft
                .as_ref()
                .map(|draft| {
                    serde_json::to_string(draft).map_err(|source| DbError::Json {
                        column: "stage2_rounds.domain_doc_draft_json",
                        source,
                    })
                })
                .transpose()?;
            sqlx::query(
                "UPDATE stage2_rounds \
                 SET comparison_report_json = ?, \
                     domain_doc_draft_json = COALESCE(?, domain_doc_draft_json) \
                 WHERE brief_id = ? AND round = ?",
            )
            .bind(report_json)
            .bind(domain_doc_draft_json)
            .bind(write.brief_id)
            .bind(i64::from(write.round))
            .execute(&mut *tx)
            .await?;
        }

        if let Some(card) = write.open_card {
            insert_attention_card_tx(&mut tx, card).await?;
        }

        if let Some(resolution) = write.resolve {
            resolve_attention_card_tx(&mut tx, resolution, write.resolved_at_ms).await?;
        }

        tx.commit().await?;
        Ok(true)
    }

    /// Record the `solution-mcp` job that is solving `round`.
    ///
    /// A single statement on an existing round row: the job id is what the background driver needs
    /// in order to poll, so it is written immediately after the submission is accepted.
    pub async fn record_mcp_task(&self, brief_id: &str, round: u32, task_id: &str) -> Result<()> {
        sqlx::query("UPDATE stage2_rounds SET mcp_task_id = ? WHERE brief_id = ? AND round = ?")
            .bind(task_id)
            .bind(brief_id)
            .bind(i64::from(round))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Load one `(brief_id, round)` Stage 2 round with whatever artifacts it has produced.
    pub async fn stage2_round(&self, brief_id: &str, round: u32) -> Result<Option<Stage2RoundRow>> {
        let row = sqlx::query(
            "SELECT brief_id, round, head_commit_sha, repo_facts_json, worker_proposal_json, \
                    mcp_task_id, mcp_proposal_json, comparison_report_json, \
                    grill_round, grill_questions_json, grill_ledger_json, domain_doc_draft_json, \
                    chat_turns_json, spec_snapshot_json \
             FROM stage2_rounds WHERE brief_id = ? AND round = ?",
        )
        .bind(brief_id)
        .bind(i64::from(round))
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(round_from_row).transpose()
    }

    /// Load every Stage 2 round for one `brief_id`, ordered by `round` ascending.
    pub async fn stage2_rounds_for_brief(&self, brief_id: &str) -> Result<Vec<Stage2RoundRow>> {
        let rows = sqlx::query(
            "SELECT brief_id, round, head_commit_sha, repo_facts_json, worker_proposal_json, \
                    mcp_task_id, mcp_proposal_json, comparison_report_json, \
                    grill_round, grill_questions_json, grill_ledger_json, domain_doc_draft_json, \
                    chat_turns_json, spec_snapshot_json \
             FROM stage2_rounds WHERE brief_id = ? ORDER BY round ASC",
        )
        .bind(brief_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(round_from_row).collect()
    }

    /// Return `round -> chosen_option_id` for every `Stage2SpecGate` card of `brief_id` whose
    /// resolution was persisted. Rounds with no gate card, no resolution, or a deleted card are
    /// omitted.
    pub async fn stage2_round_decisions(
        &self,
        brief_id: &str,
    ) -> Result<std::collections::HashMap<u32, String>> {
        let rows = sqlx::query(
            "SELECT round, resolution_json FROM attention_cards \
             WHERE brief_id = ? AND kind = ? AND round IS NOT NULL AND resolution_json IS NOT NULL \
             ORDER BY created_at_ms ASC, rowid ASC",
        )
        .bind(brief_id)
        .bind(wire(
            &panel_protocol::domain::AttentionKind::Stage2SpecGate,
            "attention_cards.kind",
        )?)
        .fetch_all(&self.pool)
        .await?;
        let mut decisions = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let round = row.get::<i64, _>("round").max(0) as u32;
            let raw: String = row.get("resolution_json");
            let resolution: AttentionResolution =
                json_column("attention_cards.resolution_json", &raw)?;
            if let Some(option_id) = resolution.chosen_option_id {
                decisions.insert(round, option_id);
            }
        }
        Ok(decisions)
    }

    /// Insert an `Open` attention card.
    ///
    /// `payload_json` carries the whole M1 [`AttentionCard`], so the Web API can render the
    /// question, its options and its priority factors without a join; the typed columns beside it
    /// are what the inbox ranks and filters on.
    ///
    /// A card that belongs to a state change is inserted through
    /// [`Self::complete_stage2_comparison`] / [`Self::begin_stage2_degradation`] instead, so the
    /// card and the state it reports cannot land apart.
    pub async fn insert_attention_card(&self, card: &AttentionCard) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        insert_attention_card_tx(&mut tx, card).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Load one attention card, or `None` when the identifier is unknown.
    pub async fn attention_card(&self, card_id: &str) -> Result<Option<AttentionCard>> {
        let row = sqlx::query(
            "SELECT payload_json, status, resolved_at_ms FROM attention_cards WHERE card_id = ?",
        )
        .bind(card_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(card_from_row).transpose()
    }

    /// Every attention card of one Stage 2 round, oldest first.
    pub async fn attention_cards(&self, brief_id: &str, round: u32) -> Result<Vec<AttentionCard>> {
        let rows = sqlx::query(
            "SELECT payload_json, status, resolved_at_ms FROM attention_cards \
             WHERE brief_id = ? AND round = ? ORDER BY created_at_ms ASC, card_id ASC",
        )
        .bind(brief_id)
        .bind(i64::from(round))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(card_from_row).collect()
    }

    /// Mark the resolution's card `Resolved`. Returns whether it was still `Open`.
    ///
    /// The card is named by the resolution itself ([`AttentionResolution::card_id`]), so a caller
    /// cannot close one card while recording the answer on another.
    pub async fn resolve_attention_card(
        &self,
        resolution: &AttentionResolution,
        resolved_at_ms: i64,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let resolved = resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await?;
        if !resolved {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Mark every `Open` card of one Stage 2 round `Superseded`; returns how many.
    ///
    /// This is the `round + 1` cleanup rule from `GLOSSARY.md` §2: a decision request that belongs
    /// to an obsolete round must leave the Attention Inbox the moment the new round starts, so no
    /// Commander ever decides a stale package.
    pub async fn supersede_attention_cards(
        &self,
        brief_id: &str,
        round: u32,
        resolved_at_ms: i64,
    ) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let superseded =
            supersede_attention_cards_tx(&mut tx, brief_id, round, resolved_at_ms).await?;
        tx.commit().await?;
        Ok(superseded)
    }

    /// Supersede any open Stage 2 cards (`stage2_grill` or `stage2_spec_gate`) for `brief_id`.
    pub async fn supersede_brief_stage2_cards(&self, brief_id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE attention_cards SET status = 'superseded' \
             WHERE brief_id = ? AND status = 'open' AND kind IN ('stage2_grill', 'stage2_spec_gate')",
        )
        .bind(brief_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Supersede one open card by id (Ticket 05): a stale cold-resume card on a brief that
    /// already left `Implement` must leave the inbox idempotently instead of erroring.
    /// Returns `true` if the card was `Open` and is now `Superseded`, `false` if it was
    /// already closed (its resolution is kept).
    pub async fn supersede_open_attention_card(
        &self,
        card_id: &str,
        resolved_at_ms: i64,
    ) -> Result<bool> {
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let superseded_wire = wire(&AttentionStatus::Superseded, "attention_cards.status")?;
        let result = sqlx::query(
            "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
             WHERE card_id = ? AND status = ?",
        )
        .bind(&superseded_wire)
        .bind(resolved_at_ms)
        .bind(card_id)
        .bind(&open_wire)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Supersede every `Open` `stage3_cold_resume` recovery card of one brief
    /// (`DegradedRecovery` carrying the cold-resume option), leaving fallback Stage 3 pause
    /// cards (`Stage3BlockedQuestion`) alone.
    ///
    /// A sealed Stage 3 ledger (`state: complete`) proves the recovery cards wrong — Stage 3
    /// is not lost and will not be cold-resumed — but the run's session stays alive until
    /// sign-off, so a pause card may still carry a live question (`ADR-0021`, parent spec
    /// `.scratch` §2 decision 5). Already-`Resolved` cards keep their resolution, other briefs
    /// are untouched, and the read and the write share one transaction so the caller's
    /// `AttentionCardSuperseded` events cannot drift from the persisted state. Returns the
    /// `card_id`s that actually closed.
    pub async fn supersede_brief_stage3_recovery_cards(
        &self,
        brief_id: &str,
        resolved_at_ms: i64,
    ) -> Result<Vec<String>> {
        self.supersede_brief_stage3_cards_tx(brief_id, resolved_at_ms, false)
            .await
    }

    /// Supersede all stale Stage 3 cards of one brief in the sign-off gesture: every `Open`
    /// `stage3_cold_resume` recovery card and every fallback Stage 3 pause card
    /// (`Stage3BlockedQuestion`) — homogeneous cards close together.
    ///
    /// This is the manual-sign-off closure from the parent spec §2 decision 5 / §5: entering
    /// `Accept` ends Stage 3 for the brief, so every Stage 3 card outlives its purpose at once.
    /// Same guarantees as [`Db::supersede_brief_stage3_recovery_cards`].
    pub async fn supersede_brief_stage3_stale_cards(
        &self,
        brief_id: &str,
        resolved_at_ms: i64,
    ) -> Result<Vec<String>> {
        self.supersede_brief_stage3_cards_tx(brief_id, resolved_at_ms, true)
            .await
    }

    /// Shared closure body: read this brief's `Open` cards, pick the stale Stage 3 ones
    /// (recovery-only unless `include_pause_cards`), and supersede them in one transaction.
    async fn supersede_brief_stage3_cards_tx(
        &self,
        brief_id: &str,
        resolved_at_ms: i64,
        include_pause_cards: bool,
    ) -> Result<Vec<String>> {
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let superseded_wire = wire(&AttentionStatus::Superseded, "attention_cards.status")?;
        let recovery_wire = wire(&AttentionKind::DegradedRecovery, "attention_cards.kind")?;
        let question_wire = wire(
            &AttentionKind::Stage3BlockedQuestion,
            "attention_cards.kind",
        )?;

        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT card_id, payload_json, status, resolved_at_ms, kind FROM attention_cards \
             WHERE brief_id = ? AND status = ? ORDER BY created_at_ms ASC, card_id ASC",
        )
        .bind(brief_id)
        .bind(&open_wire)
        .fetch_all(&mut *tx)
        .await?;

        let stale_ids: Vec<String> = rows
            .iter()
            .filter_map(|row| {
                let kind: String = row.get("kind");
                if kind == question_wire {
                    return include_pause_cards.then(|| row.get::<String, _>("card_id"));
                }
                if kind == recovery_wire {
                    // `DegradedRecovery` is shared with solution-mcp recovery cards; only the
                    // ones the Stage 3 recovery path opened carry the cold-resume option. A
                    // payload that no longer parses is skipped loudly rather than silently:
                    // such a card stays open for a human to look at.
                    return match card_from_row(row) {
                        Ok(card) => {
                            if card
                                .options
                                .iter()
                                .any(|opt| opt.option_id == CARD_OPTION_STAGE3_COLD_RESUME)
                            {
                                Some(card.card_id)
                            } else {
                                None
                            }
                        }
                        Err(err) => {
                            eprintln!(
                                "panel-hub: skipping a `DegradedRecovery` card with an \
                                 unparseable payload while superseding stale Stage 3 cards: {err}"
                            );
                            None
                        }
                    };
                }
                None
            })
            .collect();

        for card_id in &stale_ids {
            sqlx::query(
                "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
                 WHERE card_id = ? AND status = ?",
            )
            .bind(&superseded_wire)
            .bind(resolved_at_ms)
            .bind(card_id)
            .bind(&open_wire)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(stale_ids)
    }

    /// Supersede all `Open` cards for `session_id` matching any of `kinds`, returning their `card_id`s.
    pub async fn supersede_session_cards(
        &self,
        session_id: &str,
        kinds: &[AttentionKind],
        resolved_at_ms: i64,
    ) -> Result<Vec<String>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let superseded_wire = wire(&AttentionStatus::Superseded, "attention_cards.status")?;
        let kind_wires: Vec<String> = kinds
            .iter()
            .map(|k| wire(k, "attention_cards.kind"))
            .collect::<Result<Vec<_>>>()?;

        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT card_id, kind FROM attention_cards WHERE session_id = ? AND status = ?",
        )
        .bind(session_id)
        .bind(&open_wire)
        .fetch_all(&mut *tx)
        .await?;

        let matching_ids: Vec<String> = rows
            .into_iter()
            .filter_map(|row| {
                let kind: String = row.get("kind");
                if kind_wires.iter().any(|k| k == &kind) {
                    Some(row.get::<String, _>("card_id"))
                } else {
                    None
                }
            })
            .collect();

        for card_id in &matching_ids {
            sqlx::query(
                "UPDATE attention_cards SET status = ?, resolved_at_ms = ? WHERE card_id = ? AND status = ?",
            )
            .bind(&superseded_wire)
            .bind(resolved_at_ms)
            .bind(card_id)
            .bind(&open_wire)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(matching_ids)
    }

    /// Return `Open` cards for `session_id` matching any of `kinds`.
    pub async fn open_cards_for_session(
        &self,
        session_id: &str,
        kinds: &[AttentionKind],
    ) -> Result<Vec<AttentionCard>> {
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let kind_wires: Vec<String> = kinds
            .iter()
            .map(|k| wire(k, "attention_cards.kind"))
            .collect::<Result<Vec<_>>>()?;
        let rows = sqlx::query(
            "SELECT payload_json, status, resolved_at_ms, kind FROM attention_cards \
             WHERE session_id = ? AND status = ? ORDER BY created_at_ms ASC, card_id ASC",
        )
        .bind(session_id)
        .bind(&open_wire)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::new();
        for row in rows {
            let kind: String = row.get("kind");
            if kind_wires.is_empty() || kind_wires.iter().any(|k| k == &kind) {
                out.push(card_from_row(&row)?);
            }
        }
        Ok(out)
    }

    /// Replace any `Open` `WorktreeCleanupFailed` alert card for `(project_id, brief_id)` with
    /// `card`, storing `targets` verbatim for retry dispatch. Returns superseded card IDs.
    pub async fn replace_worktree_cleanup_failed_card(
        &self,
        project_id: &str,
        brief_id: Option<&str>,
        card: &AttentionCard,
        targets: &WorktreeCleanupTargets,
        superseded_at_ms: i64,
    ) -> Result<Vec<String>> {
        let mut tx = self.pool.begin().await?;
        let kind_wire = wire(
            &AttentionKind::WorktreeCleanupFailed,
            "attention_cards.kind",
        )?;
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let superseded_wire = wire(&AttentionStatus::Superseded, "attention_cards.status")?;

        let superseded_ids: Vec<String> = match brief_id {
            Some(brief_id) => {
                sqlx::query_scalar(
                    "SELECT card_id FROM attention_cards \
                     WHERE project_id = ? AND brief_id = ? AND kind = ? AND status = ? \
                     ORDER BY created_at_ms ASC, card_id ASC",
                )
                .bind(project_id)
                .bind(brief_id)
                .bind(&kind_wire)
                .bind(&open_wire)
                .fetch_all(&mut *tx)
                .await?
            }
            None => {
                sqlx::query_scalar(
                    "SELECT card_id FROM attention_cards \
                     WHERE project_id = ? AND brief_id IS NULL AND kind = ? AND status = ? \
                     ORDER BY created_at_ms ASC, card_id ASC",
                )
                .bind(project_id)
                .bind(&kind_wire)
                .bind(&open_wire)
                .fetch_all(&mut *tx)
                .await?
            }
        };

        if !superseded_ids.is_empty() {
            match brief_id {
                Some(brief_id) => {
                    sqlx::query(
                        "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
                         WHERE project_id = ? AND brief_id = ? AND kind = ? AND status = ?",
                    )
                    .bind(&superseded_wire)
                    .bind(superseded_at_ms)
                    .bind(project_id)
                    .bind(brief_id)
                    .bind(&kind_wire)
                    .bind(&open_wire)
                    .execute(&mut *tx)
                    .await?;
                }
                None => {
                    sqlx::query(
                        "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
                         WHERE project_id = ? AND brief_id IS NULL AND kind = ? AND status = ?",
                    )
                    .bind(&superseded_wire)
                    .bind(superseded_at_ms)
                    .bind(project_id)
                    .bind(&kind_wire)
                    .bind(&open_wire)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }

        insert_attention_card_tx(&mut tx, card).await?;
        let targets_json = serde_json::to_string(targets).map_err(|source| DbError::Json {
            column: "attention_cards.worktree_cleanup_targets_json",
            source,
        })?;
        sqlx::query(
            "UPDATE attention_cards SET worktree_cleanup_targets_json = ? WHERE card_id = ?",
        )
        .bind(targets_json)
        .bind(&card.card_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(superseded_ids)
    }

    /// Load the verbatim cleanup targets persisted for a `WorktreeCleanupFailed` card.
    pub async fn worktree_cleanup_targets(&self, card_id: &str) -> Result<WorktreeCleanupTargets> {
        let json: Option<String> = sqlx::query_scalar(
            "SELECT worktree_cleanup_targets_json FROM attention_cards WHERE card_id = ?",
        )
        .bind(card_id)
        .fetch_optional(&self.pool)
        .await?
        .flatten();
        match json {
            Some(raw) => json_column("attention_cards.worktree_cleanup_targets_json", &raw),
            None => Ok(WorktreeCleanupTargets::default()),
        }
    }

    /// Delete an attention card by `card_id`; returns whether a row was removed.
    pub async fn delete_attention_card(&self, card_id: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM attention_cards WHERE card_id = ?")
            .bind(card_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    // -- The Attention Inbox: every open card, ranked live ---------------------

    /// Every `Open` attention card, whatever project or round it belongs to.
    ///
    /// The inbox ranks what this returns; a decided or superseded card is never in it, which is
    /// what makes `GET /api/v1/attention-inbox` "only `Open` cards" by construction rather than by
    /// the handler filtering. The stored `priority_score`/`batch_group_id` columns are the
    /// create-time values: the ranking is recomputed on every read (it depends on how long a card has
    /// waited), so it is never written back and a read never writes.
    pub async fn open_attention_cards(&self) -> Result<Vec<AttentionCard>> {
        let rows = sqlx::query(
            "SELECT payload_json, status, resolved_at_ms FROM attention_cards \
             WHERE status = ? ORDER BY created_at_ms ASC, card_id ASC",
        )
        .bind(wire(&AttentionStatus::Open, "attention_cards.status")?)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(card_from_row).collect()
    }

    /// Every attention card of one requirement, whatever round or status, oldest first.
    ///
    /// Used to report the cards a decision superseded: a `round + 1` advance retires the previous
    /// round's gate, and the Web console has to learn that without polling.
    pub async fn brief_attention_cards(&self, brief_id: &str) -> Result<Vec<AttentionCard>> {
        let rows = sqlx::query(
            "SELECT payload_json, status, resolved_at_ms FROM attention_cards \
             WHERE brief_id = ? ORDER BY created_at_ms ASC, card_id ASC",
        )
        .bind(brief_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(card_from_row).collect()
    }

    /// Resolve every card of one Commander gesture in one transaction, resuming the tickets those
    /// answers unblock.
    ///
    /// A Quick Batch is one gesture, so it is one write: either the whole batch lands or none of it
    /// does. One card is the same code path with one element, which is why the single-card route and
    /// the batch share it. A card another driver resolved first is simply not counted.
    ///
    /// `resumes` are the `Blocked → Running` transitions those answers imply
    /// ([`TicketTransition::resume`]). That edge is the Hub's own: no Worker report ever carries it,
    /// because the asking session either continues in place or has already ended — so a Hub that
    /// only recorded the answer would leave the row `Blocked` for good, and every later report of
    /// that ticket would be dropped against a status the Worker had already left. The transition is
    /// a compare-and-set, so a ticket another driver already resumed (or one that moved on) is
    /// simply not reported as resumed — and the caller re-dispatches only what actually moved.
    ///
    /// Returns how many cards were still `Open`, and which tickets actually moved back to `Running`.
    pub async fn resolve_attention_cards_resuming_tickets(
        &self,
        resolutions: &[AttentionResolution],
        resolved_at_ms: i64,
        resumes: &[TicketTransition<'_>],
    ) -> Result<(u64, Vec<ResumedTicket>)> {
        let mut tx = self.pool.begin().await?;
        let mut resolved = 0;
        for resolution in resolutions {
            if resolve_attention_card_tx(&mut tx, resolution, resolved_at_ms).await? {
                resolved += 1;
            }
        }
        let mut resumed = Vec::with_capacity(resumes.len());
        for resume in resumes {
            if transition_ticket_tx(&mut tx, resume).await? {
                resumed.push(ResumedTicket {
                    brief_id: resume.brief_id.to_string(),
                    ticket_id: resume.ticket_id.to_string(),
                });
            }
        }
        tx.commit().await?;
        Ok((resolved, resumed))
    }

    // -- Stage 3: the frozen ticket graph -------------------------------------

    /// Freeze an approved Stage 2 spec into its Stage 3 ticket graph, in one transaction.
    ///
    /// Approval means four things at once, and a Hub that recorded three of them would be stuck:
    /// the brief reaches [`Stage2SubState::SpecFrozen`], the project advances to
    /// [`WorkflowStage::Implement`], every ticket of the accepted `TicketDAGDraft` exists, and the
    /// Commander's card is closed. The brief write is a compare-and-set on
    /// `(stage2_substate, active_round)` so a re-delivered approval loses to the first one instead of
    /// instantiating a second graph.
    ///
    /// The callers apply the M1 guards (`Stage2SubState::can_transition_to`,
    /// `WorkflowStage::can_transition_to`) before calling in; the `WHERE` clauses below narrow to the
    /// same edges so a write that skipped the guard still cannot land an illegal transition.
    pub async fn freeze_stage2_spec(&self, freeze: Stage2Freeze<'_>) -> Result<bool> {
        let draft_json = serde_json::to_string(freeze.draft).map_err(|source| DbError::Json {
            column: "briefs.frozen_spec_json",
            source,
        })?;

        let mut tx = self.pool.begin().await?;
        let frozen = sqlx::query(
            "UPDATE briefs SET stage2_substate = ?, frozen_spec_json = ? \
             WHERE brief_id = ? AND stage2_substate = ? AND active_round = ?",
        )
        .bind(wire(&Stage2SubState::SpecFrozen, "briefs.stage2_substate")?)
        .bind(draft_json)
        .bind(freeze.brief_id)
        .bind(wire(
            &Stage2SubState::WaitDecision,
            "briefs.stage2_substate",
        )?)
        .bind(i64::from(freeze.round))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !frozen {
            tx.rollback().await?;
            return Ok(false);
        }

        sqlx::query("UPDATE projects SET current_stage = ? WHERE project_id = ?")
            .bind(wire(&WorkflowStage::Implement, "projects.current_stage")?)
            .bind(freeze.project_id)
            .execute(&mut *tx)
            .await?;

        for spec in freeze.tickets {
            let depends_on_json =
                serde_json::to_string(&spec.depends_on).map_err(|source| DbError::Json {
                    column: "tickets.depends_on_json",
                    source,
                })?;
            let spec_json = serde_json::to_string(spec).map_err(|source| DbError::Json {
                column: "tickets.spec_json",
                source,
            })?;
            sqlx::query(
                "INSERT INTO tickets \
                 (ticket_id, brief_id, depends_on_json, spec_json, status, retry_count, \
                  verify_report_json, integration_commit_sha, landed_at_ms) \
                 VALUES (?, ?, ?, ?, ?, 0, NULL, NULL, NULL)",
            )
            .bind(&spec.ticket_id)
            .bind(freeze.brief_id)
            .bind(depends_on_json)
            .bind(spec_json)
            .bind(wire(&TicketStatus::Pending, "tickets.status")?)
            .execute(&mut *tx)
            .await?;
        }

        resolve_attention_card_tx(&mut tx, freeze.resolution, freeze.resolved_at_ms).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Every ticket of one requirement, in the order the DAG declared them.
    ///
    /// Declaration order is the draft's own order, which is what makes "roots first" and "the
    /// integration head is the last ticket that landed" deterministic.
    pub async fn tickets(&self, brief_id: &str) -> Result<Vec<TicketRow>> {
        let rows = sqlx::query(
            "SELECT ticket_id, brief_id, depends_on_json, spec_json, status, retry_count, \
                    verify_report_json, integration_commit_sha, landed_at_ms \
             FROM tickets WHERE brief_id = ? ORDER BY rowid ASC",
        )
        .bind(brief_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(ticket_row_from_row).collect()
    }

    /// One ticket of one requirement.
    pub async fn ticket(&self, brief_id: &str, ticket_id: &str) -> Result<Option<TicketRow>> {
        let row = sqlx::query(
            "SELECT ticket_id, brief_id, depends_on_json, spec_json, status, retry_count, \
                    verify_report_json, integration_commit_sha, landed_at_ms \
             FROM tickets WHERE brief_id = ? AND ticket_id = ?",
        )
        .bind(brief_id)
        .bind(ticket_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(ticket_row_from_row).transpose()
    }

    /// Every ticket carrying `ticket_id`, across requirements.
    ///
    /// `Stage 3` events (`TicketSucceeded`, `TicketStatusChanged`, `TicketFailed`) name a ticket but
    /// no brief — the Worker implements one ticket at a time — and `tickets` is keyed by
    /// `(brief_id, ticket_id)`, so the scheduler resolves the event against these rows and picks
    /// the one whose status the event claims to leave.
    pub async fn tickets_by_id(&self, ticket_id: &str) -> Result<Vec<TicketRow>> {
        let rows = sqlx::query(
            "SELECT ticket_id, brief_id, depends_on_json, spec_json, status, retry_count, \
                    verify_report_json, integration_commit_sha, landed_at_ms \
             FROM tickets WHERE ticket_id = ? ORDER BY brief_id ASC",
        )
        .bind(ticket_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(ticket_row_from_row).collect()
    }

    /// Apply one ticket status change as a compare-and-set; `false` means the row had moved on.
    ///
    /// `verify_report_json`, `integration_commit_sha` and `retry_count` are only overwritten when the
    /// caller has a new value, so a Phase A report survives the later Phase B transition of the same
    /// ticket and a replayed report cannot reset a repair count the Hub already recorded.
    pub async fn transition_ticket(&self, transition: TicketTransition<'_>) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let moved = transition_ticket_tx(&mut tx, &transition).await?;
        tx.commit().await?;
        Ok(moved)
    }

    /// Move `ticket_ids` from `Pending` to `Ready` in one transaction, returning the ones that
    /// actually moved.
    ///
    /// Two concurrent `TicketSucceeded` events (T2 and T3 both unlocking T4) can both decide T4 is
    /// dispatchable; the compare-and-set on `Pending` is what makes exactly one of them dispatch it.
    ///
    /// The caller applies `TicketStatus::can_transition_to(Ready)` to every ticket it names — the
    /// scheduler's topological step does — and the `WHERE status = 'pending'` below narrows to the
    /// same edge, so this remains the storage half of a guarded transition rather than a second
    /// transition matrix.
    pub async fn mark_tickets_ready(
        &self,
        brief_id: &str,
        ticket_ids: &[String],
    ) -> Result<Vec<String>> {
        if ticket_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await?;
        let mut moved = Vec::with_capacity(ticket_ids.len());
        for ticket_id in ticket_ids {
            let affected = sqlx::query(
                "UPDATE tickets SET status = ? \
                 WHERE brief_id = ? AND ticket_id = ? AND status = ?",
            )
            .bind(wire(&TicketStatus::Ready, "tickets.status")?)
            .bind(brief_id)
            .bind(ticket_id)
            .bind(wire(&TicketStatus::Pending, "tickets.status")?)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if affected > 0 {
                moved.push(ticket_id.clone());
            }
        }
        tx.commit().await?;
        Ok(moved)
    }

    // -- Stage 4: acceptance --------------------------------------------------

    /// Record a Stage 4 acceptance: the project advances to `Accept`, the sanitized bundle is
    /// stored, and the `Stage4SignOff` card opens — in one transaction.
    ///
    /// The project write is a compare-and-set on the stage it must still be in, so a re-uploaded
    /// `AcceptanceBundle` (the Worker retries its batch) opens exactly one sign-off card.
    pub async fn enter_accept_stage(&self, accept: EnterAcceptStage<'_>) -> Result<bool> {
        let bundle_json = serde_json::to_string(accept.bundle).map_err(|source| DbError::Json {
            column: "briefs.acceptance_bundle_json",
            source,
        })?;

        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query(
            "UPDATE projects SET current_stage = ? WHERE project_id = ? AND current_stage = ?",
        )
        .bind(wire(&accept.next, "projects.current_stage")?)
        .bind(accept.project_id)
        .bind(wire(&accept.expected, "projects.current_stage")?)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if !advanced {
            tx.rollback().await?;
            return Ok(false);
        }

        sqlx::query("UPDATE briefs SET acceptance_bundle_json = ? WHERE brief_id = ?")
            .bind(bundle_json)
            .bind(accept.brief_id)
            .execute(&mut *tx)
            .await?;

        insert_attention_card_tx(&mut tx, accept.card).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The sanitized sign-off package a Worker uploaded for `brief_id`, if it has.
    pub async fn acceptance_bundle(&self, brief_id: &str) -> Result<Option<AcceptanceBundle>> {
        let row = sqlx::query("SELECT acceptance_bundle_json FROM briefs WHERE brief_id = ?")
            .bind(brief_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        optional_json_column(
            "briefs.acceptance_bundle_json",
            row.get("acceptance_bundle_json"),
        )
    }

    /// One ticket-02 re-sign-off to apply as a single transaction: the re-offered bundle with a
    /// changed head replaces `briefs.acceptance_bundle_json`, every `Open` `Stage4SignOff` card
    /// of the brief is superseded, and the new sign-off card opens in the same commit. Returns
    /// the `card_id`s that actually left the inbox.
    pub async fn replace_acceptance_bundle(
        &self,
        bundle: &AcceptanceBundle,
        card: &AttentionCard,
        superseded_at_ms: i64,
    ) -> Result<Vec<String>> {
        let bundle_json = serde_json::to_string(bundle).map_err(|source| DbError::Json {
            column: "briefs.acceptance_bundle_json",
            source,
        })?;
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let superseded_wire = wire(&AttentionStatus::Superseded, "attention_cards.status")?;
        let signoff_wire = wire(&AttentionKind::Stage4SignOff, "attention_cards.kind")?;

        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE briefs SET acceptance_bundle_json = ? WHERE brief_id = ?")
            .bind(bundle_json)
            .bind(&bundle.brief_id)
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(
            "SELECT card_id FROM attention_cards \
             WHERE brief_id = ? AND status = ? AND kind = ?",
        )
        .bind(&bundle.brief_id)
        .bind(&open_wire)
        .bind(&signoff_wire)
        .fetch_all(&mut *tx)
        .await?;
        let superseded_ids: Vec<String> = rows
            .iter()
            .map(|row| row.get::<String, _>("card_id"))
            .collect();
        for card_id in &superseded_ids {
            sqlx::query(
                "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
                 WHERE card_id = ? AND status = ?",
            )
            .bind(&superseded_wire)
            .bind(superseded_at_ms)
            .bind(card_id)
            .bind(&open_wire)
            .execute(&mut *tx)
            .await?;
        }
        insert_attention_card_tx(&mut tx, card).await?;
        tx.commit().await?;
        Ok(superseded_ids)
    }

    /// Replace every `Open` `Stage4SignOff` card of `brief_id` with `card` in one transaction.
    ///
    /// A Stage 4 conflict card supersedes any still-open sign-off card (and any earlier open
    /// conflict card) for the same brief without touching `briefs.acceptance_bundle_json`, which
    /// a ticket-01 preflight conflict may not have written yet. Returns the `card_id`s that left
    /// the inbox.
    pub async fn replace_stage4_sign_off_card(
        &self,
        brief_id: &str,
        card: &AttentionCard,
        superseded_at_ms: i64,
    ) -> Result<Vec<String>> {
        let open_wire = wire(&AttentionStatus::Open, "attention_cards.status")?;
        let superseded_wire = wire(&AttentionStatus::Superseded, "attention_cards.status")?;
        let signoff_wire = wire(&AttentionKind::Stage4SignOff, "attention_cards.kind")?;

        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT card_id FROM attention_cards \
             WHERE brief_id = ? AND status = ? AND kind = ?",
        )
        .bind(brief_id)
        .bind(&open_wire)
        .bind(&signoff_wire)
        .fetch_all(&mut *tx)
        .await?;
        let superseded_ids: Vec<String> = rows
            .iter()
            .map(|row| row.get::<String, _>("card_id"))
            .collect();
        for card_id in &superseded_ids {
            sqlx::query(
                "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
                 WHERE card_id = ? AND status = ?",
            )
            .bind(&superseded_wire)
            .bind(superseded_at_ms)
            .bind(card_id)
            .bind(&open_wire)
            .execute(&mut *tx)
            .await?;
        }
        insert_attention_card_tx(&mut tx, card).await?;
        tx.commit().await?;
        Ok(superseded_ids)
    }

    /// The frozen `TicketDAGDraft` persisted on `briefs.frozen_spec_json`, if any.
    pub async fn frozen_spec(&self, brief_id: &str) -> Result<Option<TicketDAGDraft>> {
        let row = sqlx::query("SELECT frozen_spec_json FROM briefs WHERE brief_id = ?")
            .bind(brief_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        optional_json_column("briefs.frozen_spec_json", row.get("frozen_spec_json"))
    }

    /// Persist the latest `ImplementFlowLedgerSnapshot` on `briefs`.
    pub async fn save_implement_flow_ledger(
        &self,
        brief_id: &str,
        snapshot: &ImplementFlowLedgerSnapshot,
    ) -> Result<bool> {
        let json = serde_json::to_string(snapshot).map_err(|source| DbError::Json {
            column: "briefs.implement_flow_ledger_json",
            source,
        })?;
        let rows =
            sqlx::query("UPDATE briefs SET implement_flow_ledger_json = ? WHERE brief_id = ?")
                .bind(json)
                .bind(brief_id)
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(rows > 0)
    }

    /// Load the persisted `ImplementFlowLedgerSnapshot` for `brief_id`, if any.
    pub async fn implement_flow_ledger(
        &self,
        brief_id: &str,
    ) -> Result<Option<ImplementFlowLedgerSnapshot>> {
        let row = sqlx::query("SELECT implement_flow_ledger_json FROM briefs WHERE brief_id = ?")
            .bind(brief_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        optional_json_column(
            "briefs.implement_flow_ledger_json",
            row.get("implement_flow_ledger_json"),
        )
    }

    /// Persist (idempotently) a `SpecQueryResult` for `result.brief_id`.
    pub async fn upsert_spec_query_result(&self, result: &SpecQueryResult) -> Result<()> {
        let cited_files_json =
            serde_json::to_string(&result.cited_files).map_err(|source| DbError::Json {
                column: "spec_queries.cited_files_json",
                source,
            })?;
        sqlx::query(
            "INSERT INTO spec_queries \
             (query_id, brief_id, question, answer, cited_files_json, answered_at_ms, error) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(query_id) DO UPDATE SET \
                 question = excluded.question, \
                 answer = excluded.answer, \
                 cited_files_json = excluded.cited_files_json, \
                 answered_at_ms = excluded.answered_at_ms, \
                 error = excluded.error",
        )
        .bind(&result.query_id)
        .bind(&result.brief_id)
        .bind(&result.question)
        .bind(&result.answer)
        .bind(cited_files_json)
        .bind(result.answered_at_ms)
        .bind(&result.error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// All persisted `SpecQueryResult` entries for `brief_id`, oldest first.
    pub async fn spec_queries(&self, brief_id: &str) -> Result<Vec<SpecQueryResult>> {
        let rows = sqlx::query(
            "SELECT query_id, brief_id, question, answer, cited_files_json, answered_at_ms, error \
             FROM spec_queries WHERE brief_id = ? ORDER BY answered_at_ms ASC, query_id ASC",
        )
        .bind(brief_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let cited_files_json: String = row.get("cited_files_json");
                let cited_files = json_column("spec_queries.cited_files_json", &cited_files_json)?;
                Ok(SpecQueryResult {
                    query_id: row.get("query_id"),
                    brief_id: row.get("brief_id"),
                    question: row.get("question"),
                    answer: row.get("answer"),
                    cited_files,
                    answered_at_ms: row.get("answered_at_ms"),
                    error: row.get("error"),
                })
            })
            .collect()
    }
}

/// Insert one attention card inside `tx`.
async fn insert_attention_card_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    card: &AttentionCard,
) -> Result<()> {
    let payload_json = serde_json::to_string(card).map_err(|source| DbError::Json {
        column: "attention_cards.payload_json",
        source,
    })?;
    sqlx::query(
        "INSERT INTO attention_cards \
         (card_id, project_id, brief_id, round, ticket_id, session_id, kind, tier, \
          downstream_blocked_count, priority_score, batch_group_id, payload_json, \
          resolution_json, status, created_at_ms, resolved_at_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, NULL)",
    )
    .bind(&card.card_id)
    .bind(&card.project_id)
    .bind(&card.brief_id)
    .bind(card.proposal_round.map(i64::from))
    .bind(&card.ticket_id)
    .bind(&card.session_id)
    .bind(wire(&card.kind, "attention_cards.kind")?)
    .bind(wire(&card.tier, "attention_cards.tier")?)
    .bind(i64::from(card.priority.downstream_blocked_count))
    .bind(card.priority_score)
    .bind(&card.batch_group_id)
    .bind(payload_json)
    .bind(wire(&card.status, "attention_cards.status")?)
    .bind(card.created_at_ms)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Mark `resolution`'s card `Resolved` inside `tx`; returns whether it was still `Open`.
async fn resolve_attention_card_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    resolution: &AttentionResolution,
    resolved_at_ms: i64,
) -> Result<bool> {
    let resolution_json = serde_json::to_string(resolution).map_err(|source| DbError::Json {
        column: "attention_cards.resolution_json",
        source,
    })?;
    let result = sqlx::query(
        "UPDATE attention_cards SET status = ?, resolution_json = ?, resolved_at_ms = ? \
         WHERE card_id = ? AND status = ?",
    )
    .bind(wire(&AttentionStatus::Resolved, "attention_cards.status")?)
    .bind(resolution_json)
    .bind(resolved_at_ms)
    .bind(&resolution.card_id)
    .bind(wire(&AttentionStatus::Open, "attention_cards.status")?)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Apply one ticket status change as a compare-and-set inside `tx`; `false` means it had moved on.
///
/// The `WHERE ... AND status = ?` is the storage half of [`TicketStatus::can_transition_to`]: the
/// caller applies the M1 guard, and this narrows the write to the same edge so a concurrent report
/// that already moved the row wins instead of being overwritten.
async fn transition_ticket_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    transition: &TicketTransition<'_>,
) -> Result<bool> {
    let verify_report_json = match transition.verify_report {
        Some(report) => Some(
            serde_json::to_string(report).map_err(|source| DbError::Json {
                column: "tickets.verify_report_json",
                source,
            })?,
        ),
        None => None,
    };
    // Landing is the one edge whose *instant* later reads depend on: the integration head is the
    // ticket that landed last, not the last one the DAG declared. The timestamp is stamped here
    // rather than threaded through `TicketTransition` so the shape every caller constructs stays as
    // it was, and `COALESCE` keeps the first landing time if the same edge is ever replayed.
    let landed_at_ms = matches!(transition.next, TicketStatus::Succeeded).then(crate::now_ms);
    let affected = sqlx::query(
        "UPDATE tickets SET status = ?, \
                verify_report_json = COALESCE(?, verify_report_json), \
                integration_commit_sha = COALESCE(?, integration_commit_sha), \
                retry_count = COALESCE(?, retry_count), \
                landed_at_ms = COALESCE(landed_at_ms, ?) \
         WHERE brief_id = ? AND ticket_id = ? AND status = ?",
    )
    .bind(wire(&transition.next, "tickets.status")?)
    .bind(verify_report_json)
    .bind(transition.integration_commit_sha)
    .bind(transition.retry_count.map(i64::from))
    .bind(landed_at_ms)
    .bind(transition.brief_id)
    .bind(transition.ticket_id)
    .bind(wire(&transition.expected, "tickets.status")?)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(affected > 0)
}

/// Mark every `Open` card of one round `Superseded` inside `tx`; returns how many.
async fn supersede_attention_cards_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    brief_id: &str,
    round: u32,
    resolved_at_ms: i64,
) -> Result<u64> {
    let result = sqlx::query(
        "UPDATE attention_cards SET status = ?, resolved_at_ms = ? \
         WHERE brief_id = ? AND round = ? AND status = ?",
    )
    .bind(wire(
        &AttentionStatus::Superseded,
        "attention_cards.status",
    )?)
    .bind(resolved_at_ms)
    .bind(brief_id)
    .bind(i64::from(round))
    .bind(wire(&AttentionStatus::Open, "attention_cards.status")?)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}

/// Serialise a protocol enum to the wire name its column stores.
///
/// The `panel-protocol` enums are the single source of truth for these spellings, so the Hub never
/// hard-codes `"worker_exploring"` in SQL. `column` is the real `table.column` the value is bound
/// for, so a failure names the field an operator can look at instead of a placeholder.
fn wire<T: serde::Serialize>(value: &T, column: &'static str) -> Result<String> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => Ok(name),
        Ok(other) => Err(DbError::CorruptState {
            column,
            value: other.to_string(),
        }),
        Err(source) => Err(DbError::Json { column, source }),
    }
}

/// Parse a stored wire name back into its protocol enum.
fn from_wire<T: serde::de::DeserializeOwned>(column: &'static str, value: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(value.to_string())).map_err(|_| {
        DbError::CorruptState {
            column,
            value: value.to_string(),
        }
    })
}

/// Parse a stored JSON column, naming the column in the error.
fn json_column<T: serde::de::DeserializeOwned>(column: &'static str, raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|source| DbError::Json { column, source })
}

/// Parse an optional JSON column.
fn optional_json_column<T: serde::de::DeserializeOwned>(
    column: &'static str,
    raw: Option<String>,
) -> Result<Option<T>> {
    match raw {
        Some(raw) => json_column(column, &raw).map(Some),
        None => Ok(None),
    }
}

fn agent_session_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<AgentSessionRow> {
    let agent_kind_raw: Option<String> = row.try_get("agent_kind").ok().flatten();
    let agent_kind = agent_kind_raw
        .as_deref()
        .map(|s| from_wire("agent_sessions.agent_kind", s))
        .transpose()?;
    Ok(AgentSessionRow {
        session_id: row.get("session_id"),
        worker_id: row.get("worker_id"),
        managed: row.get::<i64, _>("managed") != 0,
        state: from_wire("agent_sessions.state", &row.get::<String, _>("state"))?,
        active_tool: row.get("active_tool"),
        cwd: row.get("cwd"),
        reported_at_ms: row.get("reported_at_ms"),
        ended_at_ms: row.get("ended_at_ms"),
        agent_kind,
        session_label: row.try_get("session_label").ok().flatten(),
        tool_started_at_ms: row.try_get("tool_started_at_ms").ok().flatten(),
    })
}

fn project_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<ProjectRow> {
    Ok(ProjectRow {
        project_id: row.get("project_id"),
        name: row.get("name"),
        worker_id: row.get("worker_id"),
        current_stage: from_wire(
            "projects.current_stage",
            &row.get::<String, _>("current_stage"),
        )?,
        default_target_branch: row.get("default_target_branch"),
        baseline_facts: optional_json_column(
            "projects.baseline_facts_json",
            row.get("baseline_facts_json"),
        )?,
        baseline_commit_sha: row.get("baseline_commit_sha"),
        is_anonymous: row.try_get::<i64, _>("is_anonymous").unwrap_or(0) != 0,
    })
}

fn brief_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<BriefRow> {
    let requirement_json: String = row.get("requirement_json");
    let accepted_mode_raw: Option<String> = row.get("accepted_mode");
    let accepted_mode = accepted_mode_raw
        .as_deref()
        .map(|s| from_wire("briefs.accepted_mode", s))
        .transpose()?;
    Ok(BriefRow {
        brief_id: row.get("brief_id"),
        project_id: row.get("project_id"),
        requirement: json_column("briefs.requirement_json", &requirement_json)?,
        fast_track: row.get::<i64, _>("fast_track") != 0,
        stage2_substate: from_wire(
            "briefs.stage2_substate",
            &row.get::<String, _>("stage2_substate"),
        )?,
        active_round: row.get::<i64, _>("active_round").max(0) as u32,
        stage: from_wire("briefs.stage", &row.get::<String, _>("stage"))?,
        archived_at_ms: row.get("archived_at_ms"),
        accepted_at_ms: row.get("accepted_at_ms"),
        accepted_mode,
    })
}

fn round_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Stage2RoundRow> {
    Ok(Stage2RoundRow {
        brief_id: row.get("brief_id"),
        round: row.get::<i64, _>("round").max(0) as u32,
        head_commit_sha: row.get("head_commit_sha"),
        repo_facts: optional_json_column(
            "stage2_rounds.repo_facts_json",
            row.get("repo_facts_json"),
        )?,
        worker_proposal: optional_json_column(
            "stage2_rounds.worker_proposal_json",
            row.get("worker_proposal_json"),
        )?,
        mcp_task_id: row.get("mcp_task_id"),
        mcp_proposal: optional_json_column(
            "stage2_rounds.mcp_proposal_json",
            row.get("mcp_proposal_json"),
        )?,
        comparison_report: optional_json_column(
            "stage2_rounds.comparison_report_json",
            row.get("comparison_report_json"),
        )?,
        grill_round: row.get::<i64, _>("grill_round").max(1) as u32,
        grill_questions: optional_json_column::<Vec<OpenQuestion>>(
            "stage2_rounds.grill_questions_json",
            row.get("grill_questions_json"),
        )?
        .unwrap_or_default(),
        grill_ledger: optional_json_column(
            "stage2_rounds.grill_ledger_json",
            row.get("grill_ledger_json"),
        )?,
        domain_doc_draft: optional_json_column(
            "stage2_rounds.domain_doc_draft_json",
            row.get("domain_doc_draft_json"),
        )?,
        chat_turns: optional_json_column::<Vec<Stage2ChatTurn>>(
            "stage2_rounds.chat_turns_json",
            row.get("chat_turns_json"),
        )?
        .unwrap_or_default(),
        spec_snapshot: optional_json_column(
            "stage2_rounds.spec_snapshot_json",
            row.get("spec_snapshot_json"),
        )?,
    })
}

async fn load_chat_turns_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    brief_id: &str,
    round: u32,
) -> Result<Vec<Stage2ChatTurn>> {
    let existing_json: Option<String> = sqlx::query_scalar(
        "SELECT chat_turns_json FROM stage2_rounds WHERE brief_id = ? AND round = ?",
    )
    .bind(brief_id)
    .bind(i64::from(round))
    .fetch_optional(&mut **tx)
    .await?
    .flatten();
    Ok(optional_json_column("stage2_rounds.chat_turns_json", existing_json)?.unwrap_or_default())
}

async fn append_chat_turn_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    brief_id: &str,
    round: u32,
    role: Stage2ChatRole,
    content: String,
    created_at_ms: i64,
) -> Result<Vec<Stage2ChatTurn>> {
    let mut turns = load_chat_turns_tx(tx, brief_id, round).await?;
    let next_index = turns.iter().map(|t| t.turn_index).max().unwrap_or(0) + 1;
    turns.push(Stage2ChatTurn {
        turn_index: next_index,
        role,
        content,
        created_at_ms,
        rolled_back_paths: Vec::new(),
    });
    let turns_json = serde_json::to_string(&turns).map_err(|source| DbError::Json {
        column: "stage2_rounds.chat_turns_json",
        source,
    })?;
    sqlx::query("UPDATE stage2_rounds SET chat_turns_json = ? WHERE brief_id = ? AND round = ?")
        .bind(turns_json)
        .bind(brief_id)
        .bind(i64::from(round))
        .execute(&mut **tx)
        .await?;
    Ok(turns)
}

fn card_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<AttentionCard> {
    let payload_json: String = row.get("payload_json");
    let mut card: AttentionCard = json_column("attention_cards.payload_json", &payload_json)?;
    // The typed columns are the lifecycle truth: `payload_json` is the card as it was created.
    card.status = from_wire("attention_cards.status", &row.get::<String, _>("status"))?;
    card.resolved_at_ms = row.get("resolved_at_ms");
    Ok(card)
}

fn ticket_row_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<TicketRow> {
    let depends_on_json: String = row.get("depends_on_json");
    let spec_json: String = row.get("spec_json");
    Ok(TicketRow {
        brief_id: row.get("brief_id"),
        ticket_id: row.get("ticket_id"),
        depends_on: json_column("tickets.depends_on_json", &depends_on_json)?,
        spec: json_column("tickets.spec_json", &spec_json)?,
        status: from_wire("tickets.status", &row.get::<String, _>("status"))?,
        retry_count: row.get::<i64, _>("retry_count").max(0) as u32,
        verify_report: optional_json_column(
            "tickets.verify_report_json",
            row.get("verify_report_json"),
        )?,
        integration_commit_sha: row.get("integration_commit_sha"),
        landed_at_ms: row.get("landed_at_ms"),
    })
}

fn worker_from_row(row: &sqlx::sqlite::SqliteRow) -> WorkerRow {
    WorkerRow {
        worker_id: row.get("worker_id"),
        name: row.get("name"),
        token_sha256: row.get("token_sha256"),
        last_seen_at_ms: row.get("last_seen_at_ms"),
        last_ack_seq_id: row.get("last_ack_seq_id"),
        status: row.get("status"),
        revoked_at_ms: row.get("revoked_at_ms"),
    }
}

fn outbox_from_row(row: &sqlx::sqlite::SqliteRow) -> OutboxCommandRow {
    OutboxCommandRow {
        cmd_id: row.get("cmd_id"),
        worker_id: row.get("worker_id"),
        project_id: row.get("project_id"),
        seq_id: row.get("seq_id"),
        payload_json: row.get("payload_json"),
        created_at_ms: row.get("created_at_ms"),
        dispatched_at_ms: row.get("dispatched_at_ms"),
        acked_at_ms: row.get("acked_at_ms"),
    }
}

/// Refuse a statement that would bind work to a revoked Worker, inside `tx`.
///
/// An absent `workers` row is deliberately *not* an error here: the foreign key on the write is the
/// authority for "no such Worker", and this guard only answers the question the FK cannot — is this
/// Worker still live? Checking inside the caller's transaction means a concurrent revoke cannot slip
/// between the check and the write.
async fn ensure_worker_live_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    worker_id: &str,
) -> Result<()> {
    let revoked: Option<Option<i64>> =
        sqlx::query_scalar("SELECT revoked_at_ms FROM workers WHERE worker_id = ?")
            .bind(worker_id)
            .fetch_optional(&mut **tx)
            .await?;
    match revoked {
        Some(Some(_)) => Err(DbError::WorkerRevoked {
            worker_id: worker_id.to_string(),
        }),
        Some(None) | None => Ok(()),
    }
}

/// Upgrade a deferred SQLite transaction to a write transaction before reading.
///
/// SQLite's `DEFERRED` transactions take the write lock on the first *write*, so a read followed by
/// a write can fail with `SQLITE_BUSY_SNAPSHOT` when another connection committed in between. A
/// no-op `UPDATE` on the row the transaction is about makes the lock order explicit.
async fn begin_write(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, worker_id: &str) -> Result<()> {
    sqlx::query("UPDATE workers SET last_ack_seq_id = last_ack_seq_id WHERE worker_id = ?")
        .bind(worker_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The batch's envelopes in ascending `seq_id` order, so ingestion order is deterministic whatever
/// order the Worker sent them in.
fn sorted_events(events: &[WorkerEventEnvelope]) -> Vec<&WorkerEventEnvelope> {
    let mut sorted: Vec<&WorkerEventEnvelope> = events.iter().collect();
    sorted.sort_by_key(|envelope| envelope.seq_id);
    sorted
}

/// Drop the applied heartbeats older than [`HEARTBEAT_LEDGER_RETENTION_MS`] inside `tx`.
async fn prune_applied_heartbeats_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    now_ms: i64,
) -> Result<u64> {
    let cutoff = now_ms.saturating_sub(HEARTBEAT_LEDGER_RETENTION_MS);
    let result = sqlx::query(
        "DELETE FROM worker_event_log \
         WHERE event_kind = 'agent_heartbeat' AND applied_at_ms IS NOT NULL \
           AND applied_at_ms <= ?",
    )
    .bind(cutoff)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}

/// One ledger row, inside the caller's transaction.
async fn insert_worker_event_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    worker_id: &str,
    envelope: &WorkerEventEnvelope,
    payload_json: &str,
    now_ms: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO worker_event_log \
         (worker_id, seq_id, event_kind, emitted_at_ms, payload_json, ingested_at_ms, \
          applied_at_ms) \
         VALUES (?, ?, ?, ?, ?, ?, NULL) \
         ON CONFLICT (worker_id, seq_id) DO NOTHING",
    )
    .bind(worker_id)
    .bind(envelope.seq_id as i64)
    .bind(envelope.event.event_kind())
    .bind(envelope.emitted_at_ms)
    .bind(payload_json)
    .bind(now_ms)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Read one pending ledger row back as the envelope the runtime consumes.
fn worker_event_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<WorkerEventEnvelope> {
    let payload_json: String = row.get("payload_json");
    let event: WorkerEvent =
        serde_json::from_str(&payload_json).map_err(|source| DbError::Json {
            column: "worker_event_log.payload_json",
            source,
        })?;
    Ok(WorkerEventEnvelope {
        seq_id: row.get::<i64, _>("seq_id").max(0) as u64,
        worker_id: row.get("worker_id"),
        emitted_at_ms: row.get::<i64, _>("emitted_at_ms"),
        event,
    })
}

/// Storage-invariant tests.
///
/// `docs/specs/m2-panel-hub.md` Testing Decisions §1 routes every Hub test through the HTTP seam.
/// The WAL pragmas, the schema itself and foreign-key enforcement are the one exception that
/// *cannot* be expressed through that seam: they are properties of the connection and of the
/// database file, and no endpoint reveals them. Everything else (login, cookies, CSRF, token
/// issuance, revocation, domain separation) is covered in `auth::tests` over HTTP only.
#[cfg(test)]
mod tests {
    use super::*;
    use panel_protocol::domain::AttentionOption;
    use panel_protocol::state::AgentRunState;
    use panel_protocol::wire::{
        AgentHeartbeatEvent, SessionEndedEvent, WorkerEvent, WorkerEventEnvelope,
    };
    use panel_protocol::{CARD_OPTION_CANCEL_BRIEF, CARD_OPTION_STAGE3_COLD_RESUME};
    use std::time::{Duration, Instant};

    fn heartbeat(worker_id: &str, seq_id: u64, emitted_at_ms: i64) -> WorkerEventEnvelope {
        WorkerEventEnvelope {
            seq_id,
            worker_id: worker_id.to_string(),
            emitted_at_ms,
            event: WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: "sess-agent".to_string(),
                managed: true,
                agent_kind: None,
                state: AgentRunState::Running,
                active_tool: Some("edit".to_string()),
                tool_started_at_ms: None,
                cwd: None,
                session_label: None,
                reported_at_ms: emitted_at_ms,
            }),
        }
    }

    fn session_ended(worker_id: &str, seq_id: u64, emitted_at_ms: i64) -> WorkerEventEnvelope {
        WorkerEventEnvelope {
            seq_id,
            worker_id: worker_id.to_string(),
            emitted_at_ms,
            event: WorkerEvent::SessionEnded(SessionEndedEvent {
                session_id: "sess-agent".to_string(),
                managed: true,
                final_state: AgentRunState::Completed,
            }),
        }
    }

    async fn heartbeat_rows(db: &Db, worker_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM worker_event_log \
             WHERE worker_id = ? AND event_kind = 'agent_heartbeat'",
        )
        .bind(worker_id)
        .fetch_one(&db.pool)
        .await
        .expect("count the heartbeat rows")
    }

    async fn temp_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open database");
        db.init().await.expect("init schema");
        (dir, db)
    }

    #[tokio::test]
    async fn opening_a_database_turns_on_wal_and_normal_synchronous() {
        let (_dir, db) = temp_db().await;

        assert_eq!(db.journal_mode().await.expect("journal_mode"), "wal");
        assert_eq!(db.synchronous().await.expect("synchronous"), 1);
    }

    #[tokio::test]
    async fn every_core_table_exists_after_init_and_a_second_init_keeps_the_data() {
        let (_dir, db) = temp_db().await;
        let user = db
            .create_user("commander", "$argon2id$placeholder", 0)
            .await
            .expect("create user");

        // A restart runs `init` again on the existing file: no failure, no data loss.
        db.init().await.expect("init is idempotent");

        let tables = db.table_names().await.expect("table names");
        for expected in CORE_TABLES {
            assert!(
                tables.iter().any(|table| table == expected),
                "missing core table `{expected}` in {tables:?}"
            );
        }
        assert!(
            db.user_by_username("commander")
                .await
                .expect("lookup")
                .is_some_and(|row| row.user_id == user),
            "re-running init must not drop rows"
        );
    }

    async fn stage2_db() -> (tempfile::TempDir, Db, String) {
        let (dir, db) = temp_db().await;
        let worker_id = db
            .insert_worker("work-wsl-01", "digest")
            .await
            .expect("register worker");
        (dir, db, worker_id)
    }

    fn brief_fixture(project_id: &str) -> RequirementBrief {
        RequirementBrief {
            project_id: project_id.to_string(),
            brief_id: "brief-1".to_string(),
            title: "Stage 2".to_string(),
            goal: "prove the storage seam".to_string(),
            target_modules: vec!["<REPO_ROOT>/crates/panel-hub".to_string()],
            constraints: vec![],
            fast_track: false,
            created_at_ms: 1,
        }
    }

    fn card_fixture(brief_id: &str, round: u32, card_id: &str) -> AttentionCard {
        AttentionCard {
            integration_head_commit_sha: None,
            card_id: card_id.to_string(),
            answer_to: None,
            tier2_approval: None,
            project_id: "project-1".to_string(),
            brief_id: Some(brief_id.to_string()),
            proposal_round: Some(round),
            ticket_id: None,
            session_id: None,
            agent_kind: None,
            session_cwd: None,
            session_label: None,
            kind: panel_protocol::domain::AttentionKind::Stage2SpecGate,
            tier: panel_protocol::domain::AttentionTier::TierTwo,
            status: AttentionStatus::Open,
            title: "gate".to_string(),
            question: "approve?".to_string(),
            options: vec![panel_protocol::domain::AttentionOption {
                option_id: "approve_and_freeze".to_string(),
                label: "Approve".to_string(),
                description: "freeze".to_string(),
            }],
            priority: panel_protocol::domain::AttentionPriorityFactors {
                downstream_blocked_count: 4,
                stage_weight: 2.0,
                quick_win_speed: 0.5,
                business_priority: 0.0,
                wait_age_ms: 0,
            },
            priority_score: 0.0,
            batch_group_id: None,
            created_at_ms: 1,
            resolved_at_ms: None,
        }
    }

    #[tokio::test]
    async fn a_brief_round_trips_with_its_stage2_substate() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let mut brief = brief_fixture(&project_id);
        brief.fast_track = true;
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");

        let row = db
            .brief(&brief.brief_id)
            .await
            .expect("load")
            .expect("the brief exists");
        assert_eq!(row.requirement, brief);
        assert!(row.fast_track);
        assert_eq!(row.stage2_substate, Stage2SubState::WorkerExploring);
        assert_eq!(row.active_round, 1);
        assert!(db.brief("brief-unknown").await.expect("load").is_none());
    }

    fn proposal_fixture(understanding: &str) -> ProposalBody {
        ProposalBody {
            understanding: understanding.to_string(),
            architecture_changes: vec![],
            interface_and_data_flow: String::new(),
            ux_or_interaction_design: String::new(),
            assumptions: vec![],
            risks_and_mitigations: vec![],
            estimated_scope: panel_protocol::domain::EstimatedScope {
                complexity: panel_protocol::domain::ScopeComplexity::Small,
                modules_touched: vec![],
                estimated_ticket_count: 1,
            },
        }
    }

    fn explore_fixture(brief_id: &str) -> SanitizedRepoFacts {
        SanitizedRepoFacts {
            brief_id: brief_id.to_string(),
            head_commit_sha: "c41031e".to_string(),
            public_contracts: vec![],
            constraints_and_debt: vec![],
        }
    }

    #[tokio::test]
    async fn a_stage2_transition_is_a_compare_and_set() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");
        let facts = explore_fixture(&brief.brief_id);
        let proposal = proposal_fixture("own the seam");
        assert_eq!(
            db.claim_stage2_explore(Stage2ExploreClaim {
                brief_id: &brief.brief_id,
                round: 1,
                fast_track: false,
                repo_facts: &facts,
                worker_proposal: &proposal,
                grill_ledger: None,
                domain_doc_draft: None,
            })
            .await
            .expect("claim"),
            ExploreClaim::Claimed
        );

        assert!(db
            .begin_stage2_comparison(&brief.brief_id, 1, &proposal)
            .await
            .expect("a lost race is not an error"));
        assert!(
            !db.begin_stage2_comparison(&brief.brief_id, 1, &proposal)
                .await
                .expect("second attempt"),
            "a second driver that read the same row must lose, not replay the transition"
        );

        let row = db
            .brief(&brief.brief_id)
            .await
            .expect("load")
            .expect("exists");
        assert_eq!(row.stage2_substate, Stage2SubState::WorkerComparing);
        assert_eq!(row.active_round, 1);
    }

    #[tokio::test]
    async fn a_stage2_explore_claim_is_taken_exactly_once() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");
        let facts = explore_fixture(&brief.brief_id);
        let proposal = proposal_fixture("own the seam");
        let claim = |fast_track| Stage2ExploreClaim {
            brief_id: &brief.brief_id,
            round: 1,
            fast_track,
            repo_facts: &facts,
            worker_proposal: &proposal,
            grill_ledger: None,
            domain_doc_draft: None,
        };

        // A fast-track claim leaves the sub-state alone, so only the artifact write can tell a
        // replay from a first delivery.
        assert_eq!(
            db.claim_stage2_explore(claim(true)).await.expect("claim"),
            ExploreClaim::Claimed
        );
        assert_eq!(
            db.claim_stage2_explore(claim(true)).await.expect("replay"),
            ExploreClaim::Replayed
        );
        assert_eq!(
            db.brief(&brief.brief_id)
                .await
                .expect("load")
                .expect("exists")
                .stage2_substate,
            Stage2SubState::WorkerExploring
        );

        // Releasing the claim lets a resumed exploration record its artifacts again.
        db.clear_stage2_explore(&brief.brief_id, 1)
            .await
            .expect("clear the claim");
        assert_eq!(
            db.claim_stage2_explore(claim(false)).await.expect("claim"),
            ExploreClaim::Claimed
        );
        assert_eq!(
            db.brief(&brief.brief_id)
                .await
                .expect("load")
                .expect("exists")
                .stage2_substate,
            Stage2SubState::McpSolving
        );
    }

    #[tokio::test]
    async fn a_lost_stage2_write_leaves_no_report_and_no_card() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        // The brief is *not* in `WorkerComparing`, so the compare-and-set must refuse the write.
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");
        let card = card_fixture(&brief.brief_id, 1, "card_gate");

        assert!(
            !db.complete_stage2_comparison(
                &brief.brief_id,
                1,
                Stage2SubState::WorkerComparing,
                &panel_protocol::domain::ComparisonReport {
                    degraded_single_proposal: false,
                    schema_version: panel_protocol::domain::STAGE2_SCHEMA_VERSION.to_string(),
                    project_id: brief.project_id.clone(),
                    brief_id: brief.brief_id.clone(),
                    proposal_round: 1,
                    parent_round: None,
                    head_commit_sha: "c41031e".to_string(),
                    fast_track: true,
                    worker_proposal: proposal_fixture("worker"),
                    mcp_proposal: None,
                    reality_checks: vec![],
                    mcp_steelman_strengths: vec![],
                    adopted_from_mcp: vec![],
                    rejected_from_mcp: vec![],
                    synthesized_proposal: proposal_fixture("synth"),
                    execution_plan: panel_protocol::domain::TicketDAGDraft {
                        brief_id: brief.brief_id.clone(),
                        tickets: vec![],
                    },
                    open_questions: vec![],
                    domain_doc_draft: None,
                },
                &card,
            )
            .await
            .expect("a lost race is not an error"),
            "the compare-and-set refuses the write"
        );

        assert!(
            db.attention_card("card_gate")
                .await
                .expect("load")
                .is_none(),
            "the card must not land without the transition it belongs to"
        );
        assert_eq!(
            db.stage2_round(&brief.brief_id, 1)
                .await
                .expect("load")
                .expect("the round exists")
                .comparison_report,
            None,
            "and neither must the report"
        );
        assert_eq!(
            db.brief(&brief.brief_id)
                .await
                .expect("load")
                .expect("exists")
                .stage2_substate,
            Stage2SubState::WorkerExploring
        );
    }

    #[tokio::test]
    async fn a_lost_round_advance_leaves_no_new_round_and_no_superseded_card() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");
        db.insert_attention_card(&card_fixture(&brief.brief_id, 1, "card_gate"))
            .await
            .expect("card");

        let advanced = db
            .advance_stage2_round(Stage2RoundAdvance {
                brief_id: &brief.brief_id,
                from_round: 1,
                // Wrong expectation: the decision belongs to `WaitDecision`.
                expected: Stage2SubState::WaitDecision,
                next: Stage2SubState::WorkerExploring,
                next_round: 2,
                head_commit_sha: "c41031e",
                carried: None,
                resolution: None,
                resolved_at_ms: 99,
            })
            .await
            .expect("a lost race is not an error");

        assert!(!advanced);
        assert!(
            db.stage2_round(&brief.brief_id, 2)
                .await
                .expect("load")
                .is_none(),
            "no round row may be created by a refused advance"
        );
        let cards = db.attention_cards(&brief.brief_id, 1).await.expect("cards");
        assert_eq!(
            cards[0].status,
            AttentionStatus::Open,
            "and the Commander's gate must not be superseded by it"
        );
        assert_eq!(
            db.brief(&brief.brief_id)
                .await
                .expect("load")
                .expect("exists")
                .active_round,
            1
        );
    }

    #[tokio::test]
    async fn superseding_a_round_retires_only_its_open_cards() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        db.insert_brief(&brief, &Stage2SubState::WaitDecision, "c41031e")
            .await
            .expect("freeze");
        db.insert_attention_card(&card_fixture(&brief.brief_id, 1, "card_a"))
            .await
            .expect("first card");
        db.insert_attention_card(&card_fixture(&brief.brief_id, 1, "card_b"))
            .await
            .expect("second card");
        db.insert_attention_card(&card_fixture(&brief.brief_id, 2, "card_c"))
            .await
            .expect("next round's card");

        let superseded = db
            .supersede_attention_cards(&brief.brief_id, 1, 99)
            .await
            .expect("supersede");
        assert_eq!(superseded, 2, "both open cards of round 1");

        let round_one = db.attention_cards(&brief.brief_id, 1).await.expect("cards");
        assert!(round_one
            .iter()
            .all(|card| card.status == AttentionStatus::Superseded
                && card.resolved_at_ms == Some(99)));
        let round_two = db.attention_cards(&brief.brief_id, 2).await.expect("cards");
        assert_eq!(
            round_two[0].status,
            AttentionStatus::Open,
            "round 2 is untouched"
        );
        assert_eq!(
            round_two[0].priority.downstream_blocked_count, 4,
            "the typed columns survive the payload round trip"
        );
        assert_eq!(
            round_two[0].options[0].option_id, "approve_and_freeze",
            "the card's options survive too"
        );
    }

    #[tokio::test]
    async fn a_resolved_card_keeps_its_resolution() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        db.insert_brief(&brief, &Stage2SubState::WaitDecision, "c41031e")
            .await
            .expect("freeze");
        db.insert_attention_card(&card_fixture(&brief.brief_id, 1, "card_a"))
            .await
            .expect("card");

        let resolution = AttentionResolution {
            card_id: "card_a".to_string(),
            answer_to: None,
            tier2_approval: None,
            resolution_kind: panel_protocol::domain::AttentionResolutionKind::Resolved,
            chosen_option_id: Some("approve_and_freeze".to_string()),
            open_question_answers: vec![],
            note: "ship it".to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 42,
        };
        assert!(db
            .resolve_attention_card(&resolution, 42)
            .await
            .expect("resolve"));
        assert!(
            !db.resolve_attention_card(&resolution, 43)
                .await
                .expect("resolve twice"),
            "a card is resolved exactly once"
        );

        let card = db
            .attention_card("card_a")
            .await
            .expect("load")
            .expect("the card exists");
        assert_eq!(card.status, AttentionStatus::Resolved);
        assert_eq!(card.resolved_at_ms, Some(42));
    }

    /// `docs/adr/0008` §4: the fleet is persisted, so a console that missed a `session_ended` frame
    /// heals on reconnect instead of keeping a phantom row.
    #[tokio::test]
    async fn a_heartbeat_registers_a_live_session_and_the_end_stamps_it() {
        let (_dir, db, worker_id) = stage2_db().await;
        let other_worker = db
            .insert_worker("work-wsl-02", "digest-2")
            .await
            .expect("register the second worker");

        db.upsert_agent_session(AgentSessionUpsert {
            session_id: "sess-1",
            worker_id: &worker_id,
            managed: true,
            state: AgentRunState::Running,
            active_tool: Some("edit"),
            cwd: None,
            reported_at_ms: 10,
            agent_kind: None,
            session_label: None,
            tool_started_at_ms: None,
        })
        .await
        .expect("first heartbeat");
        db.upsert_agent_session(AgentSessionUpsert {
            session_id: "sess-1",
            worker_id: &worker_id,
            managed: true,
            state: AgentRunState::AwaitingHuman,
            active_tool: None,
            cwd: Some("<REPO_ROOT>/crates/panel-hub"),
            reported_at_ms: 20,
            agent_kind: None,
            session_label: None,
            tool_started_at_ms: None,
        })
        .await
        .expect("second heartbeat moves the row");

        let live = db.active_agent_sessions(None).await.expect("live fleet");
        assert_eq!(live.len(), 1, "a heartbeat refreshes, it does not add");
        assert_eq!(live[0].state, AgentRunState::AwaitingHuman);
        assert_eq!(live[0].active_tool, None);
        assert_eq!(live[0].cwd.as_deref(), Some("<REPO_ROOT>/crates/panel-hub"));
        assert_eq!(live[0].reported_at_ms, 20);
        assert_eq!(live[0].ended_at_ms, None);
        assert_eq!(
            db.active_agent_sessions(Some(&other_worker))
                .await
                .expect("another worker's fleet"),
            Vec::new(),
            "a Worker reads only its own sessions"
        );

        assert!(db
            .end_agent_session(&worker_id, "sess-1", 30)
            .await
            .expect("end"));
        assert_eq!(
            db.active_agent_sessions(None).await.expect("live fleet"),
            Vec::new(),
            "an ended session leaves the live fleet"
        );
        assert!(
            !db.end_agent_session(&worker_id, "sess-1", 31)
                .await
                .expect("ending twice is not an error"),
            "the first end timestamp is the one kept"
        );

        // A late (or re-delivered) heartbeat must not turn the ended row live again.
        db.upsert_agent_session(AgentSessionUpsert {
            session_id: "sess-1",
            worker_id: &worker_id,
            managed: true,
            state: AgentRunState::Running,
            active_tool: None,
            cwd: None,
            reported_at_ms: 40,
            agent_kind: None,
            session_label: None,
            tool_started_at_ms: None,
        })
        .await
        .expect("a late heartbeat is absorbed");
        assert_eq!(
            db.active_agent_sessions(None).await.expect("live fleet"),
            Vec::new(),
            "an ended session is never revived"
        );
        let stored = db
            .agent_session("sess-1")
            .await
            .expect("load")
            .expect("the row is kept");
        assert_eq!(stored.ended_at_ms, Some(30));
        assert_eq!(stored.state, AgentRunState::AwaitingHuman);
        assert_eq!(stored.reported_at_ms, 20);

        // One Worker cannot retire another Worker's session.
        db.upsert_agent_session(AgentSessionUpsert {
            session_id: "sess-2",
            worker_id: &worker_id,
            managed: false,
            state: AgentRunState::Running,
            active_tool: None,
            cwd: Some("<REPO_ROOT>"),
            reported_at_ms: 50,
            agent_kind: None,
            session_label: None,
            tool_started_at_ms: None,
        })
        .await
        .expect("an unmanaged terminal session");
        assert!(!db
            .end_agent_session(&other_worker, "sess-2", 60)
            .await
            .expect("a foreign end is absorbed"));
        assert_eq!(db.active_agent_sessions(None).await.expect("live").len(), 1);
    }

    /// A revoked `Node Token` can no longer authenticate, so a project bound to it could never be
    /// served: the write is refused instead of creating an orphan row.
    #[tokio::test]
    async fn a_project_cannot_be_bound_to_a_revoked_worker() {
        let (_dir, db, worker_id) = stage2_db().await;
        assert!(db
            .insert_project("panel", &worker_id)
            .await
            .is_ok_and(|project_id| !project_id.is_empty()));

        assert!(db.revoke_worker(&worker_id, 5).await.expect("revoke"));
        let err = db
            .insert_project("other", &worker_id)
            .await
            .expect_err("a revoked worker must not gain a project");
        assert!(matches!(err, DbError::WorkerRevoked { .. }), "{err:?}");
        assert!(!err.is_worker_name_conflict());
    }

    /// `PATCH /api/v1/projects/{id}` rebinds a repository to a live Worker; a revoked one is refused
    /// for the same reason a new project is.
    #[tokio::test]
    async fn a_project_can_be_rebound_to_another_live_worker() {
        let (_dir, db, first) = stage2_db().await;
        let second = db
            .insert_worker("work-wsl-02", "digest-2")
            .await
            .expect("register the second worker");
        let project_id = db.insert_project("panel", &first).await.expect("project");

        assert!(db
            .update_project_worker(&project_id, &second)
            .await
            .expect("rebind"));
        assert_eq!(
            db.project(&project_id)
                .await
                .expect("load")
                .expect("the project exists")
                .worker_id,
            Some(second.clone())
        );
        assert!(!db
            .update_project_worker("project_missing", &second)
            .await
            .expect("an unknown project simply does not move"));

        assert!(db.revoke_worker(&second, 9).await.expect("revoke"));
        assert!(matches!(
            db.update_project_worker(&project_id, &second)
                .await
                .expect_err("a revoked worker cannot take a project over"),
            DbError::WorkerRevoked { .. }
        ));
    }

    /// `WorkerEvent::ProjectSync` declares the projects a multi-project Worker runs. Registration is
    /// idempotent and re-syncing never discards the baseline facts the Worker already uploaded.
    #[tokio::test]
    async fn a_worker_sync_registers_its_projects_once_and_keeps_their_baseline() {
        let (_dir, db, worker_id) = stage2_db().await;

        assert!(
            db.upsert_worker_project(&worker_id, "project_declared", "panel", "develop")
                .await
                .expect("register the declared project"),
            "a project the Hub has never seen is created"
        );
        let facts = RepoBaselineFacts {
            project_id: "project_declared".to_string(),
            head_commit_sha: "c41031e".to_string(),
            tech_stack: vec!["rust".to_string()],
            module_topology: vec![],
            build_and_test_cmds: vec!["cargo test".to_string()],
            health_findings: Vec::new(),
            scanned_at_ms: 3,
        };
        assert!(db
            .record_project_baseline("project_declared", &facts)
            .await
            .expect("baseline"));

        assert!(
            !db.upsert_worker_project(&worker_id, "project_declared", "panel-renamed", "trunk")
                .await
                .expect("re-sync"),
            "a second sync updates the row instead of creating another"
        );
        let row = db
            .project("project_declared")
            .await
            .expect("load")
            .expect("the project exists");
        assert_eq!(row.name, "panel-renamed");
        assert_eq!(row.default_target_branch, "trunk");
        assert_eq!(row.worker_id, Some(worker_id.clone()));
        assert_eq!(
            row.baseline_facts,
            Some(facts),
            "auto-registration must not overwrite what the Worker already reported"
        );
        assert_eq!(row.baseline_commit_sha.as_deref(), Some("c41031e"));

        assert!(db.revoke_worker(&worker_id, 9).await.expect("revoke"));
        assert!(matches!(
            db.upsert_worker_project(&worker_id, "project_other", "other", "main")
                .await
                .expect_err("a revoked worker declares nothing"),
            DbError::WorkerRevoked { .. }
        ));
    }

    /// A permanent failure (an incomplete `AcceptanceBundle`, an unknown brief, an illegal edge) is
    /// dead-lettered instead of retried on every heartbeat: the row keeps the diagnostic and never
    /// re-enters the replay set.
    #[tokio::test]
    async fn a_dead_lettered_event_is_never_replayed() {
        let (_dir, db, worker_id) = stage2_db().await;
        db.ingest_event_batch(
            &worker_id,
            &[],
            &[
                session_ended(&worker_id, 1, 10),
                session_ended(&worker_id, 2, 11),
            ],
            20,
        )
        .await
        .expect("ingest");

        assert!(db
            .dead_letter_worker_event(&worker_id, 1, "the bundle does not cover T2")
            .await
            .expect("dead-letter the poison event"));
        assert_eq!(
            db.pending_worker_events(Some(&worker_id))
                .await
                .expect("pending")
                .iter()
                .map(|envelope| envelope.seq_id)
                .collect::<Vec<_>>(),
            vec![2],
            "a dead-lettered event leaves the replay set"
        );
        assert_eq!(
            db.pending_worker_events(None).await.expect("pending").len(),
            1,
            "the boot replay skips it too"
        );

        assert!(
            !db.dead_letter_worker_event(&worker_id, 1, "again")
                .await
                .expect("dead-lettering twice is not an error"),
            "the row was already dead-lettered"
        );
        assert!(
            !db.dead_letter_worker_event(&worker_id, 9, "no such event")
                .await
                .expect("an unknown seq_id is not an error"),
            "only a live ledger row can be dead-lettered"
        );

        // Closing the rest of the batch leaves nothing owed: a dead-lettered event counts as dealt
        // with, so Stage 3/4 does not look permanently stuck behind it.
        db.mark_worker_events_applied(&worker_id, &[2], 30)
            .await
            .expect("apply");
        assert_eq!(
            db.unapplied_worker_event_count(&worker_id)
                .await
                .expect("unapplied"),
            0
        );
    }

    /// Heartbeats are pure telemetry: once applied, their ledger rows are pruned after the retention
    /// window instead of growing `worker_event_log` without bound. Anything still owed — and every
    /// non-telemetry event — is kept.
    #[tokio::test]
    async fn applied_heartbeats_are_pruned_but_pending_events_are_kept() {
        let (_dir, db, worker_id) = stage2_db().await;
        let start = 1_000_000;
        db.ingest_event_batch(
            &worker_id,
            &[],
            &[
                heartbeat(&worker_id, 1, start),
                heartbeat(&worker_id, 2, start + 1),
                heartbeat(&worker_id, 3, start + 2),
                session_ended(&worker_id, 4, start + 3),
            ],
            start,
        )
        .await
        .expect("ingest");
        db.mark_worker_events_applied(&worker_id, &[1, 2, 4], start)
            .await
            .expect("apply the heartbeats and the session end");
        assert_eq!(heartbeat_rows(&db, &worker_id).await, 3);

        // Inside the window nothing is dropped, so a replay that is still in flight keeps its source.
        assert_eq!(
            db.prune_applied_heartbeats(start + HEARTBEAT_LEDGER_RETENTION_MS - 1)
                .await
                .expect("prune"),
            0
        );
        assert_eq!(heartbeat_rows(&db, &worker_id).await, 3);

        assert_eq!(
            db.prune_applied_heartbeats(start + HEARTBEAT_LEDGER_RETENTION_MS)
                .await
                .expect("prune"),
            2,
            "only the two *applied* heartbeats expire; seq 3 is still owed"
        );
        assert_eq!(heartbeat_rows(&db, &worker_id).await, 1);
        assert_eq!(
            db.pending_worker_events(Some(&worker_id))
                .await
                .expect("pending")
                .iter()
                .map(|envelope| envelope.seq_id)
                .collect::<Vec<_>>(),
            vec![3]
        );
    }

    /// The retention pass runs with every ingest, so a Worker that never restarts still has its
    /// heartbeat history bounded by the Hub itself.
    #[tokio::test]
    async fn ingesting_a_batch_prunes_expired_heartbeats() {
        let (_dir, db, worker_id) = stage2_db().await;
        let start = 1_000_000;
        db.ingest_event_batch(&worker_id, &[], &[heartbeat(&worker_id, 1, start)], start)
            .await
            .expect("ingest");
        db.mark_worker_events_applied(&worker_id, &[1], start)
            .await
            .expect("apply");
        assert_eq!(heartbeat_rows(&db, &worker_id).await, 1);

        db.ingest_event_batch(
            &worker_id,
            &[],
            &[heartbeat(
                &worker_id,
                2,
                start + HEARTBEAT_LEDGER_RETENTION_MS,
            )],
            start + HEARTBEAT_LEDGER_RETENTION_MS,
        )
        .await
        .expect("ingest a later batch");

        assert_eq!(
            heartbeat_rows(&db, &worker_id).await,
            1,
            "the expired heartbeat went, the fresh one stayed"
        );
    }

    fn ticket_spec_fixture(brief_id: &str, ticket_id: &str) -> TicketSpec {
        TicketSpec {
            brief_id: brief_id.to_string(),
            ticket_id: ticket_id.to_string(),
            title: format!("land {ticket_id}"),
            objective: "prove the landing ledger".to_string(),
            depends_on: vec![],
            owned_paths: vec!["crates/panel-hub/src/db.rs".to_string()],
            shared_readonly_paths: vec![],
            verify_cmds: vec!["cargo test -p panel-hub db::".to_string()],
            acceptance_criteria: vec!["it lands".to_string()],
            integration_branch: format!("panel/{brief_id}/integration"),
            max_verify_retries: 2,
        }
    }

    /// Freeze a two-ticket graph for `brief_id`, so the Stage 3 helpers have real rows to move.
    async fn frozen_two_ticket_brief(db: &Db, project_id: &str) -> RequirementBrief {
        let brief = brief_fixture(project_id);
        db.insert_brief(&brief, &Stage2SubState::WaitDecision, "c41031e")
            .await
            .expect("freeze the requirement");
        db.insert_attention_card(&card_fixture(&brief.brief_id, 1, "card_gate"))
            .await
            .expect("the gate card");
        let tickets = vec![
            ticket_spec_fixture(&brief.brief_id, "T1"),
            ticket_spec_fixture(&brief.brief_id, "T2"),
        ];
        let draft = TicketDAGDraft {
            brief_id: brief.brief_id.clone(),
            tickets: tickets
                .iter()
                .map(|spec| panel_protocol::domain::TicketDraftItem {
                    ticket_id: spec.ticket_id.clone(),
                    title: spec.title.clone(),
                    objective: spec.objective.clone(),
                    depends_on: spec.depends_on.clone(),
                    owned_paths: spec.owned_paths.clone(),
                    shared_readonly_paths: spec.shared_readonly_paths.clone(),
                    verify_cmds: spec.verify_cmds.clone(),
                    acceptance_criteria: spec.acceptance_criteria.clone(),
                })
                .collect(),
        };
        let resolution = AttentionResolution {
            card_id: "card_gate".to_string(),
            answer_to: None,
            tier2_approval: None,
            resolution_kind: panel_protocol::domain::AttentionResolutionKind::Resolved,
            chosen_option_id: Some("approve_and_freeze".to_string()),
            open_question_answers: vec![],
            note: String::new(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 42,
        };
        assert!(db
            .freeze_stage2_spec(Stage2Freeze {
                brief_id: &brief.brief_id,
                project_id,
                round: 1,
                draft: &draft,
                tickets: &tickets,
                resolution: &resolution,
                resolved_at_ms: 42,
            })
            .await
            .expect("freeze the graph"));
        brief
    }

    fn landed_edge<'a>(
        brief_id: &'a str,
        ticket_id: &'a str,
        expected: TicketStatus,
        next: TicketStatus,
        commit: Option<&'a str>,
    ) -> TicketTransition<'a> {
        TicketTransition {
            brief_id,
            ticket_id,
            expected,
            next,
            verify_report: None,
            integration_commit_sha: commit,
            retry_count: None,
        }
    }

    /// The integration head is the ticket that landed *latest in time*, so the row records when it
    /// landed rather than leaving the order to the DAG's declaration order.
    #[tokio::test]
    async fn landing_a_ticket_records_when_it_landed() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = frozen_two_ticket_brief(&db, &project_id).await;
        let ready = db
            .mark_tickets_ready(&brief.brief_id, &["T1".to_string(), "T2".to_string()])
            .await
            .expect("ready the graph");
        assert_eq!(ready.len(), 2);
        for ticket_id in ["T1", "T2"] {
            assert!(
                db.transition_ticket(landed_edge(
                    &brief.brief_id,
                    ticket_id,
                    TicketStatus::Ready,
                    TicketStatus::Running,
                    None,
                ))
                .await
                .expect("start the ticket"),
                "{ticket_id} must be running"
            );
            assert!(
                db.ticket(&brief.brief_id, ticket_id)
                    .await
                    .expect("load")
                    .expect("the ticket exists")
                    .landed_at_ms
                    .is_none(),
                "a running ticket has not landed: {ticket_id}"
            );
        }

        let first = crate::now_ms();
        assert!(db
            .transition_ticket(landed_edge(
                &brief.brief_id,
                "T1",
                TicketStatus::Running,
                TicketStatus::Succeeded,
                Some("commit-t1"),
            ))
            .await
            .expect("T1 lands"));
        let t1 = db
            .ticket(&brief.brief_id, "T1")
            .await
            .expect("load")
            .expect("the ticket exists");
        let t1_landed = t1.landed_at_ms.expect("landing records its instant");
        assert!(t1_landed >= first, "{t1_landed} < {first}");
        assert_eq!(t1.integration_commit_sha.as_deref(), Some("commit-t1"));

        assert!(db
            .transition_ticket(landed_edge(
                &brief.brief_id,
                "T2",
                TicketStatus::Running,
                TicketStatus::Succeeded,
                Some("commit-t2"),
            ))
            .await
            .expect("T2 lands second"));
        let t2 = db
            .ticket(&brief.brief_id, "T2")
            .await
            .expect("load")
            .expect("the ticket exists");
        let t2_landed = t2.landed_at_ms.expect("T2 landed too");
        assert!(
            t2_landed >= t1_landed,
            "the later landing is not earlier: {t2_landed} < {t1_landed}"
        );

        // Selecting the head by landing time is what a diamond needs; the declaration order (`T1`
        // first) is not the answer.
        let mut landed: Vec<(i64, String)> = db
            .tickets(&brief.brief_id)
            .await
            .expect("tickets")
            .into_iter()
            .filter_map(|row| row.landed_at_ms.map(|at| (at, row.ticket_id)))
            .collect();
        landed.sort_by_key(|(at, _)| *at);
        assert_eq!(landed.len(), 2);
        assert_eq!(landed.last().expect("a head exists").1, "T2");
    }

    /// `docs/adr/0011-…`: `WorkflowStage` belongs to the `RequirementBrief`, so a second requirement
    /// on the same `Project` is never blocked by the first one's macro stage.
    #[tokio::test]
    async fn each_brief_owns_its_own_stage() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let first = brief_fixture(&project_id);
        db.insert_brief(&first, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze the first");
        let mut second = brief_fixture(&project_id);
        second.brief_id = "brief-2".to_string();
        db.insert_brief(&second, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze the second");

        // A `briefs` row only exists once Stage 1 is frozen, so both briefs start in `Specify`.
        assert_eq!(
            db.brief_stage(&first.brief_id).await.expect("stage"),
            Some(WorkflowStage::Specify)
        );
        assert_eq!(
            db.brief_stage(&second.brief_id).await.expect("stage"),
            Some(WorkflowStage::Specify)
        );
        assert_eq!(
            db.brief_stage("brief-unknown").await.expect("stage"),
            None,
            "an unknown brief has no stage"
        );

        // The first brief advances on its own: the second brief and the project's *display* stage
        // are untouched, so both requirements keep running concurrently.
        assert!(db
            .transition_brief_stage(
                &first.brief_id,
                WorkflowStage::Specify,
                WorkflowStage::Implement
            )
            .await
            .expect("advance the first"));
        assert_eq!(
            db.brief_stage(&first.brief_id).await.expect("stage"),
            Some(WorkflowStage::Implement)
        );
        assert_eq!(
            db.brief_stage(&second.brief_id).await.expect("stage"),
            Some(WorkflowStage::Specify)
        );
        assert_eq!(
            db.project(&project_id)
                .await
                .expect("project")
                .expect("the project exists")
                .current_stage,
            WorkflowStage::Discuss,
            "`projects.current_stage` is a display field, not the brief's stage machine"
        );

        // A stale expectation loses the compare-and-set instead of rewinding the brief.
        assert!(!db
            .transition_brief_stage(
                &first.brief_id,
                WorkflowStage::Specify,
                WorkflowStage::Accept
            )
            .await
            .expect("a lost race is not an error"));
        assert_eq!(
            db.brief_stage(&first.brief_id).await.expect("stage"),
            Some(WorkflowStage::Implement)
        );

        // An unconditional move is available for the caller that already holds the guard.
        assert!(db
            .set_brief_stage(&first.brief_id, WorkflowStage::Accept)
            .await
            .expect("set the stage"));
        assert_eq!(
            db.brief(&first.brief_id)
                .await
                .expect("load")
                .expect("the brief exists")
                .stage,
            WorkflowStage::Accept,
            "the typed row reads the stage back"
        );
        assert!(!db
            .set_brief_stage("brief-unknown", WorkflowStage::Accept)
            .await
            .expect("an unknown brief simply does not move"));
    }

    /// Boot-time migration: an existing SQLite file gains the columns a newer Hub expects, and a
    /// second boot is a no-op rather than a duplicate-column error.
    #[tokio::test]
    async fn init_adds_the_columns_an_older_database_is_missing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("legacy.sqlite3"))
            .await
            .expect("open database");
        // The shape a Hub released before the hardening wrote: no `briefs.stage`, no
        // `tickets.landed_at_ms`, no dead-letter columns.
        sqlx::raw_sql(
            "CREATE TABLE projects (\
                 project_id TEXT PRIMARY KEY, name TEXT NOT NULL, worker_id TEXT, \
                 current_stage TEXT NOT NULL, baseline_facts_json TEXT, baseline_commit_sha TEXT);\
             CREATE TABLE briefs (\
                 brief_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, \
                 requirement_json TEXT NOT NULL, fast_track INTEGER NOT NULL, \
                 stage2_substate TEXT NOT NULL, active_round INTEGER NOT NULL, \
                 frozen_spec_json TEXT, acceptance_bundle_json TEXT);\
             CREATE TABLE spec_queries (\
                 query_id TEXT PRIMARY KEY, brief_id TEXT NOT NULL, \
                 question TEXT NOT NULL, answer TEXT NOT NULL, \
                 cited_files_json TEXT NOT NULL, answered_at_ms INTEGER NOT NULL);\
             CREATE TABLE tickets (\
                 ticket_id TEXT NOT NULL, brief_id TEXT NOT NULL, \
                 depends_on_json TEXT NOT NULL, spec_json TEXT NOT NULL, status TEXT NOT NULL, \
                 retry_count INTEGER NOT NULL DEFAULT 0, verify_report_json TEXT, \
                 integration_commit_sha TEXT, PRIMARY KEY (brief_id, ticket_id));\
             CREATE TABLE worker_event_log (\
                 worker_id TEXT NOT NULL, seq_id INTEGER NOT NULL, event_kind TEXT NOT NULL, \
                 emitted_at_ms INTEGER NOT NULL, payload_json TEXT NOT NULL, \
                 ingested_at_ms INTEGER NOT NULL, applied_at_ms INTEGER, \
                 PRIMARY KEY (worker_id, seq_id));",
        )
        .execute(&db.pool)
        .await
        .expect("the legacy schema");

        db.init().await.expect("migrate the legacy file");
        db.init().await.expect("a second boot changes nothing");

        for (table, column) in [
            ("projects", "default_target_branch"),
            ("briefs", "stage"),
            ("spec_queries", "error"),
            ("tickets", "landed_at_ms"),
            ("worker_event_log", "dead_lettered_at_ms"),
            ("worker_event_log", "last_error"),
            ("agent_sessions", "ended_at_ms"),
        ] {
            let present: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
                    .bind(table)
                    .bind(column)
                    .fetch_one(&db.pool)
                    .await
                    .expect("pragma_table_info");
            assert_eq!(present, 1, "`{table}.{column}` must be added by init");
        }
        let tables = db.table_names().await.expect("table names");
        assert!(
            tables.iter().any(|table| table == "agent_sessions"),
            "{tables:?}"
        );
    }

    #[tokio::test]
    async fn a_stage2_round_accumulates_its_artifacts() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");

        // Freezing is one transaction: the brief and its first round land together.
        let empty = db
            .stage2_round(&brief.brief_id, 1)
            .await
            .expect("load")
            .expect("the round exists");
        assert_eq!(empty.head_commit_sha.as_deref(), Some("c41031e"));
        assert!(empty.worker_proposal.is_none());

        db.record_mcp_task(&brief.brief_id, 1, "task_1")
            .await
            .expect("record the job");
        let row = db
            .stage2_round(&brief.brief_id, 1)
            .await
            .expect("load")
            .expect("the round exists");
        assert_eq!(row.mcp_task_id.as_deref(), Some("task_1"));
        assert!(db
            .stage2_round(&brief.brief_id, 9)
            .await
            .expect("load")
            .is_none());
    }

    #[tokio::test]
    async fn foreign_keys_are_enforced_so_a_session_cannot_dangle() {
        let (_dir, db) = temp_db().await;

        assert_eq!(db.foreign_keys().await.expect("foreign_keys"), 1);
        let err = db
            .insert_session(NewSession {
                session_id_sha256: "deadbeef",
                user_id: "no-such-user",
                csrf_token: "csrf",
                expires_at_ms: 1_000,
                created_at_ms: 0,
            })
            .await
            .expect_err("session for an unknown user must be rejected by the FK");
        assert!(
            matches!(err, DbError::Sql(_)),
            "expected a constraint violation, got {err:?}"
        );
    }

    /// The idle long poll must not take SQLite's single write lock: it is issued once per Worker per
    /// 25 s and almost always finds nothing, so a write transaction per poll is pure contention.
    ///
    /// The probe holds the write lock from a second connection and requires the claim on an empty
    /// outbox to answer anyway. A claim that opened a write transaction first would block on
    /// `busy_timeout` (5 s) and then fail.
    #[tokio::test]
    async fn an_idle_claim_answers_without_taking_the_write_lock() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("panel-hub.sqlite3");
        let db = Db::open(&path).await.expect("open database");
        db.init().await.expect("init schema");
        let worker_id = db
            .insert_worker("work-wsl-01", "digest")
            .await
            .expect("register worker");

        let writer = Db::open(&path).await.expect("open a second handle");
        let mut held = writer.pool.begin().await.expect("hold a transaction");
        sqlx::query("UPDATE workers SET status = status WHERE worker_id = ?")
            .bind(&worker_id)
            .execute(&mut *held)
            .await
            .expect("the write lock is held");

        let started = Instant::now();
        let claimed = db
            .claim_deliverable_outbox_commands(&worker_id, 7)
            .await
            .expect("an empty outbox is answered from the WAL, not from the write lock");
        let elapsed = started.elapsed();
        assert!(claimed.is_empty());
        assert!(
            elapsed < Duration::from_secs(1),
            "the idle claim waited {elapsed:?}, i.e. it queued behind the writer"
        );

        held.rollback().await.expect("release the write lock");
    }

    /// The read-only probe is only a hint: with work available, two simultaneous polls must still
    /// hand the directive out exactly once, because the claim re-checks the predicate under the write
    /// lock it escalates to.
    #[tokio::test]
    async fn two_concurrent_claims_hand_a_directive_out_once() {
        let (_dir, db, worker_id) = stage2_db().await;
        let cmd_id = "cmd_contended";
        db.enqueue_outbox_command(cmd_id, &worker_id, None, "{}", 1)
            .await
            .expect("enqueue a directive");

        let (first, second) = tokio::join!(
            db.claim_deliverable_outbox_commands(&worker_id, 10),
            db.claim_deliverable_outbox_commands(&worker_id, 11),
        );
        let first = first.expect("the first claim answers");
        let second = second.expect("the second claim answers");
        assert_eq!(
            first.len() + second.len(),
            1,
            "exactly one poll may claim the directive"
        );
        let winner = first.first().or_else(|| second.first()).expect("one claim");
        assert_eq!(winner.cmd_id, cmd_id);
        assert_eq!(
            winner.dispatched_at_ms,
            Some(if first.is_empty() { 11 } else { 10 }),
            "the claim stamps the dispatch time it was called with"
        );
    }

    /// `outbox_commands.seq_id` is nullable (an outbox row written by hand or by an older Hub
    /// carries no dispatch sequence), so reading one must not panic on the `NULL`.
    #[tokio::test]
    async fn a_null_outbox_seq_id_is_read_as_absent() {
        let (_dir, db, worker_id) = stage2_db().await;
        sqlx::query(
            "INSERT INTO outbox_commands \
             (cmd_id, worker_id, project_id, seq_id, payload_json, created_at_ms, \
              dispatched_at_ms, acked_at_ms) \
             VALUES ('cmd_legacy', ?, NULL, NULL, '{}', 7, NULL, NULL)",
        )
        .bind(&worker_id)
        .execute(&db.pool)
        .await
        .expect("legacy outbox row");

        let unacked = db
            .unacked_outbox_commands(&worker_id)
            .await
            .expect("the outbox reads a seq_id-less row");
        assert_eq!(unacked.len(), 1);
        assert_eq!(
            unacked[0].seq_id, None,
            "no dispatch sequence was ever assigned"
        );

        let claimed = db
            .claim_deliverable_outbox_commands(&worker_id, 9)
            .await
            .expect("the poll claims it");
        assert_eq!(
            claimed.len(),
            1,
            "it is pending, so it is still deliverable"
        );
        assert_eq!(claimed[0].seq_id, None);
        assert_eq!(claimed[0].dispatched_at_ms, Some(9));
    }

    // -- ticket 04: stale Stage 3 cards close with the sealed ledger --------------------

    fn stage3_recovery_card(brief_id: &str, card_id: &str) -> AttentionCard {
        let mut card = card_fixture(brief_id, 1, card_id);
        card.kind = AttentionKind::DegradedRecovery;
        card.options = vec![
            AttentionOption {
                option_id: CARD_OPTION_STAGE3_COLD_RESUME.to_string(),
                label: "Cold Resume Stage 3".to_string(),
                description: "resume".to_string(),
            },
            AttentionOption {
                option_id: CARD_OPTION_CANCEL_BRIEF.to_string(),
                label: "Cancel Brief".to_string(),
                description: "cancel".to_string(),
            },
        ];
        card
    }

    fn stage3_pause_card(brief_id: &str, card_id: &str) -> AttentionCard {
        let mut card = card_fixture(brief_id, 1, card_id);
        card.kind = AttentionKind::Stage3BlockedQuestion;
        card.options = vec![AttentionOption {
            option_id: "continue".to_string(),
            label: "Acknowledge & Resume".to_string(),
            description: "resume".to_string(),
        }];
        card
    }

    #[tokio::test]
    async fn stage3_seal_closes_only_recovery_cards_and_signoff_closes_pause_cards_too() {
        let (_dir, db, worker_id) = stage2_db().await;
        let project_id = db
            .insert_project("panel", &worker_id)
            .await
            .expect("project");
        let brief = brief_fixture(&project_id);
        db.insert_brief(&brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");

        db.insert_attention_card(&stage3_recovery_card(&brief.brief_id, "card_rec_a"))
            .await
            .expect("card");
        db.insert_attention_card(&stage3_pause_card(&brief.brief_id, "card_pause_a"))
            .await
            .expect("card");
        db.insert_attention_card(&stage3_pause_card(&brief.brief_id, "card_pause_b"))
            .await
            .expect("card");
        // A degraded-recovery card without the cold-resume option (solution-mcp recovery) is
        // not a Stage 3 card, and a resolved cold-resume card keeps its resolution.
        let mut mcp_card = card_fixture(&brief.brief_id, 1, "card_mcp");
        mcp_card.kind = AttentionKind::DegradedRecovery;
        mcp_card.options = vec![AttentionOption {
            option_id: "retry_mcp".to_string(),
            label: "Retry".to_string(),
            description: "retry".to_string(),
        }];
        db.insert_attention_card(&mcp_card).await.expect("card");
        let mut resolved = stage3_recovery_card(&brief.brief_id, "card_resolved");
        resolved.status = AttentionStatus::Resolved;
        resolved.resolved_at_ms = Some(5);
        db.insert_attention_card(&resolved).await.expect("card");

        // Another brief's recovery card is out of scope.
        let mut other_brief = brief_fixture(&project_id);
        other_brief.brief_id = "brief-2".to_string();
        db.insert_brief(&other_brief, &Stage2SubState::WorkerExploring, "c41031e")
            .await
            .expect("freeze");
        db.insert_attention_card(&stage3_recovery_card(&other_brief.brief_id, "card_other"))
            .await
            .expect("card");

        // -- ledger seal (points 1-2): only the cold-resume recovery card closes. The pause
        // cards stay open: the session survives the seal and may still carry a live question.
        let superseded = db
            .supersede_brief_stage3_recovery_cards(&brief.brief_id, 99)
            .await
            .expect("supersede");
        assert_eq!(superseded, vec!["card_rec_a".to_string()]);

        let cards = db
            .brief_attention_cards(&brief.brief_id)
            .await
            .expect("cards");
        let status_of = |id: &str| {
            cards
                .iter()
                .find(|c| c.card_id == id)
                .map(|c| c.status)
                .unwrap_or_else(|| panic!("card `{id}` exists"))
        };
        assert_eq!(status_of("card_rec_a"), AttentionStatus::Superseded);
        let sealed = cards
            .iter()
            .find(|c| c.card_id == "card_rec_a")
            .expect("card");
        assert_eq!(sealed.resolved_at_ms, Some(99));
        assert_eq!(
            status_of("card_pause_a"),
            AttentionStatus::Open,
            "pause cards survive the ledger seal"
        );
        assert_eq!(status_of("card_pause_b"), AttentionStatus::Open);
        assert_eq!(
            status_of("card_mcp"),
            AttentionStatus::Open,
            "a degraded-recovery card without the cold-resume option is not a Stage 3 card"
        );
        assert_eq!(
            status_of("card_resolved"),
            AttentionStatus::Resolved,
            "a resolved card keeps its resolution"
        );
        let other_cards = db
            .brief_attention_cards(&other_brief.brief_id)
            .await
            .expect("cards");
        assert_eq!(
            other_cards[0].status,
            AttentionStatus::Open,
            "another brief's recovery card is untouched"
        );

        // -- manual sign-off (point 3): the same gesture closes both pause cards too.
        let superseded = db
            .supersede_brief_stage3_stale_cards(&brief.brief_id, 100)
            .await
            .expect("supersede");
        assert_eq!(
            superseded.len(),
            2,
            "both homogeneous pause cards close together: {superseded:?}"
        );
        let cards = db
            .brief_attention_cards(&brief.brief_id)
            .await
            .expect("cards");
        let status_of = |id: &str| {
            cards
                .iter()
                .find(|c| c.card_id == id)
                .map(|c| c.status)
                .unwrap_or_else(|| panic!("card `{id}` exists"))
        };
        assert_eq!(status_of("card_pause_a"), AttentionStatus::Superseded);
        assert_eq!(status_of("card_pause_b"), AttentionStatus::Superseded);
        let stale = cards
            .iter()
            .find(|c| c.card_id == "card_pause_a")
            .expect("card");
        assert_eq!(stale.resolved_at_ms, Some(100));
        assert_eq!(
            status_of("card_resolved"),
            AttentionStatus::Resolved,
            "a resolved card still keeps its resolution"
        );
        assert_eq!(
            status_of("card_mcp"),
            AttentionStatus::Open,
            "the solution-mcp card is still not a Stage 3 card"
        );
    }
}
