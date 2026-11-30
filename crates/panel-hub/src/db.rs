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
//! [`Db::init`] is `CREATE … IF NOT EXISTS`, with no migration ledger yet: while the control plane
//! is pre-release, a schema change means deleting the database file and booting again.

use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

use panel_protocol::domain::{
    AcceptanceBundle, AttentionCard, AttentionResolution, AttentionStatus, ComparisonReport,
    ProposalBody, RepoBaselineFacts, RequirementBrief, SanitizedRepoFacts, TicketDAGDraft,
    TicketSpec, VerifyReport,
};
use panel_protocol::state::{Stage2SubState, TicketStatus, WorkflowStage};
use panel_protocol::wire::{WorkerEvent, WorkerEventEnvelope};

use crate::random_hex;

/// Everything that can go wrong while persisting Hub state.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// The SQLite driver or a table constraint rejected the statement.
    #[error("sqlite error: {0}")]
    Sql(#[from] sqlx::Error),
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
            Self::Io(_) | Self::Json { .. } | Self::CorruptState { .. } => false,
        }
    }
}

/// Result alias for [`Db`] operations.
pub type Result<T> = std::result::Result<T, DbError>;

/// The nine core tables the Hub schema guarantees after [`Db::init`].
pub const CORE_TABLES: [&str; 9] = [
    "users",
    "web_sessions",
    "workers",
    "projects",
    "briefs",
    "stage2_rounds",
    "tickets",
    "outbox_commands",
    "attention_cards",
];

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
    project_id          TEXT PRIMARY KEY,
    name                TEXT NOT NULL,
    worker_id           TEXT REFERENCES workers(worker_id),
    current_stage       TEXT NOT NULL,
    baseline_facts_json TEXT,
    baseline_commit_sha TEXT
);

CREATE TABLE IF NOT EXISTS briefs (
    brief_id               TEXT PRIMARY KEY,
    project_id             TEXT NOT NULL REFERENCES projects(project_id),
    requirement_json       TEXT NOT NULL,
    fast_track             INTEGER NOT NULL,
    stage2_substate        TEXT NOT NULL,
    active_round           INTEGER NOT NULL,
    frozen_spec_json       TEXT,
    acceptance_bundle_json TEXT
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
    PRIMARY KEY (brief_id, round)
);

CREATE TABLE IF NOT EXISTS tickets (
    ticket_id              TEXT NOT NULL,
    brief_id               TEXT NOT NULL REFERENCES briefs(brief_id) ON DELETE CASCADE,
    depends_on_json        TEXT NOT NULL,
    spec_json              TEXT NOT NULL,
    status                 TEXT NOT NULL,
    retry_count            INTEGER NOT NULL DEFAULT 0,
    verify_report_json     TEXT,
    integration_commit_sha TEXT,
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
    PRIMARY KEY (worker_id, seq_id)
);

CREATE INDEX IF NOT EXISTS idx_worker_event_log_unapplied
    ON worker_event_log (applied_at_ms, worker_id, seq_id);

CREATE TABLE IF NOT EXISTS attention_cards (
    card_id                  TEXT PRIMARY KEY,
    project_id               TEXT NOT NULL,
    brief_id                 TEXT,
    round                    INTEGER,
    ticket_id                TEXT,
    kind                     TEXT NOT NULL,
    tier                     TEXT NOT NULL,
    downstream_blocked_count INTEGER NOT NULL,
    priority_score           REAL NOT NULL,
    batch_group_id           TEXT,
    payload_json             TEXT NOT NULL,
    resolution_json          TEXT,
    status                   TEXT NOT NULL,
    created_at_ms            INTEGER NOT NULL,
    resolved_at_ms           INTEGER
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
    pub seq_id: i64,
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
    /// The last scanned [`RepoBaselineFacts`], when a Worker has uploaded them.
    pub baseline_facts: Option<RepoBaselineFacts>,
    /// The commit those facts were scanned at.
    pub baseline_commit_sha: Option<String>,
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
}

