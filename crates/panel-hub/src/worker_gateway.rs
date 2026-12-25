//! The Worker gateway: `25 s` long-poll command delivery, `(worker_id, seq_id)` idempotent
//! ingestion, and reconnect reconciliation.
//!
//! See `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" →
//! `worker_gateway`, plus `docs/architecture.md` §"HTTPS Long-Polling".
//!
//! Three endpoints, all on the Worker (`Domain B`) island, so every one of them authenticates
//! only by `Authorization: Bearer <node_token>`:
//!
//! | Route | Shape |
//! | :--- | :--- |
//! | `GET /api/v1/worker/poll?timeout_s=25` | `200 [HubCommandEnvelope, …]` or `204 No Content` |
//! | `POST /api/v1/worker/events` | `WorkerEventBatch` → [`EventsAccepted`], then the applied events go to the workflow runtime |
//! | `POST /api/v1/worker/reconcile` | `ReconcileSnapshot` → `ReconcileDirective` |
//!
//! # Why a long poll and not a WebSocket
//!
//! The Worker lives behind an enterprise NAT/TLS proxy that silently drops connections after
//! 30–60 s of idleness. The Hub therefore *never* holds a connection longer than
//! [`LONG_POLL_CEILING_SECS`] (`25 s`) before answering `204 No Content`, which is a clean close
//! the proxy can pass through. New work does not wait for the ceiling: [`WorkerGateway::enqueue_command`]
//! wakes the suspended poll through a per-worker [`tokio::sync::Notify`], so a directive reaches
//! the Worker in single-digit milliseconds.
//!
//! # Idempotency
//!
//! Two independent counters, per `GLOSSARY.md` §5 and `panel_protocol::wire`:
//!
//! * **Hub → Worker**: `outbox_commands` rows are handed out exactly once per dispatch. A row is
//!   *pending* while `dispatched_at_ms IS NULL AND acked_at_ms IS NULL`, becomes *in flight* when
//!   [`WorkerGateway::poll_until`] stamps it, and leaves the outbox when the Worker acks its
//!   `cmd_id`. The poll never repeats an in-flight directive: a command whose session died is
//!   recovered by [`WorkerGateway::reconcile_directive`], which is the only caller of
//!   [`crate::db::Db::requeue_outbox_command`] (`SET dispatched_at_ms = NULL`). Re-delivering every
//!   unacked command instead made a real Worker start the same Stage 2 snapshot twice (`P0-5`).
//! * **Worker → Hub**: the Worker stamps a monotonic `seq_id` on every event *before* persisting
//!   it locally, so a retried batch re-sends the same numbers. Ingestion advances
//!   `workers.last_ack_seq_id` and applies only `seq_id > last_ack_seq_id`, in ascending order,
//!   inside one SQLite transaction that also marks `ack_cmd_ids` **and writes one
//!   `worker_event_log` row per accepted event**. An overlapping retry (`[1, 2, 3]` then
//!   `[2, 3, 4]`) therefore applies each event exactly once.
//!
//! # Acked means applied, or owed
//!
//! The spec's "apply the state machine transitions inside the ingest transaction" cannot be taken
//! literally: applying an event can call `solution-mcp` over HTTP and publish SSE frames, and holding
//! SQLite's single write lock across a remote call would stall the whole Hub. Ingestion therefore
//! commits the ack *and* the ledger row together, and [`apply_pending_events`] turns ledger rows into
//! state afterwards — after every batch, on reconcile, and at Hub boot. A row is closed only once its
//! effect committed, so an acknowledged event is never lost between the two steps; see
//! `docs/adr/0001-ingested-events-are-applied-through-a-durable-ledger.md`.
//!
//! # Reconcile
//!
//! A reconnect is a disagreement about the world, so [`WorkerGateway::reconcile_directive`] resolves
//! it against the outbox alone — never against timing:
//!
//! * an in-flight (dispatched, unacked) command whose `(brief_id, proposal_round)` or `ticket_id`
//!   the Worker reports as an active session → **keep waiting**, do not re-dispatch;
//! * an in-flight command with no matching session (crash, restart, lost worktree) → **re-queue**
//!   it for the next poll;
//! * a reported session the Hub expects nothing from — a superseded round, an abandoned ticket, a
//!   session that outlived its command — → **abort**, unless it is `SessionScope::Unmanaged`
//!   (the developer's own terminal is never the Hub's to kill).
//!
//! # Where the SQL lives
//!
//! Not here. Every statement is a typed method on [`crate::db::Db`] (`enqueue_outbox_command`,
//! `claim_deliverable_outbox_commands` for the poll, `unacked_outbox_commands` for reconcile,
//! `requeue_outbox_command`, `ingest_event_batch`, `pending_worker_events`,
//! `mark_worker_events_applied`), so this module owns transport, ordering and policy while `db`
//! keeps its role as the only module that speaks SQL.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
// The upload response is the protocol's type, not a Hub-local one: `panel-worker` deserializes the
// same definition, so the two sides of `POST /api/v1/worker/events` cannot drift apart.
use panel_protocol::state::WorkflowStage;
pub use panel_protocol::wire::EventsAccepted;
use panel_protocol::wire::{
    ActiveSessionReport, HubCommand, HubCommandEnvelope, ReconcileDirective, ReconcileSnapshot,
    SessionScope, WorkerEventBatch, WorkerEventEnvelope,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Notify;

use crate::auth::{ApiError, WorkerNode};
use crate::db::{Db, DbError, OutboxCommandRow};
use crate::{now_ms, random_hex, AppState};

/// The hard ceiling of one long poll, in seconds.
///
/// Chosen because the enterprise proxy in front of the Worker drops a connection after 30–60 s of
/// idleness: answering at `25 s` always beats the proxy, so the Worker sees `204 No Content`
/// rather than a spurious gateway error. The reverse proxy's own `proxy_read_timeout` must be set
/// to `>= 35 s` (`docs/specs/m2-panel-hub.md` §"Further Notes").
pub const LONG_POLL_CEILING_SECS: u64 = 25;

/// The long poll's default ceiling when the Worker sends no `timeout_s`.
pub const DEFAULT_POLL_TIMEOUT_SECS: u64 = LONG_POLL_CEILING_SECS;

/// Prefix of a `cmd_id`, so a leaked identifier is greppable in a Worker log.
const COMMAND_ID_PREFIX: &str = "cmd_";

/// Bytes of entropy behind a `cmd_id`.
const COMMAND_ID_ENTROPY_BYTES: usize = 8;

/// Clamp a requested long-poll ceiling to `[0, `[`LONG_POLL_CEILING_SECS`]`]`.
///
/// A Worker may ask for a shorter poll (tests and the mobile-ish clients use `0`), never a longer
/// one: the `25 s` ceiling is what keeps the connection inside every supported proxy's idle
/// timeout, so it is not negotiable from the outside.
pub fn clamp_timeout_secs(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(DEFAULT_POLL_TIMEOUT_SECS)
        .min(LONG_POLL_CEILING_SECS)
}

/// Everything the gateway can fail with.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// The outbox or the worker row rejected the statement.
    #[error(transparent)]
    Db(#[from] DbError),
    /// A stored directive could not be read back as a [`HubCommand`].
    ///
    /// Only possible if the column was written by hand: the Hub is the sole writer of
    /// `outbox_commands.payload_json`.
    #[error("stored directive payload is not a HubCommand: {0}")]
    Payload(#[from] serde_json::Error),
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        ApiError::internal(self).into_response()
    }
}

/// The `GET /api/v1/worker/poll` query string.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct PollQuery {
    /// How long to suspend before answering `204 No Content`; clamped to
    /// [`LONG_POLL_CEILING_SECS`]. Absent means [`DEFAULT_POLL_TIMEOUT_SECS`].
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

// ---------------------------------------------------------------------------
// Wake registry
// ---------------------------------------------------------------------------

/// Per-worker wake channels: one [`Notify`] per Worker that is currently long-polling.
///
/// The registry only ever *wakes* waiters (`notify_waiters`); it never parks state, because the
/// outbox row *is* the state. A poll that is woken re-queries the outbox, so a spurious wake costs
/// one `SELECT` and a missed wake is corrected by the poll's own re-check before it suspends.
#[derive(Debug, Default)]
struct WakeRegistry {
    waiting: Mutex<HashMap<String, Arc<Notify>>>,
}

impl WakeRegistry {
    /// The wake channel for `worker_id`, creating it on first use.
    ///
    /// A poisoned lock is recovered rather than propagated: a panic in an unrelated handler must not
    /// turn every later poll into a `500`.
    fn notifier(&self, worker_id: &str) -> Arc<Notify> {
        let mut waiting = self
            .waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(waiting.entry(worker_id.to_string()).or_default())
    }

    /// Wake every poll currently suspended for `worker_id`.
    fn wake(&self, worker_id: &str) {
        self.notifier(worker_id).notify_waiters();
    }
}

// ---------------------------------------------------------------------------
// Gateway
// ---------------------------------------------------------------------------

/// The Worker gateway: persistent outbox delivery, idempotent ingestion, reconciliation.
///
/// Holds the database handle plus the wake registry, so the module that enqueues a directive
/// (`workflow_engine`, M2-T3; the ticket scheduler, M2-T4) goes through
/// [`WorkerGateway::enqueue_command`] and the long poll wakes without either side knowing about the
/// other's scheduling.
#[derive(Debug)]
pub struct WorkerGateway {
    db: Db,
    wakes: WakeRegistry,
    worker_last_seen_ms: Mutex<HashMap<String, i64>>,
}

impl WorkerGateway {
    /// Build a gateway over `db`.
    pub fn new(db: Db) -> Self {
        Self {
            db,
            wakes: WakeRegistry::default(),
            worker_last_seen_ms: Mutex::new(HashMap::new()),
        }
    }

    /// Record the latest poll/upload/reconcile timestamp for `worker_id`.
    pub fn record_worker_seen(&self, worker_id: &str, seen_at_ms: i64) {
        self.worker_last_seen_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(worker_id.to_string(), seen_at_ms);
    }

    /// Return the latest recorded poll/upload/reconcile timestamp for `worker_id`, if any.
    pub fn worker_last_seen_ms(&self, worker_id: &str) -> Option<i64> {
        self.worker_last_seen_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(worker_id)
            .copied()
    }

    /// Persist `command` for `worker_id` and wake any suspended poll.
    ///
    /// The `cmd_id` and the per-worker dispatch `seq_id` are assigned here (the sequence by the
    /// outbox insert, atomically), so the returned envelope is exactly what the Worker will see on
    /// its next poll and exactly what it echoes back in `ack_cmd_ids`. The wake fires after the
    /// insert commits, so a woken poll can never read a row that is still uncommitted.
    pub async fn enqueue_command(
        &self,
        worker_id: &str,
        project_id: Option<&str>,
        command: HubCommand,
    ) -> Result<HubCommandEnvelope, GatewayError> {
        let cmd_id = format!(
            "{COMMAND_ID_PREFIX}{}",
            random_hex(COMMAND_ID_ENTROPY_BYTES)
        );
        let payload_json =
            serde_json::to_string(&command).expect("a HubCommand always serializes to JSON");
        let row = self
            .db
            .enqueue_outbox_command(&cmd_id, worker_id, project_id, &payload_json, now_ms())
            .await?;
        let envelope = envelope_from_row(&row)?;
        self.wakes.wake(worker_id);
        Ok(envelope)
    }

    /// Suspend until `worker_id` has a *pending* command or `timeout` elapses.
    ///
    /// `Ok(None)` is the `204 No Content` case. Claimed commands are stamped `dispatched_at_ms`
    /// before they are returned, which is what makes them "in flight" for
    /// [`Self::reconcile_directive`] — and what keeps the next poll from repeating them.
    pub async fn poll_until(
        &self,
        worker_id: &str,
        timeout: Duration,
    ) -> Result<Option<Vec<HubCommandEnvelope>>, GatewayError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(envelopes) = self.deliver_pending(worker_id).await? {
                return Ok(Some(envelopes));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }

            // Register interest *before* re-reading the outbox: an enqueue that commits between
            // the query above and this line would otherwise leave the poll parked until the
            // ceiling. `notify_waiters` only wakes registered waiters, so the registration is
            // what makes the wake reachable.
            let notifier = self.wakes.notifier(worker_id);
            let notified = notifier.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(envelopes) = self.deliver_pending(worker_id).await? {
                return Ok(Some(envelopes));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return Ok(None);
            }
        }
    }

    /// Hand every *pending* directive to the Worker, stamping each one as in flight.
    ///
    /// Pending means `dispatched_at_ms IS NULL AND acked_at_ms IS NULL` (see
    /// [`Db::claim_deliverable_outbox_commands`]): a command the Worker already received is not
    /// handed out again, which is what keeps a long-polling daemon from starting the same session
    /// on every round trip. Recovering a command whose session died is reconcile's job, not the
    /// poll's.
    async fn deliver_pending(
        &self,
        worker_id: &str,
    ) -> Result<Option<Vec<HubCommandEnvelope>>, GatewayError> {
        let rows = self
            .db
            .claim_deliverable_outbox_commands(worker_id, now_ms())
            .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let envelopes = rows
            .iter()
            .map(envelope_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(envelopes))
    }

    /// Durably ingest one Worker batch: retire `ack_cmd_ids`, record every newly applied event in
    /// the applied-event ledger, and advance `last_ack_seq_id` — all in one SQLite transaction.
    ///
    /// The ledger row commits with the ack, so the events this returns in
    /// [`EventsAccepted::applied_seq_ids`] are readable back through [`Self::pending_events`] until
    /// the workflow runtime has actually applied them. That is the whole anti-loss guarantee: the
    /// ack can never overtake the state-machine effect, because the effect is reconstructible from
    /// the ledger.
    pub async fn ingest(&self, batch: &WorkerEventBatch) -> Result<EventsAccepted, GatewayError> {
        let ingest = self
            .db
            .ingest_event_batch(
                &batch.worker_id,
                &batch.ack_cmd_ids,
                &batch.events,
                now_ms(),
            )
            .await?;
        Ok(EventsAccepted {
            worker_id: batch.worker_id.clone(),
            last_accepted_seq_id: ingest.last_ack_seq_id,
            applied_seq_ids: ingest.applied_seq_ids,
            ignored_seq_ids: ingest.ignored_seq_ids,
            acked_cmd_ids: batch.ack_cmd_ids.clone(),
        })
    }

    /// Every ingested event of `worker_id` whose state-machine effect has not landed yet.
    ///
    /// The replay source: called after every batch, on reconnect reconcile, and at Hub boot, so an
    /// event that was acked while the runtime could not act on it (a brief not yet persisted, a
    /// `Stage2EngineUnavailable` boot, a crash between the ledger insert and the effect) is applied
    /// exactly once later rather than lost.
    pub async fn pending_events(
        &self,
        worker_id: &str,
    ) -> Result<Vec<WorkerEventEnvelope>, GatewayError> {
        Ok(self.db.pending_worker_events(Some(worker_id)).await?)
    }

    /// Every ingested event on the whole Hub whose effect has not landed, in
    /// `(worker_id, seq_id)` order — the boot and reconcile replay source.
    pub async fn all_pending_events(&self) -> Result<Vec<WorkerEventEnvelope>, GatewayError> {
        Ok(self.db.pending_worker_events(None).await?)
    }

    /// Close the ledger rows of the events the runtime has applied.
    pub async fn mark_events_applied(
        &self,
        worker_id: &str,
        seq_ids: &[u64],
    ) -> Result<u64, GatewayError> {
        Ok(self
            .db
            .mark_worker_events_applied(worker_id, seq_ids, now_ms())
            .await?)
    }

    /// Resolve a reconnect [`ReconcileSnapshot`] against the outbox.
    ///
    /// See the module docs: a live session keeps its command in flight, a lost Stage 2 session
    /// hands the command back to the poll queue, a lost Stage 3 session retires the command and
    /// surfaces a recovery card instead of blind auto-relaunch, and a session no pending command
    /// accounts for is an orphan to abort — except for `SessionScope::Unmanaged`, which is never
    /// the Hub's to kill.
    pub async fn reconcile_directive(
        &self,
        snapshot: &ReconcileSnapshot,
    ) -> Result<ReconcileDirective, GatewayError> {
        self.reconcile_directive_with_lost_stage3(snapshot)
            .await
            .map(|(directive, _)| directive)
    }

    /// Reconcile `snapshot` against `outbox_commands` and also return `brief_id`s whose Stage 3
    /// `ImplementFlow` session vanished on Worker crash/reboot so the caller can open recovery cards.
    pub async fn reconcile_directive_with_lost_stage3(
        &self,
        snapshot: &ReconcileSnapshot,
    ) -> Result<(ReconcileDirective, Vec<String>), GatewayError> {
        let worker_id = snapshot.worker_id.as_str();
        // The Worker's own `reported_seq_id` is only ever diagnostic: what decides whether an event
        // still owes a state-machine effect is the Hub's ledger, not the Worker's belief.
        let pending = self.pending_events(worker_id).await?;
        let unacked = self.db.unacked_outbox_commands(worker_id).await?;
        let mut envelopes = Vec::with_capacity(unacked.len());
        for row in &unacked {
            envelopes.push(envelope_from_row(row)?);
        }

        let mut brief_stages: std::collections::HashMap<String, Option<WorkflowStage>> =
            std::collections::HashMap::new();
        let mut active_expected: Vec<SessionBinding> = Vec::new();
        let mut keep_waiting_cmd_ids = Vec::new();
        let mut reenqueue_commands = Vec::new();
        let mut lost_stage3_brief_ids = Vec::new();
        let mut retired_cmd_ids = Vec::new();

        for (row, envelope) in unacked.iter().zip(&envelopes) {
            let binding = session_binding(&envelope.command);
            let is_cancelled = match binding.brief_id() {
                Some(brief_id) => {
                    let stage = match brief_stages.get(brief_id) {
                        Some(cached) => *cached,
                        None => {
                            let loaded = self.db.brief_stage(brief_id).await?;
                            brief_stages.insert(brief_id.to_string(), loaded);
                            loaded
                        }
                    };
                    stage == Some(WorkflowStage::Cancelled)
                }
                None => false,
            };
            if is_cancelled
                && !matches!(
                    envelope.command,
                    HubCommand::CancelBrief(_)
                        | HubCommand::ArchiveBrief(_)
                        | HubCommand::RetryWorktreeCleanup(_)
                )
            {
                retired_cmd_ids.push(row.cmd_id.clone());
                continue;
            }
            active_expected.push(binding.clone());
            if row.dispatched_at_ms.is_none() {
                // Not in flight: the next poll delivers it, so there is nothing to recover.
                continue;
            }
            if binding.is_served_by(&snapshot.active_sessions) {
                keep_waiting_cmd_ids.push(row.cmd_id.clone());
            } else if let SessionBinding::ImplementFlow { brief_id } = binding {
                // Stage 3 `ImplementFlow` crashes/reboots must clean up and surface a recovery card
                // rather than silently re-launching from the outbox (`ADR-0017`).
                retired_cmd_ids.push(row.cmd_id.clone());
                if !lost_stage3_brief_ids.contains(&brief_id) {
                    lost_stage3_brief_ids.push(brief_id);
                }
            } else {
                self.db.requeue_outbox_command(&row.cmd_id).await?;
                reenqueue_commands.push(envelope.clone());
            }
        }

        if !retired_cmd_ids.is_empty() {
            self.db
                .ack_outbox_commands(worker_id, &retired_cmd_ids, now_ms())
                .await?;
        }

        let mut abort_session_ids: Vec<String> = Vec::new();
        for session in &snapshot.active_sessions {
            if session.scope == SessionScope::Unmanaged {
                continue;
            }
            let brief_cancelled = match session.brief_id.as_deref() {
                Some(brief_id) => {
                    let stage = match brief_stages.get(brief_id) {
                        Some(cached) => *cached,
                        None => {
                            let loaded = self.db.brief_stage(brief_id).await?;
                            brief_stages.insert(brief_id.to_string(), loaded);
                            loaded
                        }
                    };
                    stage == Some(WorkflowStage::Cancelled)
                }
                None => false,
            };
            if !brief_cancelled
                && active_expected
                    .iter()
                    .any(|binding| binding.serves(session))
            {
                continue;
            }
            if !abort_session_ids.contains(&session.session_id) {
                abort_session_ids.push(session.session_id.clone());
            }
        }

        Ok((
            ReconcileDirective {
                worker_id: worker_id.to_string(),
                abort_session_ids,
                keep_waiting_cmd_ids,
                reenqueue_commands,
                last_ack_seq_id: self.db.last_ack_seq_id(worker_id).await?,
                replayed_seq_ids: pending.iter().map(|envelope| envelope.seq_id).collect(),
                retained_briefs_by_project: self.db.retained_briefs_by_project(worker_id).await?,
                decided_at_ms: now_ms(),
            },
            lost_stage3_brief_ids,
        ))
    }
}

