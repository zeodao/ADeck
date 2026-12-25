//! Enterprise-proxy-friendly outbound link to `panel-hub`.
//!
//! The Worker only ever makes **outbound** HTTPS connections (`GLOSSARY.md` §1: `panel-worker`
//! "only makes outbound HTTPS connections to `panel-hub`"), and it has to survive a corporate
//! network that inspects TLS, forces an `HTTPS_PROXY`, and cuts idle connections after 30–60
//! seconds. This module delivers exactly that, in three pieces:
//!
//! * [`HubLinkConfig`] — TLS trust (system roots via `rustls-native-certs`, plus an optional
//!   `custom_ca_cert_path` PEM), proxy routing ([`ProxyConfig`], defaulting to `HTTPS_PROXY`), the
//!   `~/.panel/worker-state.db` WAL queue location, and the 25-second long-poll ceiling.
//! * [`OutboundEventQueue`] — the durable offline buffer. Every [`WorkerEvent`] is persisted with a
//!   monotonic `seq_id` **before** it is transmitted, so a disconnect loses nothing; `seq_id` is
//!   the event's identity, which is what makes a retried upload idempotent for the Hub
//!   (`panel-protocol::wire` documents the `(worker_id, seq_id)` dedupe).
//! * [`HubLink`] — the lifecycle: [`HubLink::reconnect`] sends `POST /api/v1/worker/reconcile`
//!   first and only then drains the queue in ascending `seq_id` order, [`HubLink::poll`] holds the
//!   25s long poll, [`HubLink::emit`] saves-then-sends, and [`HubLink::run`] drives the whole
//!   `Connecting → Active → BackoffRetry` machine — concurrent long poll and periodic flush — until
//!   a shutdown future resolves.
//!
//! Vocabulary follows `GLOSSARY.md` §5: the Worker keeps a **Reconcile Snapshot** of the sessions
//! it is actually running, and replays its **WAL event buffer** in order after a reconnect.
//!
//! Two further obligations ride on the same connection. [`HubLink::flush`] uploads the `cmd_id`s the
//! Worker owes an acknowledgement for, and those are independent of the queue: an **ack-only** batch
//! is a real upload, because a command that produced no event is only retired once the Hub is told it
//! completed. And the [`ReconcileDirective`] the Hub answers with is what the driver acts on — abort
//! these sessions, keep waiting on those commands, re-queue this one — so [`HubLink::run`] publishes
//! it (see [`HubLink::subscribe_reconcile`]) instead of discarding it.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use panel_protocol::{
    ActiveSessionReport, HubCommandEnvelope, ReconcileDirective, ReconcileSnapshot, WorkerEvent,
    WorkerEventBatch, WorkerEventEnvelope,
};
use reqwest::StatusCode;
use rusqlite::{params, Connection, OptionalExtension};
use tokio::sync::mpsc;

use crate::{now_unix_millis, panel_home_dir};

/// The Hub's worker-gateway endpoints (`panel-hub` M2 `worker_gateway`).
pub struct WorkerGatewayEndpoints;

impl WorkerGatewayEndpoints {
    /// `POST`: align the Worker's live sessions and `seq_id` with the Hub outbox.
    pub const RECONCILE: &'static str = "/api/v1/worker/reconcile";
    /// `POST`: upload one batch of `WorkerEventEnvelope`s plus the retired `ack_cmd_ids`.
    pub const EVENTS: &'static str = "/api/v1/worker/events";
    /// `GET`: the 25-second long poll for pending [`HubCommandEnvelope`]s.
    pub const POLL: &'static str = "/api/v1/worker/poll";
    /// The query parameter carrying the long-poll ceiling, in seconds.
    pub const POLL_TIMEOUT_PARAM: &'static str = "timeout_s";

    /// The long-poll path with its ceiling rendered, e.g. `?timeout_s=25`.
    pub fn poll_path(timeout: Duration) -> String {
        format!(
            "{}?{}={}",
            Self::POLL,
            Self::POLL_TIMEOUT_PARAM,
            timeout.as_secs()
        )
    }
}

/// The long-poll ceiling: 25 seconds, deliberately below the 30–60s idle cut of enterprise
/// proxies and load balancers, so the poll closes cleanly instead of being severed mid-flight.
pub const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(25);

/// Extra slack over [`DEFAULT_POLL_TIMEOUT`] before the client itself gives up on a poll.
pub const POLL_TIMEOUT_SLACK: Duration = Duration::from_secs(10);

/// The default connect timeout for a Hub request.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The WAL queue's file name inside `~/.panel`.
pub const STATE_DB_FILE: &str = "worker-state.db";

/// How many buffered events one upload batch carries.
pub const DEFAULT_FLUSH_BATCH_SIZE: usize = 100;

/// Backoff floor for the `BackoffRetry` state.
pub const BACKOFF_BASE: Duration = Duration::from_millis(500);

/// Backoff ceiling for the `BackoffRetry` state.
pub const BACKOFF_CAP: Duration = Duration::from_secs(30);

/// The highest exponent the backoff schedule uses, so `1u64 << exponent` never overflows and the
/// cap is reached long before the shift stops making sense.
pub const BACKOFF_MAX_EXPONENT: u32 = 16;

/// The jitter window, as a fraction of the capped delay: `capped / BACKOFF_JITTER_DIVISOR`.
pub const BACKOFF_JITTER_DIVISOR: u64 = 4;

/// How many upload batches one reconnect drain may send before it declares the Hub stalled.
///
/// A compliant Hub acknowledges everything it applied, so a drain needs one batch per
/// [`DEFAULT_FLUSH_BATCH_SIZE`] of backlog; this cap only exists to bound a pathological peer.
pub const MAX_RECONNECT_DRAIN_BATCHES: usize = 256;

/// How many batches one `Active` flush burst may send before it waits for the next interval.
///
/// `flush()` answers `Ok(Some(batch))` whenever the POST succeeded, even if the Hub's ack retired
/// nothing, so an unguarded `while let Ok(Some(_))` re-posts the same batch for as long as the peer
/// keeps answering `200`. The same bound as the reconnect drain applies: the burst ends, and the
/// loop retries after [`DEFAULT_FLUSH_INTERVAL`] instead of spinning.
pub const MAX_ACTIVE_FLUSH_BATCHES: usize = MAX_RECONNECT_DRAIN_BATCHES;

/// How often the `Active` state retries the WAL queue even when no new event was emitted.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// How long `Active` pauses after the Hub answers a poll with nothing.
///
/// A compliant Hub holds the poll for [`DEFAULT_POLL_TIMEOUT`], so this only matters against a Hub
/// that answers `204` immediately: without the pause the driver would spin.
pub const POLL_IDLE_INTERVAL: Duration = Duration::from_millis(250);

/// The `Authorization` scheme the Hub expects on every Worker request.
pub const NODE_TOKEN_SCHEME: &str = "Bearer";

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// How `hub_link` decides whether to route through a proxy.
///
/// An explicit choice is part of the type so a test, or an operator pinning a project to a
/// direct link, never inherits a stray `HTTPS_PROXY` from the shell.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProxyConfig {
    /// Read `HTTPS_PROXY` / `https_proxy` from the environment, then `ALL_PROXY` / `all_proxy`.
    #[default]
    FromEnvironment,
    /// Route every request through this proxy URL, e.g. `http://proxy.corp.internal:3128`.
    Explicit(String),
    /// Never proxy, even when the environment sets one.
    Disabled,
}

impl ProxyConfig {
    /// The proxy URL to use, resolved against this process's environment.
    pub fn resolve(&self) -> Option<String> {
        self.resolve_with(|key| std::env::var(key).ok())
    }

    /// The proxy URL to use, resolved against a caller-supplied environment lookup.
    ///
    /// `https_proxy` is the conventional lowercase spelling and is honoured even when the
    /// uppercase variable is unset, because shells disagree about which one is authoritative.
    pub fn resolve_with(&self, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
        match self {
            ProxyConfig::Disabled => None,
            ProxyConfig::Explicit(url) => non_empty(url.clone()),
            ProxyConfig::FromEnvironment => {
                ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
                    .iter()
                    .filter_map(|key| lookup(key))
                    .find_map(non_empty)
            }
        }
    }
}

/// Trims a value and drops it when it carries no URL.
fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Everything `hub_link` needs to reach one Hub as one Worker.
#[derive(Debug, Clone)]
pub struct HubLinkConfig {
    /// Base URL of the Hub, e.g. `https://hub.example.com`.
    pub hub_base_url: String,
    /// The Worker identity the Hub deduplicates `(worker_id, seq_id)` by.
    pub worker_id: String,
    /// The Worker `Node Token`, sent as `Authorization: Bearer <token>`.
    pub node_token: String,
    /// Optional PEM file with the corporate root CA that terminates the enterprise TLS proxy.
    pub custom_ca_cert_path: Option<PathBuf>,
    /// How outbound requests are routed.
    pub proxy: ProxyConfig,
    /// The SQLite WAL file the offline queue lives in.
    pub state_db_path: PathBuf,
    /// The long-poll ceiling sent as `?timeout_s=`.
    pub poll_timeout: Duration,
    /// The TCP connect timeout.
    pub connect_timeout: Duration,
    /// How many buffered events one upload batch carries.
    pub flush_batch_size: usize,
    /// How often the `Active` state retries the WAL queue without a new event.
    pub flush_interval: Duration,
}

