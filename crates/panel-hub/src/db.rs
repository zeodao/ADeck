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

use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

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
    name            TEXT NOT NULL UNIQUE,
    token_sha256    TEXT NOT NULL UNIQUE,
    last_seen_at_ms INTEGER,
    last_ack_seq_id INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL,
    revoked_at_ms   INTEGER
);

CREATE TABLE IF NOT EXISTS projects (
    project_id          TEXT PRIMARY KEY,
    name                TEXT NOT NULL,
    worker_id           TEXT REFERENCES workers(worker_id),
    current_stage       TEXT NOT NULL,
    baseline_facts_json TEXT,
    baseline_commit_sha TEXT,
    created_at_ms       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS briefs (
    brief_id              TEXT PRIMARY KEY,
    project_id            TEXT NOT NULL REFERENCES projects(project_id),
    requirement_json      TEXT NOT NULL,
    fast_track            INTEGER NOT NULL,
    stage2_substate       TEXT NOT NULL,
    active_round          INTEGER NOT NULL,
    frozen_spec_json      TEXT,
    acceptance_bundle_json TEXT,
    created_at_ms         INTEGER NOT NULL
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
    created_at_ms          INTEGER NOT NULL,
    PRIMARY KEY (brief_id, round)
);

CREATE TABLE IF NOT EXISTS tickets (
    ticket_id             TEXT NOT NULL,
    brief_id              TEXT NOT NULL REFERENCES briefs(brief_id) ON DELETE CASCADE,
    depends_on_json       TEXT NOT NULL,
    spec_json             TEXT NOT NULL,
    status                TEXT NOT NULL,
    retry_count           INTEGER NOT NULL DEFAULT 0,
    verify_report_json    TEXT,
    integration_commit_sha TEXT,
    PRIMARY KEY (brief_id, ticket_id)
);

CREATE TABLE IF NOT EXISTS outbox_commands (
    cmd_id          TEXT PRIMARY KEY,
    worker_id       TEXT NOT NULL REFERENCES workers(worker_id) ON DELETE CASCADE,
    project_id      TEXT,
    seq_id          INTEGER NOT NULL,
    payload_json    TEXT NOT NULL,
    created_at_ms   INTEGER NOT NULL,
    dispatched_at_ms INTEGER,
    acked_at_ms     INTEGER
);

CREATE INDEX IF NOT EXISTS idx_outbox_pending
    ON outbox_commands (worker_id, acked_at_ms, created_at_ms);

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

CREATE INDEX IF NOT EXISTS idx_attention_open
    ON attention_cards (status, priority_score DESC);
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
    /// Human label, e.g. `work-wsl-01`.
    pub name: String,
    /// SHA-256 of the `Node Token`; the plaintext is never stored.
    pub token_sha256: String,
    /// Last authenticated request, in Unix milliseconds.
    pub last_seen_at_ms: Option<i64>,
    /// Highest `seq_id` the worker acknowledged.
    pub last_ack_seq_id: i64,
    /// `active` or `revoked`.
    pub status: String,
    /// Revocation timestamp in Unix milliseconds, when revoked.
    pub revoked_at_ms: Option<i64>,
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

    /// Wrap an existing pool (used by callers that manage their own connection).
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// The underlying connection pool.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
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
    pub async fn insert_worker(
        &self,
        name: &str,
        token_sha256: &str,
        now_ms: i64,
    ) -> Result<String> {
        let worker_id = format!("worker_{}", random_hex(8));
        sqlx::query(
            "INSERT INTO workers \
             (worker_id, name, token_sha256, last_seen_at_ms, last_ack_seq_id, status, revoked_at_ms) \
             VALUES (?, ?, ?, ?, 0, 'active', NULL)",
        )
        .bind(&worker_id)
        .bind(name)
        .bind(token_sha256)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        Ok(worker_id)
    }

    /// Every registered Worker, revoked ones included, for the token console.
    pub async fn workers(&self) -> Result<Vec<WorkerRow>> {
        let rows = sqlx::query(
            "SELECT worker_id, name, token_sha256, last_seen_at_ms, last_ack_seq_id, \
                    status, revoked_at_ms \
             FROM workers ORDER BY name ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(worker_from_row).collect())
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
    async fn opening_a_database_turns_on_wal_normal_synchronous_and_foreign_keys() {
        let (_dir, db) = temp_db().await;

        assert_eq!(db.journal_mode().await.expect("journal_mode"), "wal");
        assert_eq!(db.synchronous().await.expect("synchronous"), 1);
        assert_eq!(db.foreign_keys().await.expect("foreign_keys"), 1);
    }

    #[tokio::test]
    async fn init_creates_every_core_table_and_is_idempotent() {
        let (_dir, db) = temp_db().await;
        // A second boot on an existing database must not fail or drop data.
        db.init().await.expect("init is idempotent");

        let tables = db.table_names().await.expect("table names");
        for expected in CORE_TABLES {
            assert!(
                tables.iter().any(|name| name == expected),
                "missing core table `{expected}` in {tables:?}"
            );
        }
    }

    #[tokio::test]
    async fn foreign_keys_reject_a_session_for_an_unknown_user() {
        let (_dir, db) = temp_db().await;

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

    #[tokio::test]
    async fn worker_token_hashes_are_unique_so_one_token_maps_to_one_worker() {
        let (_dir, db) = temp_db().await;
        let hash = sha256_hex("node-token-plaintext");

        db.insert_worker("work-wsl-01", &hash, 0)
            .await
            .expect("first worker");
        let err = db
            .insert_worker("work-wsl-02", &hash, 0)
            .await
            .expect_err("duplicate token hash must be rejected");
        assert!(matches!(err, DbError::Sql(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_revoked_worker_is_invisible_to_token_lookup_but_still_listed() {
        let (_dir, db) = temp_db().await;
        let hash = sha256_hex("node-token-plaintext");
        let worker_id = db
            .insert_worker("work-wsl-01", &hash, 0)
            .await
            .expect("insert worker");

        assert!(db
            .active_worker_by_token_sha256(&hash)
            .await
            .expect("lookup")
            .is_some());

        assert!(db.revoke_worker(&worker_id, 500).await.expect("revoke"));
        assert!(
            db.active_worker_by_token_sha256(&hash)
                .await
                .expect("lookup")
                .is_none(),
            "a revoked token must never authenticate again"
        );

        let listed = db.workers().await.expect("list workers");
        let revoked = listed
            .iter()
            .find(|worker| worker.worker_id == worker_id)
            .expect("revoked worker stays listed for the token console");
        assert_eq!(revoked.revoked_at_ms, Some(500));
        assert_eq!(revoked.status, "revoked");
    }

    #[tokio::test]
    async fn unknown_worker_cannot_be_revoked() {
        let (_dir, db) = temp_db().await;
        assert!(!db.revoke_worker("nope", 500).await.expect("revoke"));
    }
}