/// Assemble the wire envelope the Worker sees from its stored outbox row.
///
/// A row without a dispatch sequence (the column is nullable) answers `seq_id: 0` rather than
/// panicking: the Worker only echoes the number back as an idempotency hint, and `cmd_id` is the
/// identity it actually acks.
fn envelope_from_row(row: &OutboxCommandRow) -> Result<HubCommandEnvelope, GatewayError> {
    Ok(HubCommandEnvelope {
        cmd_id: row.cmd_id.clone(),
        worker_id: row.worker_id.clone(),
        seq_id: row.seq_id.unwrap_or(0).max(0) as u64,
        issued_at_ms: row.created_at_ms,
        command: serde_json::from_str(&row.payload_json)?,
    })
}

/// The dispatch scope of a directive: which `(brief_id, round)` or `ticket_id` session it starts.
///
/// Directives that start no session (`ScanBaseline`, `DecisionReply`, `AbortSession`,
/// `FinalizeAcceptance`, `ReconcileIntegration`, `ResolveConflictWithAgent`) have no scope, so
/// reconciliation never waits on a session for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionBinding {
    /// A Stage 2 round: `DispatchExplore` / `DispatchCompare`.
    Stage2 {
        /// The requirement being explored or compared.
        brief_id: String,
        /// The round the session works on.
        proposal_round: u32,
    },
    /// A Stage 3 `/pi-matt-implement-flow` session: `DispatchImplementFlow` / `ReworkStage4`.
    ImplementFlow {
        /// The requirement the orchestrator session implements.
        brief_id: String,
    },
    /// The directive starts no managed session.
    None,
}