impl HubLinkConfig {
    /// A config pointed at one Hub, with the default 25s long poll and no custom CA.
    pub fn new(
        hub_base_url: impl Into<String>,
        worker_id: impl Into<String>,
        node_token: impl Into<String>,
        state_db_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            hub_base_url: hub_base_url.into(),
            worker_id: worker_id.into(),
            node_token: node_token.into(),
            custom_ca_cert_path: None,
            proxy: ProxyConfig::FromEnvironment,
            state_db_path: state_db_path.into(),
            poll_timeout: DEFAULT_POLL_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            flush_batch_size: DEFAULT_FLUSH_BATCH_SIZE,
            flush_interval: DEFAULT_FLUSH_INTERVAL,
        }
    }

    /// A config whose WAL queue lives at `~/.panel/worker-state.db`.
    ///
    /// Returns `None` when the process has no `HOME`, because without it the daemon has nowhere
    /// durable to buffer events and must not pretend the link is safe to start.
    pub fn with_default_state_db(
        hub_base_url: impl Into<String>,
        worker_id: impl Into<String>,
        node_token: impl Into<String>,
    ) -> Option<Self> {
        Self::with_default_state_db_in(panel_home_dir(), hub_base_url, worker_id, node_token)
    }

    /// [`Self::with_default_state_db`] against an explicit panel directory, so both the "has a
    /// `HOME`" and the "`HOME`-less process" branches are testable.
    pub fn with_default_state_db_in(
        panel_dir: Option<PathBuf>,
        hub_base_url: impl Into<String>,
        worker_id: impl Into<String>,
        node_token: impl Into<String>,
    ) -> Option<Self> {
        let state_db_path = panel_dir?.join(STATE_DB_FILE);
        Some(Self::new(
            hub_base_url,
            worker_id,
            node_token,
            state_db_path,
        ))
    }

    /// Trusts an additional PEM root certificate, for a TLS-inspecting corporate gateway.
    pub fn with_custom_ca_cert(mut self, path: impl Into<PathBuf>) -> Self {
        self.custom_ca_cert_path = Some(path.into());
        self
    }

    /// Overrides proxy routing.
    pub fn with_proxy(mut self, proxy: ProxyConfig) -> Self {
        self.proxy = proxy;
        self
    }

    /// Overrides the long-poll ceiling; the Hub is told this value, so it can bound its own wait.
    pub fn with_poll_timeout(mut self, poll_timeout: Duration) -> Self {
        self.poll_timeout = poll_timeout;
        self
    }

    /// Overrides the upload batch size.
    pub fn with_flush_batch_size(mut self, flush_batch_size: usize) -> Self {
        self.flush_batch_size = flush_batch_size.max(1);
        self
    }

    /// Overrides how often the `Active` state retries the WAL queue.
    pub fn with_flush_interval(mut self, flush_interval: Duration) -> Self {
        self.flush_interval = flush_interval;
        self
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why `hub_link` could not build the link, buffer an event, or finish a request.
#[derive(Debug, thiserror::Error)]
pub enum HubLinkError {
    /// The local WAL queue (SQLite) refused the operation.
    #[error("hub link state database failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The local filesystem refused the operation (state DB directory, custom CA file).
    #[error("io failed for {path}: {source}")]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The custom CA file is not a PEM certificate.
    #[error("custom CA certificate {path} is not a usable PEM certificate")]
    InvalidCustomCa {
        /// The file that was rejected.
        path: PathBuf,
    },
    /// The configured proxy URL is not a URL.
    #[error("proxy URL {url} is not usable: {reason}")]
    InvalidProxy {
        /// The configured URL.
        url: String,
        /// Why it was rejected.
        reason: String,
    },
    /// The Hub could not be reached, or the TLS handshake failed.
    #[error("hub request {endpoint} failed: {source}")]
    Transport {
        /// The endpoint that was attempted.
        endpoint: String,
        /// The underlying transport error.
        #[source]
        source: reqwest::Error,
    },
    /// The Hub answered with a status the link cannot use.
    #[error("hub answered {endpoint} with {status}")]
    UnexpectedStatus {
        /// The endpoint that was attempted.
        endpoint: String,
        /// The status the Hub returned.
        status: u16,
    },
    /// The Worker `Node Token` was rejected or revoked.
    #[error("hub rejected the node token for {endpoint}")]
    Unauthorized {
        /// The endpoint that was attempted.
        endpoint: String,
    },
    /// The Hub kept answering without retiring any buffered event.
    ///
    /// Retrying would re-post the same batch forever, so the link parks itself in
    /// `BackoffRetry` and reports the highest `seq_id` the Hub had accepted.
    #[error("hub stopped acknowledging buffered events at seq_id {last_accepted_seq_id}")]
    StalledAck {
        /// The Hub's highest accepted `seq_id` when the drain gave up.
        last_accepted_seq_id: u64,
    },
    /// The command consumer was dropped, so there is nobody left to dispatch directives to.
    #[error("the Hub command consumer was dropped; stopping the link")]
    CommandConsumerGone,
    /// The Hub's response body did not match the wire contract.
    #[error("hub response for {endpoint} is not valid JSON: {source}")]
    Json {
        /// The endpoint whose body failed to parse.
        endpoint: String,
        /// The underlying serde error.
        #[source]
        source: serde_json::Error,
    },
}

impl HubLinkError {
    fn transport(endpoint: &str, source: reqwest::Error) -> Self {
        Self::Transport {
            endpoint: endpoint.to_string(),
            source,
        }
    }

    fn json(endpoint: &str, source: serde_json::Error) -> Self {
        Self::Json {
            endpoint: endpoint.to_string(),
            source,
        }
    }
}

// ---------------------------------------------------------------------------
// Offline WAL queue
// ---------------------------------------------------------------------------

/// The Hub's answer to `POST /api/v1/worker/events`, re-exported under its protocol name.
///
/// The Worker only reads `last_accepted_seq_id` — the Hub's new `last_ack_seq_id`, up to which the
/// local WAL queue is retired — but the type is the protocol's single definition rather than a
/// hand-copied subset, so a change on the Hub side cannot silently leave this crate parsing a stale
/// envelope. There is deliberately no crate-local alias: one wire type, one name
/// (`GLOSSARY.md` §5).
pub use panel_protocol::wire::EventsAccepted;

/// One upload batch the Hub accepted.
#[derive(Debug, Clone, PartialEq)]
pub struct FlushedBatch {
    /// The events in the batch, ascending by `seq_id`.
    pub events: Vec<WorkerEventEnvelope>,
    /// The `cmd_id`s retired in the batch.
    pub acked_cmd_ids: Vec<String>,
    /// The Hub's new `last_ack_seq_id` after applying the batch.
    pub last_accepted_seq_id: u64,
}

/// What [`HubLink::emit`] did with one event.
#[derive(Debug, Clone, PartialEq)]
pub struct EmitOutcome {
    /// The persisted envelope, carrying the `seq_id` the Hub deduplicates by.
    pub envelope: WorkerEventEnvelope,
    /// True when the upload that followed the write succeeded; false when the event is only
    /// buffered and the next reconnect will replay it.
    pub delivered: bool,
}

/// The durable offline buffer: `WorkerEvent`s persisted with a monotonic `seq_id`.
///
/// The queue is synchronous on purpose. A SQLite `INSERT` on a WAL database is a local
/// microsecond-scale write, and keeping the type I/O-bound-free means the whole offline
/// guarantee is testable without an async runtime — `HubLink` wraps it in a mutex for the
/// daemon's concurrent tasks.
pub struct OutboundEventQueue {
    conn: Connection,
    path: PathBuf,
}

impl std::fmt::Debug for OutboundEventQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundEventQueue")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl OutboundEventQueue {
    /// Opens (or creates) the queue at `path` in SQLite WAL mode.
    ///
    /// `WAL` keeps the write cheap and the database readable while the daemon is mid-write, which
    /// is exactly the profile of an offline buffer that is being appended to on the hot path.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, HubLinkError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|source| HubLinkError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
        }

        let conn = Connection::open(&path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS outbound_events (
                 seq_id INTEGER PRIMARY KEY AUTOINCREMENT,
                 worker_id TEXT NOT NULL,
                 emitted_at_ms INTEGER NOT NULL,
                 envelope_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS outbound_events_pending
                 ON outbound_events (worker_id, seq_id);
             CREATE TABLE IF NOT EXISTS worker_sync_state (
                 worker_id TEXT PRIMARY KEY,
                 last_ack_seq_id INTEGER NOT NULL DEFAULT 0
             );",
        )?;

        Ok(Self { conn, path })
    }

    /// The file this queue is persisted in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The SQLite journal mode in force; `wal` on a file-backed queue.
    pub fn journal_mode(&self) -> Result<String, HubLinkError> {
        let mode = self
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?;
        Ok(mode.to_lowercase())
    }

    /// Persists `event` with the next `seq_id` and its observation time.
    ///
    /// The row is written inside one transaction and `seq_id` comes from SQLite's
    /// `AUTOINCREMENT` counter, so sequence numbers are strictly increasing and never reused —
    /// even if an event is later retired. That is the identity the Hub deduplicates by.
    pub fn enqueue(
        &mut self,
        worker_id: &str,
        event: WorkerEvent,
    ) -> Result<WorkerEventEnvelope, HubLinkError> {
        self.enqueue_at(worker_id, event, now_unix_millis())
    }

    /// [`Self::enqueue`] with an explicit observation timestamp.
    pub fn enqueue_at(
        &mut self,
        worker_id: &str,
        event: WorkerEvent,
        emitted_at_ms: i64,
    ) -> Result<WorkerEventEnvelope, HubLinkError> {
        let transaction = self.conn.transaction()?;
        transaction.execute(
            "INSERT INTO outbound_events (worker_id, emitted_at_ms, envelope_json)
             VALUES (?1, ?2, '')",
            params![worker_id, emitted_at_ms],
        )?;
        let seq_id = transaction.last_insert_rowid().max(0) as u64;
        let envelope = WorkerEventEnvelope {
            seq_id,
            worker_id: worker_id.to_string(),
            emitted_at_ms,
            event,
        };
        let envelope_json =
            serde_json::to_string(&envelope).map_err(|source| HubLinkError::Json {
                endpoint: "outbound_events".to_string(),
                source,
            })?;
        transaction.execute(
            "UPDATE outbound_events SET envelope_json = ?1 WHERE seq_id = ?2",
            params![envelope_json, seq_id as i64],
        )?;
        transaction.commit()?;
        Ok(envelope)
    }

    /// Every unacknowledged event for `worker_id`, ascending by `seq_id`.
    pub fn pending(
        &self,
        worker_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkerEventEnvelope>, HubLinkError> {
        let mut statement = self.conn.prepare(
            "SELECT envelope_json FROM outbound_events
             WHERE worker_id = ?1 ORDER BY seq_id ASC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![worker_id, limit as i64], |row| {
            row.get::<_, String>(0)
        })?;

        let mut events = Vec::new();
        for row in rows {
            let envelope_json = row?;
            let envelope: WorkerEventEnvelope =
                serde_json::from_str(&envelope_json).map_err(|source| HubLinkError::Json {
                    endpoint: "outbound_events".to_string(),
                    source,
                })?;
            events.push(envelope);
        }
        Ok(events)
    }

    /// The pending count for `worker_id`.
    pub fn pending_len(&self, worker_id: &str) -> Result<usize, HubLinkError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM outbound_events WHERE worker_id = ?1",
            params![worker_id],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// The highest `seq_id` ever assigned by this queue, whether or not it is still pending.
    ///
    /// This is what a [`ReconcileSnapshot`] reports as `reported_seq_id`: it must not go backwards
    /// when a batch is acknowledged, or the Hub would think the Worker lost events.
    pub fn highest_assigned_seq_id(&self) -> Result<u64, HubLinkError> {
        let seq_id: i64 = self.conn.query_row(
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'outbound_events'), 0)",
            [],
            |row| row.get(0),
        )?;
        Ok(seq_id.max(0) as u64)
    }

    /// The highest `seq_id` the Hub has acknowledged for `worker_id`; `0` before any upload.
    pub fn last_ack_seq_id(&self, worker_id: &str) -> Result<u64, HubLinkError> {
        let seq_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT last_ack_seq_id FROM worker_sync_state WHERE worker_id = ?1",
                params![worker_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(seq_id.unwrap_or(0).max(0) as u64)
    }

    /// Retires every event up to and including `seq_id`, and records it as acknowledged.
    ///
    /// Returns how many pending rows were retired.
    pub fn ack_through(&mut self, worker_id: &str, seq_id: u64) -> Result<usize, HubLinkError> {
        let seq_id_param = seq_id.min(i64::MAX as u64) as i64;
        let transaction = self.conn.transaction()?;
        transaction.execute(
            "INSERT INTO worker_sync_state (worker_id, last_ack_seq_id) VALUES (?1, 0)
             ON CONFLICT(worker_id) DO NOTHING",
            params![worker_id],
        )?;
        let retired = transaction.execute(
            "DELETE FROM outbound_events WHERE worker_id = ?1 AND seq_id <= ?2",
            params![worker_id, seq_id_param],
        )?;
        transaction.execute(
            "UPDATE worker_sync_state SET last_ack_seq_id = ?2
             WHERE worker_id = ?1 AND last_ack_seq_id < ?2",
            params![worker_id, seq_id_param],
        )?;
        transaction.commit()?;
        Ok(retired)
    }
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// The `hub_link` lifecycle state machine.
///
/// `Connecting` (reconcile) → `Active` (long poll + ordered flush) → `BackoffRetry` (exponential
/// backoff with jitter) → `Connecting` again.
///
/// State is owned by the lifecycle driver: [`HubLink::run`] and its connecting step
/// [`HubLink::reconnect`] are the only writers. The single-shot operations — [`HubLink::poll`],
/// [`HubLink::flush`], [`HubLink::emit`] — report their outcome in their return value and never
/// move the state, so a concurrent `emit` cannot discard the driver's backoff counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubLinkState {
    /// Reconciling with the Hub; no long poll has succeeded yet.
    Connecting,
    /// Reconcile succeeded; the link is polling and flushing.
    Active,
    /// The last attempt failed; wait [`backoff_delay`] before trying again.
    BackoffRetry {
        /// How many consecutive failures preceded this state.
        attempt: u32,
    },
}

/// What [`HubLink::reconnect`] did, for logging and for the daemon's own assertions.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileOutcome {
    /// The Hub's directive: what to abort, keep waiting on, and re-queue.
    pub directive: ReconcileDirective,
    /// The events the reconnect drained from the WAL queue, in ascending `seq_id` order.
    pub flushed: Vec<WorkerEventEnvelope>,
    /// The Hub's `last_ack_seq_id` after the drain, or `None` when nothing was buffered.
    pub last_accepted_seq_id: Option<u64>,
}