/// Stage 2.1 artifacts carried into the next round by `Refine MCP Solution`.
#[derive(Debug)]
pub struct CarriedStage2Explore<'a> {
    /// The sanitized facts of the round being refined.
    pub repo_facts: &'a SanitizedRepoFacts,
    /// The Worker's own proposal of the round being refined.
    pub worker_proposal: &'a ProposalBody,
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

    /// Create every core table if it does not exist. Safe to call on every boot.
    pub async fn init(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::raw_sql(SCHEMA_SQL).execute(&mut *tx).await?;
        tx.commit().await?;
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
            seq_id,
            payload_json: payload_json.to_string(),
            created_at_ms,
            dispatched_at_ms: None,
            acked_at_ms: None,
        })
    }

    /// Every directive `worker_id` has not acknowledged yet, in dispatch order.
    ///
    /// Re-delivery is the design: a command stays in this result until the Worker retires it
    /// through `ack_cmd_ids`, which is what makes a crashed Worker recover without Hub state.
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

    /// Stamp `dispatched_at_ms` on `cmd_ids`, keeping the first dispatch time. Returns how many
    /// rows this call stamped.
    pub async fn mark_outbox_dispatched(&self, cmd_ids: &[String], now_ms: i64) -> Result<u64> {
        let mut stamped = 0;
        for cmd_id in cmd_ids {
            let result = sqlx::query(
                "UPDATE outbox_commands SET dispatched_at_ms = ? \
                 WHERE cmd_id = ? AND dispatched_at_ms IS NULL",
            )
            .bind(now_ms)
            .bind(cmd_id)
            .execute(&self.pool)
            .await?;
            stamped += result.rows_affected();
        }
        Ok(stamped)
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
    /// [`Self::mark_worker_events_applied`], so a Hub that dies between ingestion and application
    /// replays exactly the events it owed.
    pub async fn pending_worker_events(
        &self,
        worker_id: Option<&str>,
    ) -> Result<Vec<WorkerEventEnvelope>> {
        let rows = match worker_id {
            Some(worker_id) => {
                sqlx::query(
                    "SELECT worker_id, seq_id, emitted_at_ms, payload_json \
                     FROM worker_event_log \
                     WHERE applied_at_ms IS NULL AND worker_id = ? \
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
                     WHERE applied_at_ms IS NULL ORDER BY worker_id ASC, seq_id ASC",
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

    /// How many ingested events of `worker_id` are still waiting for their state-machine effect.
    pub async fn unapplied_worker_event_count(&self, worker_id: &str) -> Result<i64> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM worker_event_log \
             WHERE worker_id = ? AND applied_at_ms IS NULL",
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

    // -- Stage 1 -> Stage 2: projects, briefs, rounds and attention cards --
    //
    // Written for `workflow_engine` (M2-T3), which owns the Stage 2 state machine but no SQL: the
    // engine decides *which* row changes and this module decides *how*, exactly as the Worker
    // gateway does for the outbox.

    /// Persist a bound repository as a `projects` row and return its `project_id`.
    pub async fn insert_project(&self, name: &str, worker_id: &str) -> Result<String> {
        let project_id = format!("project_{}", random_hex(8));
        sqlx::query(
            "INSERT INTO projects \
             (project_id, name, worker_id, current_stage, baseline_facts_json, baseline_commit_sha) \
             VALUES (?, ?, ?, ?, NULL, NULL)",
        )
        .bind(&project_id)
        .bind(name)
        .bind(worker_id)
        .bind(wire(&WorkflowStage::Discuss, "projects.current_stage")?)
        .execute(&self.pool)
        .await?;
        Ok(project_id)
    }

    /// Persist a repository that no Worker owns yet, returning its `project_id`.
    ///
    /// A project is usually bound to a Worker at creation; this is the path for the console
    /// registering a repository before the workstation that holds it has been issued a token.
    pub async fn insert_project_unbound(&self, name: &str) -> Result<String> {
        let project_id = format!("project_{}", random_hex(8));
        sqlx::query(
            "INSERT INTO projects \
             (project_id, name, worker_id, current_stage, baseline_facts_json, baseline_commit_sha) \
             VALUES (?, ?, NULL, ?, NULL, NULL)",
        )
        .bind(&project_id)
        .bind(name)
        .bind(wire(&WorkflowStage::Discuss, "projects.current_stage")?)
        .execute(&self.pool)
        .await?;
        Ok(project_id)
    }

    /// Load one project with its Stage 1 baseline cache.
    pub async fn project(&self, project_id: &str) -> Result<Option<ProjectRow>> {
        let row = sqlx::query(
            "SELECT project_id, name, worker_id, current_stage, baseline_facts_json, \
                    baseline_commit_sha \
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
            "SELECT project_id, name, worker_id, current_stage, baseline_facts_json, \
                    baseline_commit_sha \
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
              frozen_spec_json, acceptance_bundle_json) \
             VALUES (?, ?, ?, ?, ?, ?, NULL, NULL)",
        )
        .bind(&brief.brief_id)
        .bind(&brief.project_id)
        .bind(requirement_json)
        .bind(i64::from(brief.fast_track))
        .bind(wire(stage2_substate, "briefs.stage2_substate")?)
        .bind(i64::from(first_round))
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

    /// Load one frozen brief and where its Stage 2 round stands.
    pub async fn brief(&self, brief_id: &str) -> Result<Option<BriefRow>> {
        let row = sqlx::query(
            "SELECT brief_id, project_id, requirement_json, fast_track, stage2_substate, \
                    active_round \
             FROM briefs WHERE brief_id = ?",
        )
        .bind(brief_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(brief_from_row).transpose()
    }

    /// Every brief of `project_id`, newest last — the Stage 1 list read model.
    pub async fn briefs(&self, project_id: &str) -> Result<Vec<BriefRow>> {
        let rows = sqlx::query(
            "SELECT brief_id, project_id, requirement_json, fast_track, stage2_substate, \
                    active_round \
             FROM briefs WHERE project_id = ? ORDER BY rowid ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(brief_from_row).collect()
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
        let next_substate = if claim.fast_track {
            Stage2SubState::WorkerExploring
        } else {
            Stage2SubState::McpSolving
        };

        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE stage2_rounds SET repo_facts_json = ?, worker_proposal_json = ? \
             WHERE brief_id = ? AND round = ? AND worker_proposal_json IS NULL",
        )
        .bind(facts_json)
        .bind(proposal_json)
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
            )),
            None => None,
        };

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

        if let Some((facts_json, proposal_json)) = carried {
            sqlx::query(
                "UPDATE stage2_rounds SET repo_facts_json = ?, worker_proposal_json = ? \
                 WHERE brief_id = ? AND round = ?",
            )
            .bind(facts_json)
            .bind(proposal_json)
            .bind(advance.brief_id)
            .bind(i64::from(advance.next_round))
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
            sqlx::query(
                "UPDATE stage2_rounds SET comparison_report_json = ? \
                 WHERE brief_id = ? AND round = ?",
            )
            .bind(report_json)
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
                    mcp_task_id, mcp_proposal_json, comparison_report_json \
             FROM stage2_rounds WHERE brief_id = ? AND round = ?",
        )
        .bind(brief_id)
        .bind(i64::from(round))
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(round_from_row).transpose()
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
                  verify_report_json, integration_commit_sha) \
                 VALUES (?, ?, ?, ?, ?, 0, NULL, NULL)",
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
                    verify_report_json, integration_commit_sha \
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
                    verify_report_json, integration_commit_sha \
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
                    verify_report_json, integration_commit_sha \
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
         (card_id, project_id, brief_id, round, ticket_id, kind, tier, \
          downstream_blocked_count, priority_score, batch_group_id, payload_json, \
          resolution_json, status, created_at_ms, resolved_at_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, NULL)",
    )
    .bind(&card.card_id)
    .bind(&card.project_id)
    .bind(&card.brief_id)
    .bind(card.proposal_round.map(i64::from))
    .bind(&card.ticket_id)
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
    let affected = sqlx::query(
        "UPDATE tickets SET status = ?, \
                verify_report_json = COALESCE(?, verify_report_json), \
                integration_commit_sha = COALESCE(?, integration_commit_sha), \
                retry_count = COALESCE(?, retry_count) \
         WHERE brief_id = ? AND ticket_id = ? AND status = ?",
    )
    .bind(wire(&transition.next, "tickets.status")?)
    .bind(verify_report_json)
    .bind(transition.integration_commit_sha)
    .bind(transition.retry_count.map(i64::from))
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

fn project_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<ProjectRow> {
    Ok(ProjectRow {
        project_id: row.get("project_id"),
        name: row.get("name"),
        worker_id: row.get("worker_id"),
        current_stage: from_wire(
            "projects.current_stage",
            &row.get::<String, _>("current_stage"),
        )?,
        baseline_facts: optional_json_column(
            "projects.baseline_facts_json",
            row.get("baseline_facts_json"),
        )?,
        baseline_commit_sha: row.get("baseline_commit_sha"),
    })
}

fn brief_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<BriefRow> {
    let requirement_json: String = row.get("requirement_json");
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
    })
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
            card_id: card_id.to_string(),
            answer_to: None,
            tier2_approval: None,
            project_id: "project-1".to_string(),
            brief_id: brief_id.to_string(),
            proposal_round: Some(round),
            ticket_id: None,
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
}