/// The session binding of `command`; see [`SessionBinding`].
pub fn session_binding(command: &HubCommand) -> SessionBinding {
    match command {
        HubCommand::DispatchExplore(command) => SessionBinding::Stage2 {
            brief_id: command.brief.brief_id.clone(),
            proposal_round: command.proposal_round,
        },
        HubCommand::DispatchStage2Grill(command) => SessionBinding::Stage2 {
            brief_id: command.brief.brief_id.clone(),
            proposal_round: command.proposal_round,
        },
        HubCommand::DispatchCompare(command) => SessionBinding::Stage2 {
            brief_id: command.brief.brief_id.clone(),
            proposal_round: command.proposal_round,
        },
        HubCommand::PrepareImplementFlowBranch(command) => SessionBinding::ImplementFlow {
            brief_id: command.brief_id.clone(),
        },
        HubCommand::DispatchImplementFlow(command) => SessionBinding::ImplementFlow {
            brief_id: command.brief_id.clone(),
        },
        HubCommand::ReworkStage4(command) => SessionBinding::ImplementFlow {
            brief_id: command.brief_id.clone(),
        },
        _ => SessionBinding::None,
    }
}

impl SessionBinding {
    /// The `brief_id` this binding targets, if any.
    pub fn brief_id(&self) -> Option<&str> {
        match self {
            SessionBinding::Stage2 { brief_id, .. }
            | SessionBinding::ImplementFlow { brief_id } => Some(brief_id.as_str()),
            SessionBinding::None => None,
        }
    }