/// One `Active` flush burst: how many batches it has sent and where the Hub's ack stood.
///
/// The burst exists to drain a backlog quickly, and it has exactly three exits — the queue is empty
/// (`flush()` answered `Ok(None)`), the Hub's acknowledged position stopped advancing, or
/// [`MAX_ACTIVE_FLUSH_BATCHES`] batches went out. This type is that policy, so it is testable
/// without a peer that misbehaves on demand.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FlushBurst {
    batches: usize,
    previous_ack: Option<u64>,
}

impl FlushBurst {
    /// Record one accepted batch; `false` means the burst is over.
    fn record(&mut self, last_accepted_seq_id: u64) -> bool {
        self.batches += 1;
        let stalled = self
            .previous_ack
            .is_some_and(|previous| last_accepted_seq_id <= previous);
        self.previous_ack = Some(last_accepted_seq_id);
        !stalled && self.batches < MAX_ACTIVE_FLUSH_BATCHES
    }
}

/// The outbound seam `local_ipc` uses to persist a sanitized event before it is transmitted.
///
/// The method is synchronous and must not block on the network: the guarantee is *durability*, not
/// delivery, so an offline Hub is not an error at the IPC boundary.
pub trait OutboundEventSink: Send + Sync {
    /// Persists `event` in the WAL queue and returns the envelope with its assigned `seq_id`.
    fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError>;
}

/// Exponential backoff with subtractive jitter, capped at [`BACKOFF_CAP`].
///
/// `jitter_seed` keeps the function pure so the retry policy is testable; the daemon passes
/// [`now_unix_millis`] as the seed. The jitter only ever shortens the wait, so a fleet of Workers
/// that reconnects at once spreads out instead of synchronising on the same instant.
pub fn backoff_delay(attempt: u32, jitter_seed: u64) -> Duration {
    let exponent = attempt.min(BACKOFF_MAX_EXPONENT);
    let base_millis = BACKOFF_BASE.as_millis() as u64;
    let cap_millis = BACKOFF_CAP.as_millis() as u64;
    let capped = base_millis.saturating_mul(1u64 << exponent).min(cap_millis);
    let jitter_window = capped / BACKOFF_JITTER_DIVISOR;
    let jitter = if jitter_window == 0 {
        0
    } else {
        jitter_seed % (jitter_window + 1)
    };
    Duration::from_millis(capped - jitter)
}

/// Formats an error together with its `source()` chain so nested TLS/transport causes are visible.
fn format_error_chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(cause) = current {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        current = cause.source();
    }
    out
}

/// The link itself: TLS trust, proxy routing, the WAL queue, and the long-poll loop's primitives.
pub struct HubLink {
    config: HubLinkConfig,
    http: reqwest::Client,
    queue: Mutex<OutboundEventQueue>,
    sessions: Mutex<Vec<ActiveSessionReport>>,
    pending_acks: Mutex<Vec<String>>,
    state: Mutex<HubLinkState>,
    /// Stage 3 briefs the restart reconcile judged ledger-sealed with no live session
    /// (`ticket 03`); reported in every [`ReconcileSnapshot`] so the Hub suppresses the crash
    /// recovery card for them while the Worker auto-completes them.
    sealed_implement_briefs: Mutex<Vec<String>>,
    /// Directives handed to the lifecycle driver by [`HubLink::run`].
    reconcile_taps: Mutex<Vec<mpsc::UnboundedSender<ReconcileDirective>>>,
}