    /// Whether `session` is the session this directive starts.
    pub fn serves(&self, session: &ActiveSessionReport) -> bool {
        match (self, session.scope) {
            (
                SessionBinding::Stage2 {
                    brief_id,
                    proposal_round,
                },
                SessionScope::ManagedStage2,
            ) => {
                session.brief_id.as_deref() == Some(brief_id.as_str())
                    && session.proposal_round == Some(*proposal_round)
            }
            (SessionBinding::ImplementFlow { brief_id }, SessionScope::ManagedImplementFlow) => {
                session.brief_id.as_deref() == Some(brief_id.as_str())
            }
            _ => false,
        }
    }

    /// Whether any of `sessions` is the session this directive starts.
    pub fn is_served_by(&self, sessions: &[ActiveSessionReport]) -> bool {
        sessions.iter().any(|session| self.serves(session))
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /api/v1/worker/poll`: hand out every pending directive, or suspend up to the clamped
/// `timeout_s` and answer `204 No Content`.
pub async fn poll_commands(
    State(state): State<AppState>,
    node: WorkerNode,
    Query(query): Query<PollQuery>,
) -> Response {
    let seen_at = now_ms();
    state.gateway.record_worker_seen(&node.worker_id, seen_at);
    state
        .web
        .supersede_worker_offline(&node.worker_id, seen_at)
        .await;
    let timeout = Duration::from_secs(clamp_timeout_secs(query.timeout_s));
    match state.gateway.poll_until(&node.worker_id, timeout).await {
        Ok(Some(envelopes)) => (StatusCode::OK, Json(envelopes)).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => err.into_response(),
    }
}

/// `POST /api/v1/worker/events`: retire acknowledged commands, ingest the batch's events, and hand
/// the ones this batch applied to the workflow runtime.
pub async fn submit_events(
    State(state): State<AppState>,
    node: WorkerNode,
    Json(batch): Json<WorkerEventBatch>,
) -> Response {
    if let Some(rejection) = worker_mismatch(&node, &batch.worker_id) {
        return rejection;
    }
    if let Some(envelope) = batch
        .events
        .iter()
        .find(|envelope| envelope.worker_id != node.worker_id)
    {
        return worker_mismatch(&node, &envelope.worker_id)
            .expect("a mismatched envelope always yields a rejection");
    }
    let seen_at = now_ms();
    state.gateway.record_worker_seen(&node.worker_id, seen_at);
    match state.gateway.ingest(&batch).await {
        Ok(accepted) => {
            // The batch is durable at this point. Applying it is a *second* step that the ledger
            // makes recoverable, so a runtime error here is retried by the next replay instead of
            // being turned into a response status the Worker would answer by re-sending a batch the
            // Hub must then ignore as duplicate.
            let seen_at = now_ms();
            state.gateway.record_worker_seen(&node.worker_id, seen_at);
            state
                .web
                .supersede_worker_offline(&node.worker_id, seen_at)
                .await;
            apply_pending_events(&state).await;
            (StatusCode::OK, Json(accepted)).into_response()
        }
        Err(err) => err.into_response(),
    }
}

/// Apply every event the Hub owes a state-machine effect, in `(worker_id, seq_id)` order.
///
/// [`WorkerGateway::ingest`] owns delivery, `(worker_id, seq_id)` deduplication *and* the durable
/// ledger; the runtime owns what each event means ([`crate::web_api::WebRuntime::apply_pending`],
/// which routes Stage 2 events to the [`crate::workflow_engine::WorkflowEngine`] and Stage 3/4
/// events to the [`crate::web_api::ImplementFlowScheduler`]).
///
/// This is the single application path: a fresh batch, a reconnect reconcile and a Hub boot all
/// call it, so there is exactly one place where an ingested event becomes state and one place where
/// the ledger row is closed. An event that fails to apply keeps its ledger row (and is logged), so
/// the next replay retries it; each stage step is a compare-and-set, so a retry cannot double-apply.
///
/// The replay is inline, so a Worker's `200` means "ingested *and* acted on" for the normal case:
/// batches apply in arrival order and no test or operator has to wait for a background task to see a
/// stage move. The only slow step inside it is Stage 2.2's `solution-mcp` submission, bounded by
/// [`crate::mcp_client::McpCallPolicy`]; the minutes-long part of that job is driven in the
/// background by [`crate::workflow_engine::WorkflowEngine::spawn_driver`].
pub(crate) async fn apply_pending_events(state: &AppState) {
    if let Err(error) = state.web.apply_pending(&state.gateway).await {
        eprintln!("panel-hub: could not replay the applied-event ledger: {error}");
    }
}

/// `POST /api/v1/worker/reconcile`: align the Worker's live sessions with the Hub outbox.
pub async fn reconcile(
    State(state): State<AppState>,
    node: WorkerNode,
    Json(snapshot): Json<ReconcileSnapshot>,
) -> Response {
    if let Some(rejection) = worker_mismatch(&node, &snapshot.worker_id) {
        return rejection;
    }
    // Reconcile is the Worker's "I may have missed something" moment, so it is also the Hub's:
    // anything still sitting in the applied-event ledger is applied *before* the directive is
    // computed, so `replayed_seq_ids` answers with what the Hub still owes rather than with what it
    // owed a moment ago.
    let seen_at = now_ms();
    state.gateway.record_worker_seen(&node.worker_id, seen_at);
    state
        .web
        .supersede_worker_offline(&node.worker_id, seen_at)
        .await;
    apply_pending_events(&state).await;
    match state
        .gateway
        .reconcile_directive_with_lost_stage3(&snapshot)
        .await
    {
        Ok((mut directive, lost_stage3_brief_ids)) => {
            for brief_id in lost_stage3_brief_ids {
                if snapshot
                    .implement_flow_sealed_briefs
                    .iter()
                    .any(|sealed| sealed == &brief_id)
                {
                    // The Worker reports this brief's Stage 3 ledger as sealed and its
                    // orchestrator session gone: its restart reconcile auto-completes the brief
                    // (re-emits `ImplementFlowCompleted` + the Stage 4 offer) without respawning
                    // a session, so the recovery card would contradict the ledger's ground truth
                    // (ticket 03; the ledger is the single source of truth).
                    continue;
                }
                if let Err(err) = state.web.on_stage3_session_lost(&brief_id).await {
                    eprintln!(
                        "panel-hub: could not open Stage 3 recovery card for `{brief_id}`: {err}"
                    );
                }
            }
            match state
                .web
                .recover_lost_stage2_grill_sessions(
                    &node.worker_id,
                    &snapshot.active_sessions,
                    &directive.reenqueue_commands,
                )
                .await
            {
                Ok(recovered) => directive.reenqueue_commands.extend(recovered),
                Err(err) => eprintln!(
                    "panel-hub: could not recover Stage 2 grill sessions for `{}`: {err}",
                    node.worker_id
                ),
            }
            (StatusCode::OK, Json(directive)).into_response()
        }
        Err(err) => err.into_response(),
    }
}

/// `403` when an upload claims a `worker_id` the authenticated `Node Token` does not own.
///
/// The upload's `worker_id` is never trusted over the credential: without this check a Worker
/// holding a valid token could retire another Worker's commands or advance its `last_ack_seq_id`.
/// The per-event `worker_id` is checked too, because `(worker_id, seq_id)` is the deduplication
/// identity — an envelope that claims another Worker would otherwise be ingested into this
/// Worker's sequence.
fn worker_mismatch(node: &WorkerNode, claimed: &str) -> Option<Response> {
    if node.worker_id == claimed {
        return None;
    }
    Some(
        (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "worker_id_mismatch",
                "message": "the upload claims a worker_id other than the authenticated Node Token's"
            })),
        )
            .into_response(),
    )
}

#[cfg(test)]
mod tests {
    //! `docs/specs/m2-panel-hub.md` Testing Decisions §1 routes every Hub test through the Axum
    //! router seam, and every test below drives the gateway over HTTP only — including the parts
    //! that used to reach into the process:
    //!
    //! * the Worker credential is issued through `POST /api/v1/admin/worker-tokens`, the route an
    //!   operator uses, not by writing `workers` directly;
    //! * the runtime's side effects are observed on `GET /api/v1/events/stream`, the SSE channel
    //!   `panel-web` reads, not on the in-process bus.
    //!
    //! One thing steps behind that seam on purpose: the outbox is filled through
    //! [`WorkerGateway::enqueue_command`] — the exact entry point `workflow_engine` (M2-T3) and the
    //! ticket scheduler (M2-T4) call. There is no "enqueue" endpoint, because the Worker never
    //! enqueues: the Hub does.

    use super::*;
    use crate::auth::{AuthConfig, CSRF_HEADER};
    use crate::{bootstrap_admin_user, router, Db};
    use axum::body::Body;
    use axum::http::{header, Request};
    use axum::response::Response;
    use axum::Router;
    use panel_protocol::domain::RequirementBrief;
    use panel_protocol::state::AgentRunState;
    use panel_protocol::wire::{
        AgentHeartbeatEvent, DispatchExploreCommand, DispatchImplementFlowCommand,
        ScanBaselineCommand, WorkerEvent, WorkerEventEnvelope,
    };
    use serde::Serialize;
    use serde_json::Value;
    use tower::ServiceExt;

    const USERNAME: &str = "commander";
    const PASSWORD: &str = "correct-horse-battery-staple";

    struct Harness {
        _dir: tempfile::TempDir,
        state: AppState,
        app: Router,
        worker_id: String,
        node_token: String,
        cookie: String,
        csrf: String,
    }

    async fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("temp dir");
        let database = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open database");
        database.init().await.expect("init schema");
        bootstrap_admin_user(&database, USERNAME, PASSWORD)
            .await
            .expect("commander account");
        let state = AppState::new(database, AuthConfig::default());
        let mut harness = Harness {
            _dir: dir,
            app: router(state.clone()),
            state,
            worker_id: String::new(),
            node_token: String::new(),
            cookie: String::new(),
            csrf: String::new(),
        };
        let (cookie, csrf) = harness.login().await;
        harness.cookie = cookie;
        harness.csrf = csrf;
        let (worker_id, node_token) = harness.register_worker("work-wsl-01").await;
        harness.worker_id = worker_id;
        harness.node_token = node_token;
        harness
    }

    impl Harness {
        /// `POST /api/v1/auth/login`: the session every Web-session route needs.
        async fn login(&self) -> (String, String) {
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({ "username": USERNAME, "password": PASSWORD }))
                        .expect("login body"),
                ))
                .expect("request");
            let response = self.app.clone().oneshot(request).await.expect("route");
            assert_eq!(response.status(), StatusCode::OK);
            let cookie = response
                .headers()
                .get(header::SET_COOKIE)
                .expect("set-cookie")
                .to_str()
                .expect("ascii cookie")
                .split(';')
                .next()
                .and_then(|pair| pair.split_once('='))
                .map(|(name, value)| format!("{name}={value}"))
                .expect("session token");
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("body");
            let body: Value = serde_json::from_slice(&bytes).expect("login answer");
            let csrf = body["csrf_token"].as_str().expect("csrf").to_string();
            (cookie, csrf)
        }

        /// Register another Worker on the same Hub through the admin route an operator uses,
        /// returning `(worker_id, node_token)`.
        async fn register_worker(&self, name: &str) -> (String, String) {
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/admin/worker-tokens")
                .header(header::COOKIE, &self.cookie)
                .header(CSRF_HEADER, &self.csrf)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({ "name": name })).expect("token body"),
                ))
                .expect("request");
            let response = self.app.clone().oneshot(request).await.expect("route");
            assert_eq!(response.status(), StatusCode::CREATED);
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("body");
            let body: Value = serde_json::from_slice(&bytes).expect("token answer");
            (
                body["worker_id"].as_str().expect("worker id").to_string(),
                body["node_token"].as_str().expect("node token").to_string(),
            )
        }

        /// `GET /api/v1/events/stream`: the SSE response `panel-web` consumes.
        async fn open_event_stream(&self) -> Response {
            let request = Request::builder()
                .method("GET")
                .uri("/api/v1/events/stream")
                .header(header::COOKIE, &self.cookie)
                .body(Body::empty())
                .expect("request");
            let response = self.app.clone().oneshot(request).await.expect("route");
            assert_eq!(response.status(), StatusCode::OK);
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(
                content_type.starts_with("text/event-stream"),
                "the console subscribes to SSE: {content_type}"
            );
            response
        }

        async fn enqueue(&self, command: HubCommand) -> HubCommandEnvelope {
            self.state
                .gateway
                .enqueue_command(&self.worker_id, Some("project-1"), command)
                .await
                .expect("enqueue command")
        }
    }

    async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = app.clone().oneshot(request).await.expect("route");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, body)
    }

    fn worker_request(h: &Harness, method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", h.node_token))
            .body(Body::empty())
            .expect("request")
    }

    fn worker_json(h: &Harness, uri: &str, body: &impl Serialize) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", h.node_token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_string(body).expect("serialize body"),
            ))
            .expect("request")
    }

    async fn poll(h: &Harness, timeout_s: u64) -> (StatusCode, Value) {
        let uri = format!("/api/v1/worker/poll?timeout_s={timeout_s}");
        send(&h.app, worker_request(h, "GET", &uri)).await
    }

    async fn post_events(h: &Harness, batch: &WorkerEventBatch) -> (StatusCode, Value) {
        send(&h.app, worker_json(h, "/api/v1/worker/events", batch)).await
    }

    async fn post_reconcile(h: &Harness, snapshot: &ReconcileSnapshot) -> (StatusCode, Value) {
        send(&h.app, worker_json(h, "/api/v1/worker/reconcile", snapshot)).await
    }

    fn accepted(body: Value) -> EventsAccepted {
        serde_json::from_value(body).expect("the events answer is an EventsAccepted body")
    }

    fn commands(body: Value) -> Vec<HubCommandEnvelope> {
        serde_json::from_value(body).expect("the poll answer is a Vec<HubCommandEnvelope>")
    }

    fn directive(body: Value) -> ReconcileDirective {
        serde_json::from_value(body).expect("the reconcile answer is a ReconcileDirective")
    }

    /// A batch of `seqs` heartbeats, acknowledging `acks`.
    fn batch(h: &Harness, acks: &[String], seqs: &[u64]) -> WorkerEventBatch {
        WorkerEventBatch {
            worker_id: h.worker_id.clone(),
            ack_cmd_ids: acks.to_vec(),
            events: seqs
                .iter()
                .map(|seq_id| WorkerEventEnvelope {
                    seq_id: *seq_id,
                    worker_id: h.worker_id.clone(),
                    emitted_at_ms: 1_732_000_000_000 + *seq_id as i64,
                    event: WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                        cwd: None,
                        session_id: "sess-agent".to_string(),
                        managed: true,
                        agent_kind: None,
                        state: AgentRunState::Running,
                        active_tool: Some("edit".to_string()),
                        tool_started_at_ms: None,
                        session_label: None,
                        reported_at_ms: 1_732_000_000_000 + *seq_id as i64,
                    }),
                })
                .collect(),
        }
    }

    fn scan_baseline() -> HubCommand {
        HubCommand::ScanBaseline(ScanBaselineCommand {
            project_id: "project-1".to_string(),
        })
    }

    fn dispatch_explore(brief_id: &str, proposal_round: u32) -> HubCommand {
        HubCommand::DispatchExplore(DispatchExploreCommand {
            brief: RequirementBrief {
                project_id: "project-1".to_string(),
                brief_id: brief_id.to_string(),
                title: "Add the worker gateway".to_string(),
                goal: "deliver directives over a 25 s long poll".to_string(),
                target_modules: vec!["<REPO_ROOT>/crates/panel-hub".to_string()],
                constraints: vec![],
                fast_track: false,
                created_at_ms: 1_732_000_000_000,
            },
            proposal_round,
            head_commit_sha: "c41031e".to_string(),
            grill_round: 1,
            grill_ledger: None,
        })
    }

    fn dispatch_ticket(brief_id: &str, _ticket_id: &str) -> HubCommand {
        HubCommand::DispatchImplementFlow(DispatchImplementFlowCommand {
            brief_id: brief_id.to_string(),
            spec_path: format!(".scratch/{brief_id}/spec.md"),
            integration_branch: format!("panel/{brief_id}/integration"),
            target_branch: "main".to_string(),
            resume: None,
        })
    }

    fn stage2_session(
        brief_id: &str,
        proposal_round: u32,
        session_id: &str,
    ) -> ActiveSessionReport {
        ActiveSessionReport {
            session_id: session_id.to_string(),
            scope: SessionScope::ManagedStage2,
            brief_id: Some(brief_id.to_string()),
            proposal_round: Some(proposal_round),
            ticket_id: None,
            state: AgentRunState::Running,
            started_at_ms: 1_732_000_000_000,
        }
    }

    fn implement_flow_session(brief_id: &str, session_id: &str) -> ActiveSessionReport {
        ActiveSessionReport {
            session_id: session_id.to_string(),
            scope: SessionScope::ManagedImplementFlow,
            brief_id: Some(brief_id.to_string()),
            proposal_round: None,
            ticket_id: None,
            state: AgentRunState::Running,
            started_at_ms: 1_732_000_000_000,
        }
    }

    fn unmanaged_session(session_id: &str) -> ActiveSessionReport {
        ActiveSessionReport {
            session_id: session_id.to_string(),
            scope: SessionScope::Unmanaged,
            brief_id: None,
            proposal_round: None,
            ticket_id: None,
            state: AgentRunState::Running,
            started_at_ms: 1_732_000_000_000,
        }
    }

    fn snapshot(h: &Harness, sessions: Vec<ActiveSessionReport>) -> ReconcileSnapshot {
        ReconcileSnapshot {
            worker_id: h.worker_id.clone(),
            reported_seq_id: 0,
            last_ack_seq_id: 0,
            active_sessions: sessions,
            implement_flow_sealed_briefs: Vec::new(),
            reported_at_ms: 1_732_000_000_000,
        }
    }

    #[tokio::test]
    async fn a_pending_command_is_returned_immediately_as_an_envelope_array() {
        let h = harness().await;
        let enqueued = h.enqueue(scan_baseline()).await;
        assert_eq!(
            enqueued.seq_id, 1,
            "the outbox assigns the dispatch sequence"
        );
        assert_eq!(enqueued.worker_id, h.worker_id);
        assert!(enqueued.cmd_id.starts_with(COMMAND_ID_PREFIX));

        let started = Instant::now();
        let (status, body) = poll(&h, 25).await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "a non-empty outbox must not wait for the ceiling: {:?}",
            started.elapsed()
        );
        assert_eq!(
            body,
            serde_json::to_value(vec![enqueued]).expect("serialize the envelope"),
            "the body is the Vec<HubCommandEnvelope> the Worker acks by cmd_id"
        );
    }

    /// P0-5: a directive the poll already handed out is *in flight*, not pending.
    ///
    /// Re-delivering it is what made a real `Daemon::run` start the same read-only snapshot
    /// worktree twice and crash: the Worker is free to ignore a known `cmd_id`, but it must not be
    /// asked to decide that on every poll.
    #[tokio::test]
    async fn an_in_flight_command_is_not_redelivered_by_a_later_poll() {
        let h = harness().await;
        let ticket = h.enqueue(dispatch_ticket("brief-1", "T1")).await;

        let (status, body) = poll(&h, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(commands(body), vec![ticket]);

        let (status, body) = poll(&h, 0).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "a dispatched, unacked command is not pending: {body:?}"
        );
    }

    /// The reconcile pair: `keep_waiting` leaves the command in flight, so the next poll suspends
    /// instead of replaying it; only an explicit `requeue_outbox_command` makes it pending again.
    #[tokio::test]
    async fn reconcile_keep_waiting_does_not_hand_the_command_back_to_the_poll() {
        let h = harness().await;
        let explore = h.enqueue(dispatch_explore("brief-1", 1)).await;
        assert_eq!(poll(&h, 0).await.0, StatusCode::OK);

        let (status, body) = post_reconcile(
            &h,
            &snapshot(&h, vec![stage2_session("brief-1", 1, "sess-explore")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(directive(body).keep_waiting_cmd_ids, vec![explore.cmd_id]);

        let started = Instant::now();
        let (status, body) = poll(&h, 1).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "the live session's command must not be re-dispatched: {body:?}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "the poll must wait for new work rather than answer at once, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn an_empty_outbox_wakes_the_suspended_poll_within_fifty_milliseconds() {
        let h = harness().await;
        let app = h.app.clone();
        let request = worker_request(&h, "GET", "/api/v1/worker/poll?timeout_s=25");
        let parked = tokio::spawn(async move { send(&app, request).await });

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !parked.is_finished(),
            "an empty outbox must suspend the poll instead of answering"
        );

        let enqueued_at = Instant::now();
        let enqueued = h.enqueue(dispatch_explore("brief-1", 1)).await;
        let (status, body) = parked.await.expect("the parked poll finishes");

        assert_eq!(status, StatusCode::OK);
        assert!(
            enqueued_at.elapsed() < Duration::from_millis(50),
            "Notify must wake the poll within 50 ms, took {:?}",
            enqueued_at.elapsed()
        );
        assert_eq!(commands(body), vec![enqueued]);
    }

    /// A panic while the wake registry's mutex is held poisons it. The long poll must keep working:
    /// a poisoned registry is a lost `Notify` (one wasted `SELECT`), not a dead endpoint.
    #[tokio::test]
    async fn a_poisoned_wake_registry_does_not_break_the_long_poll() {
        let h = harness().await;
        let gateway = Arc::clone(&h.state.gateway);
        let poisoned = std::thread::spawn(move || {
            let _held = gateway
                .wakes
                .waiting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            panic!("poison the wake registry");
        })
        .join();
        assert!(poisoned.is_err(), "the helper thread must poison the lock");

        let enqueued = h.enqueue(scan_baseline()).await;
        let (status, body) = poll(&h, 0).await;
        assert_eq!(status, StatusCode::OK, "the poll still answers: {body:?}");
        assert_eq!(commands(body), vec![enqueued]);
    }

    #[tokio::test]
    async fn an_empty_outbox_answers_204_once_the_ceiling_is_reached() {
        let h = harness().await;

        let started = Instant::now();
        let (status, body) = poll(&h, 1).await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null, "204 carries no body");
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "the poll must hold for the requested second, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_poll_ceiling_is_25_seconds_and_cannot_be_extended() {
        assert_eq!(LONG_POLL_CEILING_SECS, 25);
        assert_eq!(clamp_timeout_secs(None), 25);
        assert_eq!(clamp_timeout_secs(Some(25)), 25);
        assert_eq!(
            clamp_timeout_secs(Some(600)),
            25,
            "a proxy-safe ceiling is not negotiable"
        );
        assert_eq!(clamp_timeout_secs(Some(0)), 0, "0 polls without suspending");
        assert_eq!(clamp_timeout_secs(Some(3)), 3);
    }

    #[tokio::test]
    async fn overlapping_batches_apply_each_event_exactly_once() {
        let h = harness().await;

        let (status, body) = post_events(&h, &batch(&h, &[], &[1, 2, 3])).await;
        assert_eq!(status, StatusCode::OK);
        let first = accepted(body);
        assert_eq!(first.worker_id, h.worker_id);
        assert_eq!(
            first.applied_seq_ids,
            vec![1, 2, 3],
            "applied in ascending seq order"
        );
        assert!(first.ignored_seq_ids.is_empty());
        assert_eq!(first.last_accepted_seq_id, 3);

        // The retry re-sends 2 and 3 — the classic lost-ack replay — and adds 4.
        let (status, body) = post_events(&h, &batch(&h, &[], &[2, 3, 4])).await;
        assert_eq!(status, StatusCode::OK);
        let second = accepted(body);
        assert_eq!(
            second.applied_seq_ids,
            vec![4],
            "only the unseen event applies"
        );
        assert_eq!(
            second.ignored_seq_ids,
            vec![2, 3],
            "duplicates are dropped silently"
        );
        assert_eq!(second.last_accepted_seq_id, 4);

        let mut applied = first.applied_seq_ids;
        applied.extend(second.applied_seq_ids);
        assert_eq!(applied, vec![1, 2, 3, 4], "each event applied exactly once");
    }

    #[tokio::test]
    async fn acknowledging_a_command_retires_it_in_the_same_batch_as_its_events() {
        let h = harness().await;
        let first = h.enqueue(scan_baseline()).await;
        let second = h.enqueue(scan_baseline()).await;
        assert_eq!((first.seq_id, second.seq_id), (1, 2));

        let (status, body) = poll(&h, 25).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(commands(body), vec![first.clone(), second.clone()]);

        let (status, body) =
            post_events(&h, &batch(&h, std::slice::from_ref(&first.cmd_id), &[1])).await;
        assert_eq!(status, StatusCode::OK);
        let retired = accepted(body);
        assert_eq!(retired.acked_cmd_ids, vec![first.cmd_id.clone()]);
        assert_eq!(retired.last_accepted_seq_id, 1);

        // `second` is still in flight: retiring `first` does not make it pending again, so the
        // poll has nothing to hand out and suspends until its (zero-length) ceiling.
        let (status, body) = poll(&h, 0).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "only an undispatched command is deliverable: {body:?}"
        );

        let (status, _) =
            post_events(&h, &batch(&h, std::slice::from_ref(&second.cmd_id), &[])).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = poll(&h, 0).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "the outbox is empty once both are acked"
        );

        // Re-acking an unknown or already-retired command is idempotent, not an error.
        let (status, body) =
            post_events(&h, &batch(&h, std::slice::from_ref(&second.cmd_id), &[])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(accepted(body).acked_cmd_ids, vec![second.cmd_id]);
    }

    #[tokio::test]
    async fn each_worker_polls_only_its_own_outbox() {
        let h = harness().await;
        let (other_worker_id, other_token) = h.register_worker("work-wsl-02").await;
        h.enqueue(scan_baseline()).await;

        let request = Request::builder()
            .method("GET")
            .uri("/api/v1/worker/poll?timeout_s=0")
            .header(header::AUTHORIZATION, format!("Bearer {other_token}"))
            .body(Body::empty())
            .expect("request");
        let (status, body) = send(&h.app, request).await;

        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "another worker's outbox is invisible"
        );
        assert_eq!(body, Value::Null);
        assert_ne!(other_worker_id, h.worker_id);
    }

    #[tokio::test]
    async fn a_batch_claiming_another_worker_is_rejected() {
        let h = harness().await;
        let mut foreign_batch = batch(&h, &[], &[1]);
        foreign_batch.worker_id = "worker_someone_else".to_string();

        let (status, body) = post_events(&h, &foreign_batch).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "worker_id_mismatch");

        let mut foreign_snapshot = snapshot(&h, vec![]);
        foreign_snapshot.worker_id = "worker_someone_else".to_string();
        let (status, body) = post_reconcile(&h, &foreign_snapshot).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "worker_id_mismatch");
    }

    #[tokio::test]
    async fn an_event_claiming_another_worker_is_rejected() {
        let h = harness().await;
        let mut smuggled = batch(&h, &[], &[1]);
        smuggled.events[0].worker_id = "worker_someone_else".to_string();

        let (status, body) = post_events(&h, &smuggled).await;

        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "(worker_id, seq_id) is the deduplication identity, so a foreign worker_id cannot be \
             folded into this worker's sequence"
        );
        assert_eq!(body["error"], "worker_id_mismatch");
    }

    #[tokio::test]
    async fn reconcile_keeps_waiting_when_the_in_flight_session_is_alive() {
        let h = harness().await;
        let explore = h.enqueue(dispatch_explore("brief-1", 1)).await;
        let (status, _) = poll(&h, 25).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the dispatch made the command in flight"
        );

        let (status, body) = post_reconcile(
            &h,
            &snapshot(&h, vec![stage2_session("brief-1", 1, "sess-explore")]),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let decided = directive(body);
        assert_eq!(decided.worker_id, h.worker_id);
        assert_eq!(decided.keep_waiting_cmd_ids, vec![explore.cmd_id]);
        assert!(
            decided.reenqueue_commands.is_empty(),
            "a live session must not be re-dispatched"
        );
        assert!(decided.abort_session_ids.is_empty());
    }

    #[tokio::test]
    async fn reconcile_requeues_an_in_flight_command_the_worker_lost() {
        let h = harness().await;
        let explore = h.enqueue(dispatch_explore("brief-1", 1)).await;
        let (status, _) = poll(&h, 25).await;
        assert_eq!(status, StatusCode::OK);

        // The Worker restarted: it reports no sessions at all.
        let (status, body) = post_reconcile(&h, &snapshot(&h, vec![])).await;
        assert_eq!(status, StatusCode::OK);
        let decided = directive(body);
        assert_eq!(decided.reenqueue_commands, vec![explore.clone()]);
        assert!(decided.keep_waiting_cmd_ids.is_empty());
        assert!(decided.abort_session_ids.is_empty());

        // A second reconcile cannot re-requeue it twice: it is pending, not in flight.
        let (status, body) = post_reconcile(&h, &snapshot(&h, vec![])).await;
        assert_eq!(status, StatusCode::OK);
        assert!(directive(body).reenqueue_commands.is_empty());

        // The re-queued command is pending again and reaches the Worker on the next poll.
        let (status, body) = poll(&h, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(commands(body), vec![explore]);
    }

    #[tokio::test]
    async fn reconcile_aborts_superseded_and_abandoned_sessions_but_never_unmanaged_ones() {
        let h = harness().await;
        let explore = h.enqueue(dispatch_explore("brief-1", 2)).await;
        let ticket = h.enqueue(dispatch_ticket("brief-1", "T1")).await;
        let (status, _) = poll(&h, 25).await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = post_reconcile(
            &h,
            &snapshot(
                &h,
                vec![
                    stage2_session("brief-1", 1, "sess-round-1"),
                    implement_flow_session("brief-9", "sess-t9"),
                    stage2_session("brief-1", 2, "sess-round-2"),
                    implement_flow_session("brief-1", "sess-t1"),
                    unmanaged_session("sess-terminal"),
                ],
            ),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let decided = directive(body);
        assert_eq!(
            decided.abort_session_ids,
            vec!["sess-round-1".to_string(), "sess-t9".to_string()],
            "the superseded round and the abandoned ticket are orphans; the developer's own \
             terminal never is"
        );
        assert_eq!(
            decided.keep_waiting_cmd_ids,
            vec![explore.cmd_id, ticket.cmd_id]
        );
        assert!(decided.reenqueue_commands.is_empty());
    }

    /// The events route is the only production entry point into the workflow runtime.
    ///
    /// `ingest` owns delivery and idempotency; this pins the second half of `POST /worker/events` —
    /// that an event the Hub has just ingested is also *acted on*, so the Stage 3/4 machine is not
    /// reachable only from tests. Telemetry is the cheapest observable: the runtime re-publishes it,
    /// and the console sees it as a frame on `GET /api/v1/events/stream`.
    #[tokio::test]
    async fn ingested_events_reach_the_workflow_runtime() {
        let h = harness().await;
        let mut stream = h.open_event_stream().await.into_body();

        let (status, body) = post_events(&h, &batch(&h, &[], &[1])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(accepted(body).applied_seq_ids, vec![1]);

        let (name, frame) = next_frame(&mut stream).await;
        assert_eq!(name, "agent_telemetry");
        assert_eq!(frame["data"]["heartbeat"]["session_id"], "sess-agent");
        assert_eq!(frame["data"]["heartbeat"]["managed"], true);
    }

    /// A re-delivered batch is not replayed into the runtime either.
    #[tokio::test]
    async fn a_duplicate_event_batch_does_not_reach_the_runtime_twice() {
        let h = harness().await;
        let mut stream = h.open_event_stream().await.into_body();

        let first = batch(&h, &[], &[1, 2]);
        let (status, body) = post_events(&h, &first).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = post_events(&h, &first).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(accepted(body).applied_seq_ids.is_empty());

        for _ in 0..2 {
            let (name, _frame) = next_frame(&mut stream).await;
            assert_eq!(name, "agent_telemetry");
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(150), next_frame(&mut stream))
                .await
                .is_err(),
            "the retried batch published nothing"
        );
    }

    /// The next SSE frame's event name and JSON payload, skipping keep-alive comments.
    async fn next_frame(stream: &mut axum::body::Body) -> (String, Value) {
        use http_body_util::BodyExt;

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "no SSE frame arrived before the deadline"
            );
            let frame = tokio::time::timeout(remaining, stream.frame())
                .await
                .expect("a frame arrives before the deadline");
            let Some(frame) = frame else {
                panic!("the event stream closed early");
            };
            let frame = frame.expect("body frame");
            let Ok(data) = frame.into_data() else {
                continue;
            };
            let text = String::from_utf8(data.to_vec()).expect("utf-8 SSE frame");
            let mut name = None;
            let mut payload = String::new();
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("event: ") {
                    name = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("data: ") {
                    payload.push_str(rest);
                }
            }
            if let Some(name) = name {
                let body: Value =
                    serde_json::from_str(&payload).expect("an SSE data field is JSON");
                return (name, body);
            }
        }
    }

    #[test]
    fn a_legacy_outbox_row_without_a_sequence_answers_the_zero_sequence() {
        let row = OutboxCommandRow {
            cmd_id: "cmd_legacy".to_string(),
            worker_id: "worker_1".to_string(),
            project_id: None,
            seq_id: None,
            payload_json: serde_json::to_string(&scan_baseline()).expect("payload"),
            created_at_ms: 1_732_000_000_000,
            dispatched_at_ms: None,
            acked_at_ms: None,
        };

        let envelope = envelope_from_row(&row).expect("a legacy row still renders an envelope");
        assert_eq!(envelope.seq_id, 0, "an absent sequence is reported as 0");
        assert_eq!(envelope.cmd_id, "cmd_legacy");
        assert_eq!(envelope.command, scan_baseline());
    }

    #[test]
    fn a_directive_is_bound_to_the_session_that_serves_it() {
        assert_eq!(
            session_binding(&dispatch_explore("brief-1", 3)),
            SessionBinding::Stage2 {
                brief_id: "brief-1".to_string(),
                proposal_round: 3,
            }
        );
        assert_eq!(
            session_binding(&dispatch_ticket("brief-1", "T1")),
            SessionBinding::ImplementFlow {
                brief_id: "brief-1".to_string()
            }
        );
        assert_eq!(
            session_binding(&HubCommand::PrepareImplementFlowBranch(
                panel_protocol::wire::PrepareImplementFlowBranchCommand {
                    project_id: "project-1".to_string(),
                    brief_id: "brief-1".to_string(),
                    integration_branch: "panel/brief-1/integration".to_string(),
                    target_branch: "main".to_string(),
                    execution_plan: panel_protocol::domain::TicketDAGDraft {
                        brief_id: "brief-1".to_string(),
                        tickets: vec![],
                    },
                    resolution: None,
                    domain_doc_draft: None,
                    base_commit_sha: None,
                }
            )),
            SessionBinding::ImplementFlow {
                brief_id: "brief-1".to_string()
            }
        );
        assert_eq!(session_binding(&scan_baseline()), SessionBinding::None);
    }

    #[tokio::test]
    async fn reconcile_keeps_live_implement_flow_after_prepare_branch_and_opens_recovery_on_crash()
    {
        let h = harness().await;
        let prep = h
            .enqueue(HubCommand::PrepareImplementFlowBranch(
                panel_protocol::wire::PrepareImplementFlowBranchCommand {
                    project_id: "project-1".to_string(),
                    brief_id: "brief-1".to_string(),
                    integration_branch: "panel/brief-1/integration".to_string(),
                    target_branch: "main".to_string(),
                    execution_plan: panel_protocol::domain::TicketDAGDraft {
                        brief_id: "brief-1".to_string(),
                        tickets: vec![],
                    },
                    resolution: None,
                    domain_doc_draft: None,
                    base_commit_sha: None,
                },
            ))
            .await;
        let (status, _) = poll(&h, 25).await;
        assert_eq!(status, StatusCode::OK);

        // Reconnect while Stage 3 ImplementFlow session is alive -> never aborts it.
        let (status, body) = post_reconcile(
            &h,
            &snapshot(&h, vec![implement_flow_session("brief-1", "sess-impl")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let decided = directive(body);
        assert!(decided.abort_session_ids.is_empty());
        assert_eq!(decided.keep_waiting_cmd_ids, vec![prep.cmd_id]);

        // Genuine Worker crash: active_sessions is empty -> does NOT silently auto-reenqueue Stage 3.
        let (status, body) = post_reconcile(&h, &snapshot(&h, vec![])).await;
        assert_eq!(status, StatusCode::OK);
        let crash_decided = directive(body);
        assert!(crash_decided.reenqueue_commands.is_empty());
    }
}