impl std::fmt::Debug for HubLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubLink")
            .field("hub_base_url", &self.config.hub_base_url)
            .field("worker_id", &self.config.worker_id)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl HubLink {
    /// Builds the link: trusts system roots plus [`HubLinkConfig::custom_ca_cert_path`], routes
    /// through the configured proxy, and opens the WAL queue.
    pub fn new(config: HubLinkConfig) -> Result<Self, HubLinkError> {
        let http = Self::build_client(&config)?;
        let queue = OutboundEventQueue::open(config.state_db_path.clone())?;
        Ok(Self {
            config,
            http,
            queue: Mutex::new(queue),
            sessions: Mutex::new(Vec::new()),
            pending_acks: Mutex::new(Vec::new()),
            state: Mutex::new(HubLinkState::Connecting),
            sealed_implement_briefs: Mutex::new(Vec::new()),
            reconcile_taps: Mutex::new(Vec::new()),
        })
    }

    /// The config this link was built with.
    pub fn config(&self) -> &HubLinkConfig {
        &self.config
    }

    /// The offline WAL queue, for assertions that need the buffered envelopes themselves.
    ///
    /// Durability is the queue's contract, so a test (or a diagnostic) reads what is owed rather
    /// than inferring it from the link's lifecycle state.
    pub fn queue(&self) -> std::sync::MutexGuard<'_, OutboundEventQueue> {
        self.lock_queue()
    }

    /// The current lifecycle state.
    pub fn state(&self) -> HubLinkState {
        *self.lock(&self.state)
    }

    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_queue(&self) -> MutexGuard<'_, OutboundEventQueue> {
        self.lock(&self.queue)
    }

    fn build_client(config: &HubLinkConfig) -> Result<reqwest::Client, HubLinkError> {
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("panel-worker/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(config.connect_timeout)
            .timeout(config.poll_timeout + POLL_TIMEOUT_SLACK);

        if let Some(path) = &config.custom_ca_cert_path {
            let pem = std::fs::read(path).map_err(|source| HubLinkError::Io {
                path: path.clone(),
                source,
            })?;
            // A bundle is accepted (corporate roots usually ship as a chain), but a file with no
            // certificate at all fails here rather than at the first handshake.
            let certificates = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| HubLinkError::InvalidCustomCa { path: path.clone() })?;
            if certificates.is_empty() {
                return Err(HubLinkError::InvalidCustomCa { path: path.clone() });
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }

        builder = match config.proxy.resolve() {
            Some(url) => {
                // `Proxy::https` (not `::all`): the Hub is HTTPS-only by contract, so plain-HTTP
                // requests must never be silently rerouted through the corporate proxy.
                // `.no_proxy(reqwest::NoProxy::from_env())`: an operator's corporate
                // `NO_PROXY`/`no_proxy` rules (`.corp.example`, `10.0.0.0/8`, …) are consulted
                // before the proxy, so an on-premise Hub reachable only from the intranet is never
                // routed through the proxy that gates the internet.
                let proxy = reqwest::Proxy::https(&url)
                    .map_err(|error| HubLinkError::InvalidProxy {
                        url: url.clone(),
                        reason: error.to_string(),
                    })?
                    .no_proxy(reqwest::NoProxy::from_env());
                builder.proxy(proxy)
            }
            // Explicitly opt out: an inherited `HTTPS_PROXY` must not silently reroute a link an
            // operator configured for a direct connection.
            None => builder.no_proxy(),
        };

        builder
            .build()
            .map_err(|source| HubLinkError::transport("client", source))
    }

    fn url(&self, endpoint: &str) -> String {
        format!(
            "{}{}",
            self.config.hub_base_url.trim_end_matches('/'),
            endpoint
        )
    }

    fn set_state(&self, state: HubLinkState) {
        *self.lock(&self.state) = state;
    }

    // -- sessions ----------------------------------------------------------

    /// Replaces the sessions reported in the next [`ReconcileSnapshot`].
    pub fn set_active_sessions(&self, sessions: Vec<ActiveSessionReport>) {
        *self.lock(&self.sessions) = sessions;
    }

    /// Records one live session; a session already reported is replaced.
    pub fn track_session(&self, session: ActiveSessionReport) {
        let mut sessions = self.lock(&self.sessions);
        sessions.retain(|known| known.session_id != session.session_id);
        sessions.push(session);
    }

    /// Drops a session that ended, so the next snapshot does not claim it is alive.
    pub fn untrack_session(&self, session_id: &str) {
        self.lock(&self.sessions)
            .retain(|known| known.session_id != session_id);
    }

    /// The sessions this Worker is actually running.
    pub fn active_sessions(&self) -> Vec<ActiveSessionReport> {
        self.lock(&self.sessions).clone()
    }

    /// Replaces the Stage 3 briefs whose sealed ledger the restart reconcile will
    /// auto-complete, reported in every [`ReconcileSnapshot`] (`ticket 03`).
    pub fn set_implement_flow_sealed_briefs(&self, briefs: Vec<String>) {
        *self.lock(&self.sealed_implement_briefs) = briefs;
    }

    /// Subscribes to the [`ReconcileDirective`] every successful reconnect produces.
    ///
    /// `POST /api/v1/worker/reconcile` answers with what the Hub wants aborted and re-queued, and
    /// that answer only means something if the lifecycle driver sees it: discarding it left the
    /// Worker running sessions the Hub had already abandoned and never replaying a command the Hub
    /// had re-queued. [`HubLink::run`] publishes here before the link starts polling.
    pub fn subscribe_reconcile(&self) -> mpsc::UnboundedReceiver<ReconcileDirective> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.lock(&self.reconcile_taps).push(sender);
        receiver
    }

    fn publish_reconcile(&self, directive: &ReconcileDirective) {
        let mut taps = self.lock(&self.reconcile_taps);
        // A tap whose receiver was dropped is stale; drop it rather than grow forever.
        taps.retain(|tap| tap.send(directive.clone()).is_ok());
    }

    /// Queues a `cmd_id` to acknowledge on the next event batch.
    pub fn ack_command(&self, cmd_id: impl Into<String>) {
        self.lock(&self.pending_acks).push(cmd_id.into());
    }

    /// The `cmd_id`s that will be retired on the next upload, in the order they were queued.
    ///
    /// The daemon's observability seam: "acknowledged" is a promise that the directive's work is
    /// done, so what is *about* to be promised is worth being able to see.
    pub fn pending_acks(&self) -> Vec<String> {
        self.lock(&self.pending_acks).clone()
    }

    // -- WAL queue ---------------------------------------------------------

    /// Persists `event` in the WAL queue and returns its envelope.
    ///
    /// This never touches the network: the event is durable before any transmission is attempted,
    /// which is the whole point of the offline buffer.
    pub fn enqueue(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
        let worker_id = self.config.worker_id.clone();
        self.lock_queue().enqueue(&worker_id, event)
    }

    /// The number of buffered events awaiting acknowledgement.
    pub fn pending_len(&self) -> Result<usize, HubLinkError> {
        let worker_id = self.config.worker_id.clone();
        self.lock_queue().pending_len(&worker_id)
    }

    /// The highest `seq_id` ever assigned locally.
    pub fn highest_assigned_seq_id(&self) -> Result<u64, HubLinkError> {
        self.lock_queue().highest_assigned_seq_id()
    }

    /// The highest `seq_id` the Hub has acknowledged.
    pub fn last_ack_seq_id(&self) -> Result<u64, HubLinkError> {
        let worker_id = self.config.worker_id.clone();
        self.lock_queue().last_ack_seq_id(&worker_id)
    }

    /// The [`ReconcileSnapshot`] the Hub aligns against.
    pub fn snapshot(&self) -> Result<ReconcileSnapshot, HubLinkError> {
        let worker_id = self.config.worker_id.clone();
        let (reported_seq_id, last_ack_seq_id) = {
            let queue = self.lock_queue();
            (
                queue.highest_assigned_seq_id()?,
                queue.last_ack_seq_id(&worker_id)?,
            )
        };
        Ok(ReconcileSnapshot {
            worker_id,
            reported_seq_id,
            last_ack_seq_id,
            active_sessions: self.active_sessions(),
            implement_flow_sealed_briefs: self.lock(&self.sealed_implement_briefs).clone(),
            reported_at_ms: now_unix_millis(),
        })
    }

    fn pending_batch(&self) -> Result<WorkerEventBatch, HubLinkError> {
        let events = {
            let worker_id = self.config.worker_id.clone();
            let queue = self.lock_queue();
            queue.pending(&worker_id, self.config.flush_batch_size)?
        };
        let ack_cmd_ids = std::mem::take(&mut *self.lock(&self.pending_acks));
        Ok(WorkerEventBatch {
            worker_id: self.config.worker_id.clone(),
            ack_cmd_ids,
            events,
        })
    }

    /// Returns the retired `cmd_id`s so a failed upload can put them back.
    fn restore_acks(&self, ack_cmd_ids: Vec<String>) {
        if !ack_cmd_ids.is_empty() {
            self.lock(&self.pending_acks).extend(ack_cmd_ids);
        }
    }

    // -- requests ----------------------------------------------------------

    fn request(&self, method: reqwest::Method, endpoint: &str) -> reqwest::RequestBuilder {
        self.http.request(method, self.url(endpoint)).header(
            reqwest::header::AUTHORIZATION,
            format!("{NODE_TOKEN_SCHEME} {}", self.config.node_token),
        )
    }

    fn ensure_status(&self, endpoint: &str, status: StatusCode) -> Result<(), HubLinkError> {
        if status.is_success() {
            return Ok(());
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(HubLinkError::Unauthorized {
                endpoint: endpoint.to_string(),
            });
        }
        Err(HubLinkError::UnexpectedStatus {
            endpoint: endpoint.to_string(),
            status: status.as_u16(),
        })
    }

    /// `POST /api/v1/worker/reconcile`: align live sessions and `seq_id` with the Hub outbox.
    ///
    /// This must be the first request of a connection, before any buffered event is replayed: the
    /// Hub answers with the commands it wants re-queued, so the Worker never re-runs work that a
    /// previous connection already completed.
    pub async fn reconcile(&self) -> Result<ReconcileDirective, HubLinkError> {
        let endpoint = WorkerGatewayEndpoints::RECONCILE;
        let snapshot = self.snapshot()?;
        let response = self
            .request(reqwest::Method::POST, endpoint)
            .json(&snapshot)
            .send()
            .await
            .map_err(|source| HubLinkError::transport(endpoint, source))?;
        self.ensure_status(endpoint, response.status())?;
        let body = response
            .text()
            .await
            .map_err(|source| HubLinkError::transport(endpoint, source))?;
        let directive: ReconcileDirective =
            serde_json::from_str(&body).map_err(|source| HubLinkError::json(endpoint, source))?;
        Ok(directive)
    }

    /// `POST /api/v1/worker/events`: upload one batch and retire everything the Hub applied.
    ///
    /// Returns `Ok(None)` only when there is nothing to say — no buffered event **and** no owed
    /// `cmd_id` acknowledgement — so a quiet Worker does not spam empty batches (and an overlapping
    /// retry cannot re-send an already-acknowledged event).
    ///
    /// An **ack-only** batch is a real upload: a command that produced no event (an aborted session,
    /// a directive whose work was already reflected on the Hub) is only retired when the Hub is told
    /// its `cmd_id` completed. Treating "no events" as "nothing to send" left those acknowledgements
    /// queued forever, so the Hub re-sent the directive on every poll.
    pub async fn flush(&self) -> Result<Option<FlushedBatch>, HubLinkError> {
        let endpoint = WorkerGatewayEndpoints::EVENTS;
        let batch = self.pending_batch()?;
        if batch.events.is_empty() && batch.ack_cmd_ids.is_empty() {
            return Ok(None);
        }

        let response = match self
            .request(reqwest::Method::POST, endpoint)
            .json(&batch)
            .send()
            .await
        {
            Ok(response) => response,
            Err(source) => {
                self.restore_acks(batch.ack_cmd_ids);
                return Err(HubLinkError::transport(endpoint, source));
            }
        };
        if let Err(error) = self.ensure_status(endpoint, response.status()) {
            self.restore_acks(batch.ack_cmd_ids);
            return Err(error);
        }

        // A body that cannot be read or parsed says nothing about whether the Hub applied the
        // batch, so the acknowledgement is still owed and goes back in the queue.
        let body = match response.text().await {
            Ok(body) => body,
            Err(source) => {
                self.restore_acks(batch.ack_cmd_ids);
                return Err(HubLinkError::transport(endpoint, source));
            }
        };
        let ack: EventsAccepted = match serde_json::from_str(&body) {
            Ok(ack) => ack,
            Err(source) => {
                self.restore_acks(batch.ack_cmd_ids);
                return Err(HubLinkError::json(endpoint, source));
            }
        };

        let worker_id = self.config.worker_id.clone();
        self.lock_queue()
            .ack_through(&worker_id, ack.last_accepted_seq_id)?;

        Ok(Some(FlushedBatch {
            events: batch.events,
            acked_cmd_ids: batch.ack_cmd_ids,
            last_accepted_seq_id: ack.last_accepted_seq_id,
        }))
    }

    /// Saves `event` to the WAL queue and then uploads it.
    ///
    /// A transport failure is deliberately *not* an error here: the event is already durable and
    /// the next [`Self::reconnect`] replays it. Only a local failure (the queue itself) is an
    /// error, because that is the only case where the event is genuinely at risk.
    ///
    /// [`EmitOutcome::delivered`] is decided by the Hub's acknowledgement for *this* `seq_id`, not
    /// by the upload returning a batch: a Hub that acknowledges behind the batch retires only part
    /// of it, and then this event is still buffered.
    pub async fn emit(&self, event: WorkerEvent) -> Result<EmitOutcome, HubLinkError> {
        let envelope = self.enqueue(event)?;
        let delivered = match self.flush().await {
            Ok(_) => self.last_ack_seq_id()? >= envelope.seq_id,
            Err(_) => false,
        };
        Ok(EmitOutcome {
            envelope,
            delivered,
        })
    }

    /// Reconnects: reconcile first, then drain the WAL queue in ascending `seq_id` order.
    ///
    /// The state machine is `Connecting → Active`, or `BackoffRetry` on any transport, auth, or
    /// status failure, so the caller knows how long to wait before retrying.
    pub async fn reconnect(&self) -> Result<ReconcileOutcome, HubLinkError> {
        self.set_state(HubLinkState::Connecting);

        let mut directive = match self.reconcile().await {
            Ok(directive) => directive,
            Err(error) => {
                self.set_state(HubLinkState::BackoffRetry { attempt: 0 });
                return Err(error);
            }
        };

        let mut flushed = Vec::new();
        let mut acked_during_drain = std::collections::HashSet::new();
        let mut last_accepted_seq_id: Option<u64> = None;
        let mut batches = 0usize;
        loop {
            match self.flush().await {
                Ok(Some(batch)) => {
                    batches += 1;
                    let accepted = batch.last_accepted_seq_id;
                    let has_events = !batch.events.is_empty();
                    // A Hub that answers without retiring any event would make this loop re-post
                    // the same batch forever, so a non-advancing ack ends the drain instead. An
                    // ack-only batch intentionally carries zero events, so `last_accepted_seq_id`
                    // does not advance for it.
                    if (has_events
                        && last_accepted_seq_id.is_some_and(|previous| accepted <= previous))
                        || batches >= MAX_RECONNECT_DRAIN_BATCHES
                    {
                        self.set_state(HubLinkState::BackoffRetry { attempt: 0 });
                        return Err(HubLinkError::StalledAck {
                            last_accepted_seq_id: accepted,
                        });
                    }
                    if has_events || last_accepted_seq_id.is_none() {
                        last_accepted_seq_id = Some(accepted);
                    }
                    acked_during_drain.extend(batch.acked_cmd_ids);
                    flushed.extend(batch.events);
                }
                Ok(None) => break,
                Err(error) => {
                    self.set_state(HubLinkState::BackoffRetry { attempt: 0 });
                    return Err(error);
                }
            }
        }

        // Any directive whose acknowledgement was just delivered during the reconnect drain has
        // already been retired on the Hub and executed locally before the outage; do not re-run it.
        if !acked_during_drain.is_empty() {
            directive
                .reenqueue_commands
                .retain(|envelope| !acked_during_drain.contains(&envelope.cmd_id));
        }

        self.set_state(HubLinkState::Active);
        Ok(ReconcileOutcome {
            directive,
            flushed,
            last_accepted_seq_id,
        })
    }

    /// Runs the `hub_link` lifecycle until `shutdown` resolves.
    ///
    /// `Connecting` (reconcile, then drain the WAL queue) → `Active` (the 25-second long poll and
    /// the periodic flush run concurrently) → `BackoffRetry` (exponential backoff with jitter) →
    /// `Connecting` again. Polled directives are delivered on `commands` so the caller keeps
    /// ownership of dispatch; a slow consumer applies backpressure to the poll instead of
    /// pausing the flush loop, which is the behaviour an offline buffer needs.
    pub async fn run<F>(&self, commands: mpsc::Sender<HubCommandEnvelope>, shutdown: F)
    where
        F: std::future::Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        let mut attempt: u32 = 0;

        loop {
            let connected = tokio::select! {
                _ = &mut shutdown => return,
                outcome = self.reconnect() => outcome,
            };

            let failure = match connected {
                Ok(outcome) => {
                    attempt = 0;
                    // The Hub's directive is the driver's first instruction of every connection:
                    // abort what it abandoned, keep waiting on what it still owns, and replay only
                    // what it re-queued. Publishing it before the poll loop starts is what keeps the
                    // two directions ordered.
                    self.publish_reconcile(&outcome.directive);
                    tokio::select! {
                        _ = &mut shutdown => return,
                        failure = self.serve_until_failure(&commands) => failure,
                    }
                }
                Err(error) => error,
            };

            // Nobody is left to dispatch directives to, so retrying would only keep polling a Hub
            // whose answers have nowhere to go.
            if matches!(failure, HubLinkError::CommandConsumerGone) {
                return;
            }

            // `BackoffRetry`: grow the delay with every consecutive failure, then try again.
            attempt = attempt.saturating_add(1);
            self.set_state(HubLinkState::BackoffRetry { attempt });
            let delay = backoff_delay(attempt, now_unix_millis().max(0) as u64);
            eprintln!(
                "panel-worker: hub link failed (attempt {attempt}, retrying in {}ms): {}",
                delay.as_millis(),
                format_error_chain(&failure)
            );
            tokio::select! {
                _ = &mut shutdown => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    /// `Active`: the long poll loop and the periodic flush loop, run concurrently, whichever
    /// fails first.
    ///
    /// The two loops are each created *once* here and then raced, so the flush loop keeps its own
    /// timer across poll completions. Building the loops inside the `select!` body instead would
    /// restart `flush_loop`'s leading sleep on every poll answer — against a Hub that answers the
    /// poll quickly (or immediately, the case [`POLL_IDLE_INTERVAL`] exists for) the periodic
    /// flush would then never fire, and events buffered through
    /// [`OutboundEventSink::enqueue_event`] would wait for the next reconnect.
    ///
    /// Returns the failure that ended the `Active` state, so the driver can enter `BackoffRetry`.
    async fn serve_until_failure(
        &self,
        commands: &mpsc::Sender<HubCommandEnvelope>,
    ) -> HubLinkError {
        tokio::select! {
            failure = self.poll_loop(commands) => failure,
            failure = self.flush_loop() => failure,
        }
    }

    /// The 25-second long poll loop; delivers every directive on `commands`.
    async fn poll_loop(&self, commands: &mpsc::Sender<HubCommandEnvelope>) -> HubLinkError {
        loop {
            match self.poll().await {
                Ok(directives) => {
                    if directives.is_empty() {
                        // A Hub that answers `204` immediately would otherwise spin this loop.
                        tokio::time::sleep(POLL_IDLE_INTERVAL).await;
                    }
                    for directive in directives {
                        if commands.send(directive).await.is_err() {
                            return HubLinkError::CommandConsumerGone;
                        }
                    }
                }
                Err(error) => return error,
            }
        }
    }

    /// Drains the WAL queue every [`HubLinkConfig::flush_interval`], batch by batch.
    ///
    /// The inner burst is bounded like `reconnect`'s drain: it stops when the queue is empty, when a
    /// batch does not advance the Hub's acknowledged position, or after
    /// [`MAX_ACTIVE_FLUSH_BATCHES`] batches. Without one of those three exits a lagging Hub — one that
    /// answers `200` but retires nothing — would keep this loop re-posting the same batch with no
    /// sleep at all, which is a spin in the only always-on upload path.
    async fn flush_loop(&self) -> HubLinkError {
        loop {
            tokio::time::sleep(self.config.flush_interval).await;
            let mut burst = FlushBurst::default();
            loop {
                match self.flush().await {
                    Ok(Some(batch)) => {
                        if !burst.record(batch.last_accepted_seq_id) {
                            // Either the Hub stopped retiring events, or the burst hit its bound:
                            // both mean "wait for the next interval", never "re-post now".
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => return error,
                }
            }
        }
    }

    /// `GET /api/v1/worker/poll?timeout_s=25`: the long poll for pending Hub commands.
    ///
    /// The ceiling is short on purpose — 25s sits below the 30–60s idle cut of enterprise proxies,
    /// so the poll closes cleanly with `204 No Content` instead of being severed mid-flight.
    pub async fn poll(&self) -> Result<Vec<HubCommandEnvelope>, HubLinkError> {
        let endpoint = WorkerGatewayEndpoints::POLL;
        let path = WorkerGatewayEndpoints::poll_path(self.config.poll_timeout);
        let response = self
            .request(reqwest::Method::GET, &path)
            .timeout(self.config.poll_timeout + POLL_TIMEOUT_SLACK)
            .send()
            .await
            .map_err(|source| HubLinkError::transport(endpoint, source))?;

        if response.status() == StatusCode::NO_CONTENT {
            return Ok(Vec::new());
        }
        self.ensure_status(endpoint, response.status())?;
        let body = response
            .text()
            .await
            .map_err(|source| HubLinkError::transport(endpoint, source))?;
        let commands: Vec<HubCommandEnvelope> =
            serde_json::from_str(&body).map_err(|source| HubLinkError::json(endpoint, source))?;
        Ok(commands)
    }
}

impl OutboundEventSink for HubLink {
    fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
        self.enqueue(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
    use std::sync::Arc;

    use axum::body::Bytes;
    use axum::extract::State as AxumState;
    use axum::http::{HeaderMap, Method, StatusCode as HttpStatus, Uri};
    use axum::response::{IntoResponse, Response};
    use axum::routing::any;
    use axum::{Json, Router};
    use panel_protocol::{
        AbortSessionCommand, ActiveSessionReport, AgentRunState, HubCommand, SessionScope,
        TicketStatus, TicketStatusChangedEvent,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const NODE_TOKEN: &str = "node-token-7";
    const WORKER_ID: &str = "worker-7";

    /// Serializes the two tests that depend on the process-global proxy environment.
    static PROXY_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    // -- fixtures ---------------------------------------------------------

    fn sample_status_event(ticket_id: &str) -> WorkerEvent {
        WorkerEvent::TicketStatusChanged(TicketStatusChangedEvent {
            brief_id: None,
            ticket_id: ticket_id.to_string(),
            from: TicketStatus::Running,
            to: TicketStatus::Succeeded,
            verify_report: None,
            repair_count: None,
        })
    }

    fn sample_session(session_id: &str) -> ActiveSessionReport {
        ActiveSessionReport {
            session_id: session_id.to_string(),
            scope: SessionScope::ManagedTicket,
            brief_id: Some("brief-42".to_string()),
            proposal_round: None,
            ticket_id: Some("T1".to_string()),
            state: AgentRunState::Running,
            started_at_ms: 1_700_000_000_000,
        }
    }

    fn sample_command(cmd_id: &str) -> HubCommandEnvelope {
        HubCommandEnvelope {
            cmd_id: cmd_id.to_string(),
            worker_id: WORKER_ID.to_string(),
            seq_id: 1,
            issued_at_ms: 1_700_000_000_000,
            command: HubCommand::AbortSession(AbortSessionCommand {
                session_id: "sess-orphan".to_string(),
                reason: "superseded round".to_string(),
            }),
        }
    }

    /// A base URL nothing is listening on, so `hub_link` behaves exactly as it does offline.
    fn unused_base_url() -> String {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind a throwaway port");
        let addr = listener.local_addr().expect("read the throwaway port");
        drop(listener);
        format!("https://{addr}")
    }

    fn sequence(events: &[WorkerEventEnvelope]) -> Vec<u64> {
        events.iter().map(|event| event.seq_id).collect()
    }

    fn batch_of(body: &serde_json::Value) -> WorkerEventBatch {
        serde_json::from_value(body.clone()).expect("the upload body is a WorkerEventBatch")
    }

    // -- the stub panel-hub worker gateway --------------------------------

    /// One request the stub Hub received.
    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        query: Option<String>,
        authorization: Option<String>,
        body: Option<serde_json::Value>,
    }

    impl RecordedRequest {
        fn is(&self, method: &str, path: &str) -> bool {
            self.method == method && self.path == path
        }
    }

    /// What the stub observed, announced so a test never has to poll for it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum StubSignal {
        /// A long poll arrived; the driver is past `Connecting` and into `Active`.
        Poll,
        /// A batch of `seq_id`s was accepted.
        Upload(Vec<u64>),
    }

    /// A scriptable `panel-hub` worker gateway.
    struct HubStub {
        requests: Mutex<Vec<RecordedRequest>>,
        accepted_seq_ids: Mutex<Vec<u64>>,
        events_status: AtomicU16,
        /// When set, a `200` whose body is not an `EventsAccepted` (a Hub behind a broken proxy).
        events_garbage: std::sync::atomic::AtomicBool,
        reconcile_status: AtomicU16,
        poll_status: AtomicU16,
        /// When non-zero, the stub acknowledges at most this `seq_id` (a Hub that lags behind).
        events_ack_ceiling: AtomicU64,
        poll_commands: Mutex<Vec<HubCommandEnvelope>>,
        /// Everything the stub observed, in order.
        signals: tokio::sync::mpsc::UnboundedSender<StubSignal>,
    }

    impl HubStub {
        fn new() -> (Arc<Self>, tokio::sync::mpsc::UnboundedReceiver<StubSignal>) {
            let (signals, signal_rx) = tokio::sync::mpsc::unbounded_channel();
            let stub = Arc::new(Self {
                requests: Mutex::default(),
                accepted_seq_ids: Mutex::default(),
                events_status: AtomicU16::new(0),
                events_garbage: std::sync::atomic::AtomicBool::new(false),
                reconcile_status: AtomicU16::new(0),
                poll_status: AtomicU16::new(0),
                events_ack_ceiling: AtomicU64::new(0),
                poll_commands: Mutex::default(),
                signals,
            });
            (stub, signal_rx)
        }

        fn status_or(&self, atomic: &AtomicU16, default: u16) -> u16 {
            match atomic.load(Ordering::SeqCst) {
                0 => default,
                status => status,
            }
        }

        fn announce(&self, signal: StubSignal) {
            // A closed channel only means the test stopped watching.
            let _ = self.signals.send(signal);
        }
    }

    async fn stub_handler(
        AxumState(stub): AxumState<Arc<HubStub>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let path = uri.path().to_string();
        let recorded_body: Option<serde_json::Value> = if body.is_empty() {
            None
        } else {
            serde_json::from_slice(&body).ok()
        };
        stub.requests.lock().unwrap().push(RecordedRequest {
            method: method.as_str().to_string(),
            path: path.clone(),
            query: uri.query().map(str::to_string),
            authorization: headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            body: recorded_body.clone(),
        });

        match (method.as_str(), path.as_str()) {
            ("POST", WorkerGatewayEndpoints::RECONCILE) => {
                let status = stub.status_or(&stub.reconcile_status, 200);
                if status != 200 {
                    return (
                        HttpStatus::from_u16(status).unwrap(),
                        Json(json!({"error": "nope"})),
                    )
                        .into_response();
                }
                let snapshot: ReconcileSnapshot = serde_json::from_value(
                    recorded_body.unwrap_or_else(|| json!({"worker_id": WORKER_ID})),
                )
                .expect("the reconcile body is a ReconcileSnapshot");
                let directive = ReconcileDirective {
                    worker_id: snapshot.worker_id,
                    abort_session_ids: Vec::new(),
                    keep_waiting_cmd_ids: Vec::new(),
                    reenqueue_commands: Vec::new(),
                    last_ack_seq_id: Some(0),
                    replayed_seq_ids: Vec::new(),
                    retained_briefs_by_project: Default::default(),
                    decided_at_ms: 1_700_000_000_000,
                };
                (HttpStatus::OK, Json(directive)).into_response()
            }
            ("POST", WorkerGatewayEndpoints::EVENTS) => {
                let status = stub.status_or(&stub.events_status, 200);
                if stub.events_garbage.load(Ordering::SeqCst) {
                    return (HttpStatus::OK, "<html>proxy interstitial</html>").into_response();
                }
                let batch = batch_of(&recorded_body.unwrap_or_else(|| json!({"events": []})));
                if status != 200 {
                    return (
                        HttpStatus::from_u16(status).unwrap(),
                        Json(json!({"error": "nope"})),
                    )
                        .into_response();
                }
                stub.accepted_seq_ids
                    .lock()
                    .unwrap()
                    .extend(batch.events.iter().map(|event| event.seq_id));
                stub.announce(StubSignal::Upload(
                    batch.events.iter().map(|event| event.seq_id).collect(),
                ));
                let highest = batch.highest_seq_id().unwrap_or(0);
                let ceiling = stub.events_ack_ceiling.load(Ordering::SeqCst);
                // The stub renders the full protocol envelope the Hub sends, not a subset: that is
                // what proves the Worker parses the shipped contract rather than a private copy.
                let ack = EventsAccepted {
                    worker_id: WORKER_ID.to_string(),
                    last_accepted_seq_id: if ceiling == 0 {
                        highest
                    } else {
                        highest.min(ceiling)
                    },
                    applied_seq_ids: batch.events.iter().map(|event| event.seq_id).collect(),
                    ignored_seq_ids: Vec::new(),
                    acked_cmd_ids: batch.ack_cmd_ids.clone(),
                };
                (HttpStatus::OK, Json(ack)).into_response()
            }
            ("GET", WorkerGatewayEndpoints::POLL) => {
                stub.announce(StubSignal::Poll);
                // A real Hub holds the long poll; without this pause a `204` would spin the driver.
                tokio::time::sleep(Duration::from_millis(10)).await;
                if stub.status_or(&stub.poll_status, 204) == 204 {
                    return HttpStatus::NO_CONTENT.into_response();
                }
                let commands = stub.poll_commands.lock().unwrap().clone();
                (HttpStatus::OK, Json(commands)).into_response()
            }
            _ => (
                HttpStatus::NOT_FOUND,
                Json(json!({"error": "unknown endpoint"})),
            )
                .into_response(),
        }
    }

    /// A running stub Hub, served over TLS with a freshly minted corporate CA.
    struct StubHub {
        base_url: String,
        ca_cert_path: PathBuf,
        stub: Arc<HubStub>,
        signals: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<StubSignal>>>,
        handle: axum_server::Handle<SocketAddr>,
        join: tokio::task::JoinHandle<()>,
        ca_dir: tempfile::TempDir,
    }

    impl StubHub {
        async fn spawn() -> Self {
            let (ca_pem, server_cert_pem, server_key_pem) = mint_test_ca();

            let ca_dir = tempfile::tempdir().expect("temp dir for the CA");
            let ca_cert_path = ca_dir.path().join("corp-root-ca.pem");
            std::fs::write(&ca_cert_path, &ca_pem).expect("write the CA");

            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind the stub");
            let addr = listener.local_addr().expect("stub addr");
            let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
                server_cert_pem.into_bytes(),
                server_key_pem.into_bytes(),
            )
            .await
            .expect("build the TLS config");

            let (stub, signals) = HubStub::new();
            let app = Router::new()
                .fallback(any(stub_handler))
                .with_state(Arc::clone(&stub));

            let handle = axum_server::Handle::<SocketAddr>::new();
            let server = axum_server::tls_rustls::from_tcp_rustls(listener, tls)
                .expect("serve the stub")
                .handle(handle.clone());
            let join = tokio::spawn(async move {
                let _ = server.serve(app.into_make_service()).await;
            });

            Self {
                // `localhost` so the leaf certificate's DNS SAN matches the URL reqwest verifies.
                base_url: format!("https://localhost:{}", addr.port()),
                ca_cert_path,
                stub,
                signals: Arc::new(tokio::sync::Mutex::new(signals)),
                handle,
                join,
                ca_dir,
            }
        }

        fn authority(&self) -> String {
            self.base_url.trim_start_matches("https://").to_string()
        }

        fn config(&self, dir: &Path, node_token: &str) -> HubLinkConfig {
            HubLinkConfig::new(
                self.base_url.clone(),
                WORKER_ID,
                node_token,
                dir.join(STATE_DB_FILE),
            )
            .with_custom_ca_cert(self.ca_cert_path.clone())
            .with_proxy(ProxyConfig::Disabled)
        }

        fn link(&self, dir: &Path, node_token: &str) -> HubLink {
            HubLink::new(self.config(dir, node_token)).expect("build the hub link")
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.stub.requests.lock().unwrap().clone()
        }

        fn accepted_seq_ids(&self) -> Vec<u64> {
            self.stub.accepted_seq_ids.lock().unwrap().clone()
        }

        /// Waits for the next long poll, proving the driver reached `Active`.
        async fn wait_for_poll(&self) {
            self.wait_for(|signal| matches!(signal, StubSignal::Poll))
                .await;
        }

        /// Waits for the next accepted upload and returns its `seq_id`s.
        async fn wait_for_upload(&self) -> Vec<u64> {
            match self
                .wait_for(|signal| matches!(signal, StubSignal::Upload(_)))
                .await
            {
                StubSignal::Upload(seq_ids) => seq_ids,
                other => panic!("unexpected signal: {other:?}"),
            }
        }

        async fn wait_for(&self, want: impl Fn(&StubSignal) -> bool) -> StubSignal {
            let mut signals = self.signals.lock().await;
            loop {
                let signal = signals.recv().await.expect("the stub is still running");
                if want(&signal) {
                    return signal;
                }
            }
        }
    }

    impl Drop for StubHub {
        fn drop(&mut self) {
            self.handle.shutdown();
            self.join.abort();
            let _ = self.ca_dir.path();
        }
    }

    /// Mints a throwaway CA plus a `localhost` leaf signed by it.
    fn mint_test_ca() -> (String, String, String) {
        let ca_key = rcgen::KeyPair::generate().expect("CA key");
        let mut ca_params =
            rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "panel-worker test root CA");
        let ca_cert = ca_params.self_signed(&ca_key).expect("self-signed CA");
        let ca_pem = ca_cert.pem();

        let leaf_key = rcgen::KeyPair::generate().expect("leaf key");
        let mut leaf_params =
            rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("leaf parameters");
        leaf_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "localhost");
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &issuer)
            .expect("CA-signed leaf");

        (ca_pem, leaf_cert.pem(), leaf_key.serialize_pem())
    }

    // -- a real CONNECT proxy ---------------------------------------------

    /// A minimal HTTP `CONNECT` tunnel: enough to prove the link routes through a proxy.
    struct ConnectProxy {
        addr: SocketAddr,
        connects: Arc<Mutex<Vec<String>>>,
        join: tokio::task::JoinHandle<()>,
    }

    impl ConnectProxy {
        async fn spawn() -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind proxy");
            let addr = listener.local_addr().expect("proxy addr");
            let connects: Arc<Mutex<Vec<String>>> = Arc::default();
            let recorded = Arc::clone(&connects);

            let join = tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    let recorded = Arc::clone(&recorded);
                    tokio::spawn(async move {
                        let Some(authority) = read_connect_target(&mut client).await else {
                            return;
                        };
                        recorded.lock().unwrap().push(authority.clone());
                        let Ok(mut upstream) = TcpStream::connect(&authority).await else {
                            return;
                        };
                        if client
                            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await
                            .is_err()
                        {
                            return;
                        }
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    });
                }
            });

            Self {
                addr,
                connects,
                join,
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn connects(&self) -> Vec<String> {
            self.connects.lock().unwrap().clone()
        }
    }

    impl Drop for ConnectProxy {
        fn drop(&mut self) {
            self.join.abort();
        }
    }

    async fn read_connect_target(client: &mut TcpStream) -> Option<String> {
        let mut head = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let read = client.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            head.extend_from_slice(&chunk[..read]);
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
            if head.len() > 16 * 1024 {
                return None;
            }
        }

        let head = String::from_utf8_lossy(&head).to_string();
        let mut parts = head.lines().next()?.split_whitespace();
        if parts.next()? != "CONNECT" {
            return None;
        }
        Some(parts.next()?.to_string())
    }

    // -- the offline WAL queue --------------------------------------------

    #[test]
    fn the_outbound_queue_keeps_strictly_increasing_seq_ids_across_a_restart() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(STATE_DB_FILE);

        let mut queue = OutboundEventQueue::open(path.clone()).expect("open the queue");
        assert_eq!(
            queue.journal_mode().expect("journal mode"),
            "wal",
            "the offline buffer must run in SQLite WAL mode"
        );

        let first = queue
            .enqueue(WORKER_ID, sample_status_event("T1"))
            .expect("enqueue");
        let second = queue
            .enqueue_at(WORKER_ID, sample_status_event("T2"), 1_700_000_000_123)
            .expect("enqueue");
        assert_eq!((first.seq_id, second.seq_id), (1, 2));
        assert_eq!(second.emitted_at_ms, 1_700_000_000_123);
        assert_eq!(
            sequence(&queue.pending(WORKER_ID, 10).expect("pending")),
            vec![1, 2]
        );
        assert_eq!(queue.pending_len(WORKER_ID).expect("count"), 2);
        assert_eq!(queue.highest_assigned_seq_id().expect("highest"), 2);
        drop(queue);

        // A daemon restart re-reads the same buffer and keeps the counter moving forward.
        let mut reopened = OutboundEventQueue::open(path).expect("reopen the queue");
        assert_eq!(reopened.pending_len(WORKER_ID).expect("count"), 2);
        let third = reopened
            .enqueue(WORKER_ID, sample_status_event("T3"))
            .expect("enqueue");
        assert_eq!(third.seq_id, 3, "a seq_id is never reused");

        assert_eq!(reopened.ack_through(WORKER_ID, 2).expect("ack"), 2);
        assert_eq!(
            sequence(&reopened.pending(WORKER_ID, 10).expect("pending")),
            vec![3]
        );
        assert_eq!(reopened.last_ack_seq_id(WORKER_ID).expect("ack id"), 2);
        assert_eq!(
            reopened.highest_assigned_seq_id().expect("highest"),
            3,
            "the reported seq_id must not go backwards after an ack"
        );
        assert_eq!(
            reopened
                .enqueue(WORKER_ID, sample_status_event("T4"))
                .expect("enqueue")
                .seq_id,
            4
        );
    }

    #[test]
    fn the_queue_is_per_worker() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut queue = OutboundEventQueue::open(dir.path().join(STATE_DB_FILE)).expect("open");
        queue
            .enqueue("worker-7", sample_status_event("T1"))
            .expect("enqueue");
        queue
            .enqueue("worker-9", sample_status_event("T9"))
            .expect("enqueue");

        assert_eq!(queue.pending_len("worker-7").expect("count"), 1);
        assert_eq!(queue.pending_len("worker-9").expect("count"), 1);
        queue.ack_through("worker-7", 1).expect("ack");
        assert_eq!(queue.pending_len("worker-7").expect("count"), 0);
        assert_eq!(queue.pending_len("worker-9").expect("count"), 1);
    }

    // -- ack-only batches, owed acknowledgements and the reconcile directive --

    /// A command that produced no event still has to be acknowledged, or the Hub re-sends it
    /// forever: `flush` must upload the `ack_cmd_ids` even with an empty WAL queue (P0-5).
    #[tokio::test]
    async fn an_ack_only_flush_uploads_the_owed_cmd_ids_with_no_events() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        link.ack_command("cmd-42");
        assert_eq!(link.pending_acks(), vec!["cmd-42".to_string()]);
        assert_eq!(link.pending_len().expect("count"), 0, "nothing is buffered");

        let batch = link
            .flush()
            .await
            .expect("an ack-only batch reaches the Hub")
            .expect("a batch is sent");
        assert!(batch.events.is_empty(), "no event travelled");
        assert_eq!(batch.last_accepted_seq_id, 0);

        let upload = hub
            .requests()
            .into_iter()
            .find(|request| request.is("POST", WorkerGatewayEndpoints::EVENTS))
            .expect("the Hub received the upload");
        let body = upload.body.expect("body");
        assert_eq!(body["ack_cmd_ids"], json!(["cmd-42"]));
        assert_eq!(body["events"], json!([]));
        assert!(
            link.pending_acks().is_empty(),
            "a delivered acknowledgement is retired, not re-sent"
        );

        // Nothing left to say: a quiet Worker posts nothing at all.
        assert!(link.flush().await.expect("flush").is_none());
    }

    /// An acknowledgement is a promise about completed work, so an upload the Worker could not
    /// confirm must put it back — including the answers that only fail *after* the request was
    /// accepted (`200` + unreadable body, unparseable JSON, unreachable Hub).
    #[tokio::test]
    async fn a_failed_ack_upload_restores_the_owed_cmd_ids() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        link.ack_command("cmd-1");
        hub.stub.events_garbage.store(true, Ordering::SeqCst);
        let error = link
            .flush()
            .await
            .expect_err("a garbled answer is an error");
        assert!(
            matches!(error, HubLinkError::Json { .. }),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            link.pending_acks(),
            vec!["cmd-1".to_string()],
            "an unparseable answer proves nothing, so the acknowledgement is still owed"
        );

        // An unreachable Hub (transport error) restores it too.
        let offline = HubLink::new(
            HubLinkConfig::new(
                unused_base_url(),
                WORKER_ID,
                NODE_TOKEN,
                dir.path().join("offline.db"),
            )
            .with_proxy(ProxyConfig::Disabled),
        )
        .expect("offline link");
        offline.ack_command("cmd-2");
        assert!(offline.flush().await.is_err());
        assert_eq!(offline.pending_acks(), vec!["cmd-2".to_string()]);

        // A status failure restores it as well, and the Hub's answer is not trusted.
        hub.stub.events_garbage.store(false, Ordering::SeqCst);
        hub.stub.events_status.store(500, Ordering::SeqCst);
        assert!(link.flush().await.is_err());
        assert_eq!(link.pending_acks(), vec!["cmd-1".to_string()]);
    }

    /// `run` must hand the reconcile answer to the driver: a directive the Worker discards means it
    /// keeps sessions the Hub abandoned and never replays what the Hub re-queued (P0-9).
    #[tokio::test]
    async fn the_lifecycle_driver_publishes_the_reconcile_directive() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = Arc::new(
            HubLink::new(
                hub.config(dir.path(), NODE_TOKEN)
                    .with_flush_interval(Duration::from_millis(10)),
            )
            .expect("hub link"),
        );
        let mut directives = link.subscribe_reconcile();

        let (commands_tx, _commands_rx) = tokio::sync::mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let driver = {
            let link = Arc::clone(&link);
            tokio::spawn(async move {
                link.run(commands_tx, async move {
                    let _ = shutdown_rx.await;
                })
                .await;
            })
        };

        let directive = tokio::time::timeout(Duration::from_secs(5), directives.recv())
            .await
            .expect("the driver publishes its reconcile directive")
            .expect("the directive channel is open");
        assert_eq!(directive.worker_id, WORKER_ID);
        assert_eq!(directive.last_ack_seq_id, Some(0));
        assert!(
            hub.requests()
                .iter()
                .any(|request| request.is("POST", WorkerGatewayEndpoints::RECONCILE)),
            "the published directive is the answer to a real reconcile"
        );

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("the driver stops")
            .expect("the driver task joined");
    }

    // -- reconnect: reconcile first, then ordered flush --------------------

    #[tokio::test]
    async fn reconnect_reconciles_before_flushing_the_buffered_events_in_order() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state_db = dir.path().join(STATE_DB_FILE);

        // Phase 1: the Hub is unreachable, so every event only reaches the WAL queue.
        let offline = HubLink::new(
            HubLinkConfig::new(unused_base_url(), WORKER_ID, NODE_TOKEN, state_db.clone())
                .with_proxy(ProxyConfig::Disabled),
        )
        .expect("offline link");
        let mut assigned = Vec::new();
        for ticket in ["T1", "T2", "T3"] {
            assigned.push(
                offline
                    .emit(sample_status_event(ticket))
                    .await
                    .expect("emit")
                    .envelope
                    .seq_id,
            );
        }
        assert_eq!(assigned, vec![1, 2, 3]);
        assert_eq!(offline.pending_len().expect("count"), 3);
        assert_eq!(offline.last_ack_seq_id().expect("ack id"), 0);

        // Phase 2: the Hub comes back and a fresh link reconnects on the same buffer.
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);
        let outcome = link.reconnect().await.expect("reconnect");

        let requests = hub.requests();
        assert_eq!(
            requests.len(),
            2,
            "one reconcile then one upload: {requests:#?}"
        );
        assert!(
            requests[0].is("POST", WorkerGatewayEndpoints::RECONCILE),
            "reconcile must be the first request after a reconnect"
        );
        assert!(requests[1].is("POST", WorkerGatewayEndpoints::EVENTS));

        let snapshot: ReconcileSnapshot =
            serde_json::from_value(requests[0].body.clone().expect("snapshot body"))
                .expect("the reconcile body is a ReconcileSnapshot");
        assert_eq!(snapshot.reported_seq_id, 3);
        assert_eq!(snapshot.last_ack_seq_id, 0);
        assert!(snapshot.active_sessions.is_empty());

        let batch = batch_of(&requests[1].body.clone().expect("batch body"));
        assert_eq!(
            sequence(&batch.events),
            vec![1, 2, 3],
            "events flush in seq order"
        );
        assert_eq!(hub.accepted_seq_ids(), vec![1, 2, 3], "no event is lost");

        assert_eq!(sequence(&outcome.flushed), vec![1, 2, 3]);
        assert_eq!(outcome.last_accepted_seq_id, Some(3));
        assert_eq!(outcome.directive.worker_id, WORKER_ID);

        assert_eq!(link.pending_len().expect("count"), 0);
        assert_eq!(link.last_ack_seq_id().expect("ack id"), 3);
        assert_eq!(link.highest_assigned_seq_id().expect("highest"), 3);
        assert_eq!(link.state(), HubLinkState::Active);

        for request in &requests {
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer node-token-7"),
                "every Worker request is authenticated by the node token"
            );
        }
    }

    #[tokio::test]
    async fn a_rejected_upload_is_retried_with_the_same_seq_ids_and_never_duplicates() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        for ticket in ["T1", "T2"] {
            link.enqueue(sample_status_event(ticket)).expect("enqueue");
        }

        hub.stub.events_status.store(500, Ordering::SeqCst);
        let error = link.flush().await.expect_err("a 500 must surface");
        assert!(
            matches!(error, HubLinkError::UnexpectedStatus { status: 500, .. }),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            link.pending_len().expect("count"),
            2,
            "a rejected batch stays buffered"
        );

        hub.stub.events_status.store(200, Ordering::SeqCst);
        let accepted = link.flush().await.expect("flush").expect("a batch");
        assert_eq!(sequence(&accepted.events), vec![1, 2]);
        assert_eq!(hub.accepted_seq_ids(), vec![1, 2]);
        assert!(
            link.flush().await.expect("flush").is_none(),
            "an empty queue posts nothing, so a quiet Worker cannot duplicate a batch"
        );

        let attempts: Vec<Vec<u64>> = hub
            .requests()
            .iter()
            .filter(|request| request.is("POST", WorkerGatewayEndpoints::EVENTS))
            .map(|request| sequence(&batch_of(request.body.as_ref().expect("batch")).events))
            .collect();
        assert_eq!(
            attempts,
            vec![vec![1, 2], vec![1, 2]],
            "a retry re-sends the same identities, which is what makes ingestion idempotent"
        );
        assert_eq!(hub.accepted_seq_ids(), vec![1, 2]);
    }

    #[tokio::test]
    async fn reconnect_gives_up_when_the_hub_acks_behind_the_queue() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        for ticket in ["T1", "T2", "T3"] {
            link.enqueue(sample_status_event(ticket)).expect("enqueue");
        }
        // A Hub that keeps accepting the batch but only ever retires seq_id 1.
        hub.stub.events_ack_ceiling.store(1, Ordering::SeqCst);

        let error = link
            .reconnect()
            .await
            .expect_err("a non-advancing ack must end the drain instead of re-posting forever");
        assert!(
            matches!(
                error,
                HubLinkError::StalledAck {
                    last_accepted_seq_id: 1
                }
            ),
            "unexpected error: {error:?}"
        );

        let uploads = hub
            .requests()
            .iter()
            .filter(|request| request.is("POST", WorkerGatewayEndpoints::EVENTS))
            .count();
        assert!(
            uploads <= 2,
            "the drain stops on the first repeat ack, but sent {uploads} batches"
        );
        assert_eq!(
            link.pending_len().expect("count"),
            2,
            "nothing is lost: the unacknowledged events stay buffered"
        );
        assert!(
            matches!(link.state(), HubLinkState::BackoffRetry { .. }),
            "a stalled hub parks the link in backoff, got {:?}",
            link.state()
        );
    }

    #[tokio::test]
    async fn the_lifecycle_driver_drains_the_queue_and_delivers_directives() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = HubLink::new(
            hub.config(dir.path(), NODE_TOKEN)
                .with_flush_interval(Duration::from_millis(10)),
        )
        .expect("hub link");

        for ticket in ["T1", "T2"] {
            link.enqueue(sample_status_event(ticket)).expect("enqueue");
        }
        hub.stub.poll_status.store(200, Ordering::SeqCst);
        hub.stub
            .poll_commands
            .lock()
            .unwrap()
            .push(sample_command("cmd-1"));

        let (commands_tx, mut commands_rx) = tokio::sync::mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(async move {
            link.run(commands_tx, async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        // The polled directive arrives without polling the stub from the test.
        let directive = tokio::time::timeout(Duration::from_secs(5), commands_rx.recv())
            .await
            .expect("the driver polls the Hub")
            .expect("the directive is delivered");
        assert_eq!(directive.cmd_id, "cmd-1");
        assert_eq!(
            hub.accepted_seq_ids(),
            vec![1, 2],
            "the driver drains the WAL queue during its Connecting step"
        );

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("the driver stops when shutdown resolves")
            .expect("the driver task joined");
    }

    #[tokio::test]
    async fn the_active_flush_loop_uploads_a_buffered_event_without_waiting_for_a_reconnect() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = Arc::new(
            HubLink::new(
                hub.config(dir.path(), NODE_TOKEN)
                    .with_flush_interval(Duration::from_millis(20)),
            )
            .expect("hub link"),
        );

        let (commands_tx, _commands_rx) = tokio::sync::mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn({
            let link = Arc::clone(&link);
            async move {
                link.run(commands_tx, async move {
                    let _ = shutdown_rx.await;
                })
                .await;
            }
        });

        // The driver only starts polling once its `Connecting` step (reconcile plus drain) is done,
        // so a poll arriving first proves nothing else is left to flush the buffer for us.
        hub.wait_for_poll().await;

        // Exactly the seam `local_ipc` uses: a sanitized event handed to the durable queue.
        OutboundEventSink::enqueue_event(link.as_ref(), sample_status_event("T1"))
            .expect("the sink buffers the event");
        assert_eq!(link.pending_len().expect("count"), 1);

        // The periodic flush loop uploads it while the long poll keeps running.
        let uploaded = tokio::time::timeout(Duration::from_secs(5), hub.wait_for_upload())
            .await
            .expect("the Active flush loop uploads the buffered event");
        assert_eq!(uploaded, vec![1]);
        // The ack is applied on this side just after the response, so the assertion that matters
        // here is which loop uploaded it: a reconnect would have sent a second reconcile first.
        assert_eq!(
            hub.requests()
                .iter()
                .filter(|request| request.is("POST", WorkerGatewayEndpoints::RECONCILE))
                .count(),
            1,
            "the event was flushed by the Active loop, not by a second reconnect"
        );

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("the driver stops when shutdown resolves")
            .expect("the driver task joined");
    }

    #[tokio::test]
    async fn the_lifecycle_driver_backs_off_instead_of_spinning_on_a_dead_hub() {
        let dir = tempfile::tempdir().expect("temp dir");
        let link = HubLink::new(
            HubLinkConfig::new(
                unused_base_url(),
                WORKER_ID,
                NODE_TOKEN,
                dir.path().join(STATE_DB_FILE),
            )
            .with_proxy(ProxyConfig::Disabled),
        )
        .expect("offline link");
        link.enqueue(sample_status_event("T1")).expect("enqueue");

        let (commands_tx, _commands_rx) = tokio::sync::mpsc::channel(1);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(async move {
            link.run(commands_tx, async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        // Shutdown must be observed while the first backoff sleep is still pending.
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("shutdown interrupts the backoff sleep")
            .expect("the driver task joined");
    }

    #[tokio::test]
    async fn a_revoked_node_token_is_reported_as_unauthorized() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        hub.stub.reconcile_status.store(401, Ordering::SeqCst);
        let error = link
            .reconnect()
            .await
            .expect_err("a revoked token must fail");
        assert!(
            matches!(error, HubLinkError::Unauthorized { .. }),
            "unexpected error: {error:?}"
        );
        assert!(
            matches!(link.state(), HubLinkState::BackoffRetry { .. }),
            "a failed reconcile parks the link in backoff, got {:?}",
            link.state()
        );
    }

    // -- TLS trust and proxy routing ---------------------------------------

    #[tokio::test]
    async fn trusts_the_custom_ca_certificate_from_custom_ca_cert_path() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;

        let trusted = hub.link(dir.path(), NODE_TOKEN);
        let directive = trusted
            .reconcile()
            .await
            .expect("the corporate root CA configured via custom_ca_cert_path is trusted");
        assert_eq!(directive.worker_id, WORKER_ID);
        assert_eq!(hub.requests().len(), 1);

        // The same chain without the corporate root must be rejected by the handshake.
        let untrusted = HubLink::new(
            HubLinkConfig::new(
                hub.base_url.clone(),
                WORKER_ID,
                NODE_TOKEN,
                dir.path().join("untrusted.db"),
            )
            .with_proxy(ProxyConfig::Disabled),
        )
        .expect("untrusted link");
        let error = untrusted
            .reconcile()
            .await
            .expect_err("a certificate from an unknown issuer must not be trusted");
        assert!(
            matches!(error, HubLinkError::Transport { .. }),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            hub.requests().len(),
            1,
            "the untrusted client never completed a request"
        );
    }

    #[tokio::test]
    async fn routes_outbound_requests_through_the_configured_https_proxy() {
        let _guard = PROXY_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let proxy = ConnectProxy::spawn().await;

        let link = HubLink::new(
            hub.config(dir.path(), NODE_TOKEN)
                .with_proxy(ProxyConfig::Explicit(proxy.url())),
        )
        .expect("proxied link");
        link.reconcile()
            .await
            .expect("the proxied request reaches the Hub");

        assert_eq!(
            proxy.connects(),
            vec![hub.authority()],
            "an HTTPS request through a proxy is tunnelled with CONNECT to the Hub"
        );
        assert_eq!(hub.requests().len(), 1);

        // A dead proxy proves the routing is really used, not merely configured.
        let dead_proxy = unused_base_url().replace("https://", "http://");
        let broken = HubLink::new(
            hub.config(dir.path(), NODE_TOKEN)
                .with_proxy(ProxyConfig::Explicit(dead_proxy)),
        )
        .expect("link behind a dead proxy");
        assert!(
            broken.reconcile().await.is_err(),
            "a request routed to a dead proxy must fail"
        );
    }

    /// `.no_proxy(reqwest::NoProxy::from_env())`: a corporate `NO_PROXY` rule wins over the proxy, so
    /// an on-premise Hub is reachable even when everything else is proxied.
    ///
    /// The environment is process-global, so this test and the proxy-routing test above take the same
    /// lock: `localhost` is the stub Hub's host, and letting the routing test run while `NO_PROXY`
    /// names it would make that test's CONNECT assertion flaky.
    #[tokio::test]
    async fn a_corporate_no_proxy_rule_bypasses_the_configured_proxy() {
        let _guard = PROXY_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let proxy = ConnectProxy::spawn().await;

        // `set_var` is safe (not `unsafe`) but process-global, so it is serialized against the only
        // other test that reads a proxy from the environment and restored before the guard is dropped.
        std::env::set_var("NO_PROXY", "localhost");
        let outcome = async {
            let link = HubLink::new(
                hub.config(dir.path(), NODE_TOKEN)
                    .with_proxy(ProxyConfig::Explicit(proxy.url())),
            )
            .expect("proxied link");
            link.reconcile().await
        }
        .await;
        std::env::remove_var("NO_PROXY");

        outcome.expect("the NO_PROXY host is reached directly");
        assert!(
            proxy.connects().is_empty(),
            "NO_PROXY names the Hub's host, so no CONNECT is made: {:?}",
            proxy.connects()
        );
        assert_eq!(
            hub.requests().len(),
            1,
            "the request went straight to the Hub"
        );
    }

    #[test]
    fn proxy_resolution_honours_the_environment_and_the_explicit_override() {
        let env = |pairs: Vec<(&'static str, &'static str)>| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| (*value).to_string())
            }
        };

        assert_eq!(
            ProxyConfig::FromEnvironment.resolve_with(env(vec![(
                "HTTPS_PROXY",
                "  http://proxy.corp.internal:3128  "
            )])),
            Some("http://proxy.corp.internal:3128".to_string())
        );
        assert_eq!(
            ProxyConfig::FromEnvironment.resolve_with(env(vec![
                ("https_proxy", "http://lower:3128"),
                ("HTTPS_PROXY", "http://upper:3128"),
            ])),
            Some("http://upper:3128".to_string()),
            "the uppercase spelling wins when both are set"
        );
        assert_eq!(
            ProxyConfig::FromEnvironment
                .resolve_with(env(vec![("https_proxy", "http://lower:3128")])),
            Some("http://lower:3128".to_string()),
            "the lowercase spelling is honoured on its own"
        );
        assert_eq!(
            ProxyConfig::FromEnvironment.resolve_with(env(vec![("ALL_PROXY", "http://all:3128")])),
            Some("http://all:3128".to_string())
        );
        assert_eq!(
            ProxyConfig::FromEnvironment.resolve_with(env(vec![("HTTPS_PROXY", "   ")])),
            None,
            "a blank variable is not a proxy"
        );
        assert_eq!(
            ProxyConfig::Disabled
                .resolve_with(env(vec![("HTTPS_PROXY", "http://proxy.corp:3128")])),
            None,
            "a disabled proxy never inherits the environment"
        );
        assert_eq!(
            ProxyConfig::Explicit("http://explicit:8080".to_string())
                .resolve_with(env(vec![("HTTPS_PROXY", "http://proxy.corp:3128")])),
            Some("http://explicit:8080".to_string())
        );
    }

    #[test]
    fn an_unparsable_custom_ca_is_rejected_before_any_request() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ca_path = dir.path().join("not-a-cert.pem");
        std::fs::write(&ca_path, b"this is not a certificate").expect("write");

        let error = HubLink::new(
            HubLinkConfig::new(
                "https://hub.example.com",
                WORKER_ID,
                NODE_TOKEN,
                dir.path().join(STATE_DB_FILE),
            )
            .with_custom_ca_cert(ca_path.clone())
            .with_proxy(ProxyConfig::Disabled),
        )
        .expect_err("an unusable CA file must fail loudly");
        assert!(
            matches!(error, HubLinkError::InvalidCustomCa { .. }),
            "unexpected error: {error:?}"
        );
    }

    // -- the 25 second long poll -------------------------------------------

    #[test]
    fn the_long_poll_ceiling_stays_below_an_enterprise_proxy_idle_cut() {
        assert_eq!(DEFAULT_POLL_TIMEOUT, Duration::from_secs(25));
        assert!(DEFAULT_POLL_TIMEOUT > Duration::from_secs(20));
        assert!(
            DEFAULT_POLL_TIMEOUT + POLL_TIMEOUT_SLACK < Duration::from_secs(60),
            "the poll including slack must finish before a 60s proxy idle cut"
        );
        assert_eq!(
            WorkerGatewayEndpoints::poll_path(DEFAULT_POLL_TIMEOUT),
            "/api/v1/worker/poll?timeout_s=25"
        );
    }

    #[tokio::test]
    async fn poll_sends_the_25_second_ceiling_and_reads_204_as_no_commands() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        assert!(
            link.poll().await.expect("poll").is_empty(),
            "204 No Content is an empty long poll, not an error"
        );
        let request = hub.requests()[0].clone();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, WorkerGatewayEndpoints::POLL);
        assert_eq!(request.query.as_deref(), Some("timeout_s=25"));
        assert_eq!(
            link.state(),
            HubLinkState::Connecting,
            "a single-shot poll never moves the driver's lifecycle state"
        );

        hub.stub.poll_status.store(200, Ordering::SeqCst);
        hub.stub
            .poll_commands
            .lock()
            .unwrap()
            .push(sample_command("cmd-1"));
        let commands = link.poll().await.expect("poll");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].cmd_id, "cmd-1");
        assert_eq!(commands[0].worker_id, WORKER_ID);
    }

    // -- reconcile snapshot & retry policy ---------------------------------

    #[tokio::test]
    async fn the_reconcile_snapshot_reports_live_sessions_and_the_local_seq_id() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        link.enqueue(sample_status_event("T1")).expect("enqueue");
        link.track_session(sample_session("sess-1"));
        link.track_session(sample_session("sess-2"));
        link.untrack_session("sess-2");

        let snapshot = link.snapshot().expect("snapshot");
        assert_eq!(snapshot.worker_id, WORKER_ID);
        assert_eq!(snapshot.reported_seq_id, 1);
        assert_eq!(snapshot.last_ack_seq_id, 0);
        assert_eq!(snapshot.active_sessions.len(), 1);
        assert_eq!(snapshot.active_sessions[0].session_id, "sess-1");
        assert!(snapshot.reported_at_ms > 0);

        // Ticket 03: the restart-reconcile sealed briefs ride in every snapshot.
        link.set_implement_flow_sealed_briefs(vec!["brief-42".to_string()]);
        let snapshot = link.snapshot().expect("snapshot");
        assert_eq!(
            snapshot.implement_flow_sealed_briefs,
            vec!["brief-42".to_string()]
        );
        link.set_implement_flow_sealed_briefs(Vec::new());
        assert!(link
            .snapshot()
            .expect("snapshot")
            .implement_flow_sealed_briefs
            .is_empty());

        let directive = link.reconcile().await.expect("reconcile");
        assert_eq!(directive.worker_id, WORKER_ID);
        let sent: ReconcileSnapshot =
            serde_json::from_value(hub.requests()[0].body.clone().expect("snapshot"))
                .expect("snapshot");
        assert_eq!(sent.active_sessions, snapshot.active_sessions);
        assert_eq!(sent.reported_seq_id, snapshot.reported_seq_id);
    }

    #[test]
    fn backoff_grows_to_the_cap_and_only_shortens_with_jitter() {
        assert_eq!(backoff_delay(0, 0), BACKOFF_BASE);
        assert_eq!(backoff_delay(1, 0), Duration::from_secs(1));
        assert_eq!(backoff_delay(2, 0), Duration::from_secs(2));

        for attempt in 0..8 {
            let without_jitter = backoff_delay(attempt, 0);
            let jittered = backoff_delay(attempt, 12_345);
            assert!(jittered <= without_jitter, "jitter only shortens the wait");
            assert!(
                jittered >= without_jitter.mul_f64(0.74),
                "jitter never cuts more than a quarter of the wait"
            );
        }

        assert_eq!(
            backoff_delay(40, 0),
            Duration::from_secs(30),
            "the backoff is capped, so a long outage still retries every 30s"
        );
        assert!(backoff_delay(40, 9_999) <= BACKOFF_CAP);
    }

    /// The `Active` flush burst has three exits, and a peer that stops retiring events must hit one:
    /// otherwise `flush_loop` re-posts the same batch with no sleep at all.
    #[test]
    fn an_active_flush_burst_stops_when_the_hub_stops_retiring_events() {
        let mut burst = FlushBurst::default();
        assert!(
            burst.record(3),
            "the first accepted batch continues the burst"
        );
        assert!(
            !burst.record(3),
            "an ack that did not advance ends the burst instead of re-posting"
        );

        let mut advancing = FlushBurst::default();
        for seq_id in 1..=10 {
            assert!(
                advancing.record(seq_id),
                "a progressing ack continues the burst"
            );
        }

        let mut bounded = FlushBurst::default();
        let mut sent = 0;
        while bounded.record(sent as u64 + 1) {
            sent += 1;
            assert!(
                sent <= MAX_ACTIVE_FLUSH_BATCHES,
                "the burst is bounded even when every ack advances"
            );
        }
        assert_eq!(sent, MAX_ACTIVE_FLUSH_BATCHES - 1);
    }

    #[test]
    fn the_default_state_db_lives_in_the_panel_home() {
        let panel_dir = crate::panel_home_dir_from(Some(std::ffi::OsString::from("/home/dev")))
            .expect("a HOME yields the panel directory");
        assert_eq!(panel_dir, PathBuf::from("/home/dev/.panel"));
        assert!(
            crate::panel_home_dir_from(None).is_none(),
            "a HOME-less process has no panel directory to offer"
        );

        let config = HubLinkConfig::with_default_state_db_in(
            Some(panel_dir),
            "https://hub.example.com",
            WORKER_ID,
            NODE_TOKEN,
        )
        .expect("a panel directory yields the default state db");
        assert_eq!(
            config.state_db_path,
            PathBuf::from("/home/dev/.panel").join(STATE_DB_FILE)
        );
        assert!(
            config
                .state_db_path
                .ends_with(format!(".panel/{STATE_DB_FILE}")),
            "the offline buffer lives in ~/.panel, got {:?}",
            config.state_db_path
        );
        assert!(
            HubLinkConfig::with_default_state_db_in(
                None,
                "https://hub.example.com",
                WORKER_ID,
                NODE_TOKEN
            )
            .is_none(),
            "without a HOME there is nowhere durable to buffer events"
        );
        assert_eq!(config.poll_timeout, DEFAULT_POLL_TIMEOUT);
        assert_eq!(config.proxy, ProxyConfig::FromEnvironment);
        assert!(config.custom_ca_cert_path.is_none());
    }

    #[tokio::test]
    async fn emit_persists_before_it_sends_and_reports_whether_it_left_the_workstation() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        let delivered = link.emit(sample_status_event("T1")).await.expect("emit");
        assert_eq!(delivered.envelope.seq_id, 1);
        assert!(delivered.delivered, "a reachable Hub accepts the upload");
        assert_eq!(link.pending_len().expect("count"), 0);
        assert_eq!(hub.accepted_seq_ids(), vec![1]);

        // An offline emit keeps the event and says so: durability does not depend on delivery,
        // but the caller is never told a buffered event was delivered.
        let offline = HubLink::new(
            HubLinkConfig::new(
                unused_base_url(),
                WORKER_ID,
                NODE_TOKEN,
                dir.path().join("offline.db"),
            )
            .with_proxy(ProxyConfig::Disabled),
        )
        .expect("offline link");
        let buffered = offline.emit(sample_status_event("T2")).await.expect("emit");
        assert!(
            !buffered.delivered,
            "an offline upload must not be reported as delivered"
        );
        assert_eq!(buffered.envelope.seq_id, 1);
        assert_eq!(offline.pending_len().expect("count"), 1);
        assert_eq!(
            offline.state(),
            HubLinkState::Connecting,
            "only the lifecycle driver owns the state, so a concurrent emit cannot reset the driver's backoff counter"
        );
    }

    #[tokio::test]
    async fn emit_reports_not_delivered_when_the_hub_acks_behind_the_batch() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = StubHub::spawn().await;
        let link = hub.link(dir.path(), NODE_TOKEN);

        link.enqueue(sample_status_event("T1")).expect("enqueue");
        link.enqueue(sample_status_event("T2")).expect("enqueue");
        // A Hub that accepts the upload but only retires seq_id 1.
        hub.stub.events_ack_ceiling.store(1, Ordering::SeqCst);

        let outcome = link.emit(sample_status_event("T3")).await.expect("emit");
        assert_eq!(outcome.envelope.seq_id, 3);
        assert!(
            !outcome.delivered,
            "an ack below the envelope's seq_id leaves it buffered, so it is not delivered"
        );
        assert_eq!(link.last_ack_seq_id().expect("ack"), 1);
        assert_eq!(link.pending_len().expect("count"), 2);
    }
}
