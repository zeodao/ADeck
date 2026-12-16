//! Loopback-only IPC server for the `pi-panel-bridge` (L1) extension.
//!
//! The daemon never opens an inbound port (`GLOSSARY.md` §1), with exactly one exception: a
//! `127.0.0.1` HTTP server that the local bridge extensions talk to. Two properties make that
//! safe and useful:
//!
//! * **Loopback plus a shared secret.** The listener refuses any non-loopback bind address, and
//!   every request must carry the `X-Panel-Ipc-Token` header holding the value of the `0600`
//!   `~/.panel/ipc.token` file the daemon writes at startup. A browser CSRF request or another
//!   local user gets `401 Unauthorized`.
//! * **In-turn validation.** `POST /ipc/v1/stage2/submit-explore` and `…/submit-compare` run the
//!   `panel-protocol` structural validators ([`panel_protocol::ComparisonReport::validate`] and the
//!   `TicketDAGDraft` check inside it) **and** [`Sanitizer::scrub_and_validate`] before the answer
//!   is written: violations come back as `422 Unprocessable Entity` with structured
//!   [`ViolationEntry`] items, so the agent repairs its own submission inside the same turn
//!   (`GLOSSARY.md` §5 `InTurnValidation`). Success returns `200 OK` with the scrubbed artifact.
//!
//! The remaining endpoints are the local policy surface: `POST /ipc/v1/tier2/gate-check` enforces
//! the ticket's `owned_paths` boundary and the Tier 2 command policy, `POST /ipc/v1/human/ask`
//! forwards a structured question and waits for the Commander's `AttentionResolution`, and
//! `POST /ipc/v1/unmanaged/heartbeat` reports a manually started `pi` session. Each of the three
//! enqueues the matching **sanitized** `WorkerEvent` into [`hub_link`](crate::hub_link)'s durable
//! WAL queue through the [`OutboundEventSink`] seam.
//!
//! # The Tier 2 gate blocks in place
//!
//! A gated shell command is not refused: `gate-check` registers a process-unique `gate_id` waiter in the
//! decision inbox, emits `Tier2ApprovalRequested` carrying that id, and **suspends the response**
//! for up to [`DEFAULT_TIER2_GATE_TIMEOUT`]. The Commander's `DecisionReply` comes back addressed to
//! `gate_id`, so the live `tool_call` proceeds (or is blocked) in place and the session keeps its
//! context (`docs/adr/0013-tier2-approval-blocks-in-place-with-resume-fallback.md`). A timeout, or a
//! Worker restart, fails **closed**; an approval that arrives afterwards still runs once through the
//! [`Tier2Approvals`] one-shot ledger when the Hub resumes the ticket with it
//! (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
//!
//! # Discovery files
//!
//! `~/.panel/ipc.token` and `~/.panel/ipc.addr` are both written `0600`, atomically (a sibling
//! temporary file with the final mode, then `rename`), before the listener serves. The token is what
//! a bridge authenticates with; the address file is how an **unmanaged** `pi` — which has no
//! `PANEL_IPC_URL` in its environment — discovers the port this Worker actually bound.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{OriginalUri, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use panel_protocol::{
    ActiveSessionReport, AgentRunState, AttentionResolution, AttentionResolutionKind,
    DomainDocDraft, HeartbeatAcknowledged, HumanAskAnswer, HumanAskIdentity, HumanAskRequest,
    HumanDecisionRequestedEvent, IpcValidationErrorResponse, LocalIpcProtocol, LocalIpcRequest,
    LocalIpcResponse, SanitizedRepoFacts, Stage2CompareAccepted, Stage2CompareSubmitRequest,
    Stage2ExploreAccepted, Stage2ExploreSubmitRequest, Tier2Decision, Tier2GateDecision,
    UnmanagedHeartbeatRequest, UnmanagedInputBatch, UnmanagedNotificationRequestedEvent,
    UnmanagedNotifyAccepted, UnmanagedNotifyRequest, UnmanagedPollInputRequest, ViolationEntry,
    ViolationSource, WorkerEvent, WorkerEventEnvelope,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot, Notify};

pub use panel_protocol::IPC_TOKEN_HEADER;

use crate::active_subagents::{ActiveSubagentProbe, FileActiveSubagentProbe};
use crate::daemon::ProjectConfig;
use crate::hub_link::{HubLinkError, OutboundEventSink};
use crate::sanitizer::{Sanitizer, SanitizerError};
use crate::spec_materializer::validate_adr_filename;
use crate::unmanaged_supervisor::{
    resolve_unmanaged_target, PendingUnmanagedAsk, ResolvedUnmanagedTarget,
    UnmanagedHeartbeatUpdate, UnmanagedSessionLedger, DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS,
    DEFAULT_LONG_TOOL_THRESHOLD_SECS, EXTERNAL_PLACEHOLDER,
};
use crate::{now_unix_millis, panel_home_dir};

/// The file name of the IPC token inside `~/.panel`.
pub const IPC_TOKEN_FILE: &str = "ipc.token";

/// The file name of the bound loopback base URL inside `~/.panel`.
///
/// A managed session gets `PANEL_IPC_URL` from its environment, but a `pi` the operator started by
/// hand has no such variable: `~/.panel/ipc.addr` is how an unmanaged session discovers the port this
/// Worker actually bound (`docs/specs/production-hardening-and-fixes.md` P1-8). It carries no secret,
/// but it is written `0600` like the token so a local user cannot even fingerprint the daemon.
pub const IPC_ADDR_FILE: &str = "ipc.addr";

/// How many random bytes the IPC token carries (256 bits, hex-encoded on disk).
pub const IPC_TOKEN_BYTES: usize = 32;

/// The only address family the server may bind: loopback IPv4.
pub const LOOPBACK_ADDR: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The mode the token file is written with: owner read/write, nobody else anything.
pub const IPC_TOKEN_FILE_MODE: u32 = 0o600;

/// The mode the `~/.panel` directory is created with.
pub const PANEL_DIR_MODE: u32 = 0o700;

/// How long `POST /ipc/v1/human/ask` waits for the Commander before it gives up.
pub const DEFAULT_HUMAN_ASK_TIMEOUT: Duration = Duration::from_secs(600);

/// The largest `SanitizedRepoFacts` payload Stage 2.1 may submit (24 KB, per `GLOSSARY.md` §3).
pub const MAX_SANITIZED_FACTS_BYTES: usize = 24 * 1024;

/// How many accepted Stage 2 artifacts the runner-subscriber channel buffers.
pub const ACCEPTED_ARTIFACT_CHANNEL_CAPACITY: usize = 32;

/// How many `human/ask` registrations the ask-id channel buffers.
pub const HUMAN_ASK_CHANNEL_CAPACITY: usize = 32;

/// How many unmanaged sessions the heartbeat ledger tracks before it starts evicting.
pub const MAX_TRACKED_HEARTBEAT_SESSIONS: usize = 1024;

/// How long a heartbeat session stays in the ledger after its last report.
pub const HEARTBEAT_SESSION_TTL: Duration = Duration::from_secs(3600);

/// Tools that write to the working tree, and therefore must stay inside `owned_paths`.
pub const WRITE_TOOLS: &[&str] = &[
    "edit",
    "write",
    "create",
    "multiedit",
    "apply_patch",
    "insert",
];

/// Tools whose `target` is a shell command line.
///
/// `powershell` belongs here for the same reason `bash` does: it runs arbitrary commands, so its
/// target is graded by the Tier 2 patterns rather than by the `owned_paths` boundary.
pub const SHELL_TOOLS: &[&str] = &["bash", "shell", "exec", "run_command", "powershell"];

/// The `ticket_id` used when a session is not ticket-scoped.
pub const UNBOUND_TICKET: &str = "unbound";

/// The `resolved_by` recorded when the Worker itself closed an unanswered ask.
pub const WORKER_RESOLVER: &str = "panel-worker";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why the IPC server could not start.
#[derive(Debug, thiserror::Error)]
pub enum LocalIpcError {
    /// The configured bind address is not loopback, so it would expose the daemon to the network.
    #[error("local_ipc refuses to bind {0}: only a loopback address is allowed")]
    NonLoopbackBind(SocketAddr),
    /// The token file or the panel directory could not be prepared.
    #[error("ipc token file {path} is unusable: {source}")]
    TokenFile {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The OS randomness source failed, so no strong token can be generated.
    #[error("ipc token could not be generated: {0}")]
    Random(String),
    /// The listener could not bind.
    #[error("local_ipc could not listen on {addr}: {source}")]
    Bind {
        /// The address that failed.
        addr: SocketAddr,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// The `401`/`503` body: the IPC request never reached a handler.
///
/// Kept separate from [`IpcValidationErrorResponse`] because these are not the submitting agent's
/// fault — there is no field to repair, so the bridge must fix its token or retry later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcErrorBody {
    /// The HTTP status, restated so a payload-only log still records it.
    pub status: u16,
    /// Stable machine-readable reason.
    pub code: IpcErrorCode,
    /// What the client should do.
    pub message: String,
}

/// Why an IPC request was refused before validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcErrorCode {
    /// The `X-Panel-Ipc-Token` header was absent.
    MissingIpcToken,
    /// The `X-Panel-Ipc-Token` header did not match `~/.panel/ipc.token`.
    InvalidIpcToken,
    /// The outbound WAL queue refused the event.
    OutboundQueueUnavailable,
    /// No `explore_compare_runner` is waiting, so an accepted Stage 2 artifact would be lost.
    NoArtifactSubscriber,
}

// ---------------------------------------------------------------------------
// Token file
// ---------------------------------------------------------------------------

/// Generates a fresh 256-bit IPC token, hex-encoded.
pub fn generate_token() -> Result<String, LocalIpcError> {
    let mut bytes = [0u8; IPC_TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|error| LocalIpcError::Random(error.to_string()))?;
    let mut token = String::with_capacity(IPC_TOKEN_BYTES * 2);
    for byte in bytes {
        token.push_str(&format!("{byte:02x}"));
    }
    Ok(token)
}

/// Writes `token` to `path` with [`IPC_TOKEN_FILE_MODE`], creating `~/.panel` at
/// [`PANEL_DIR_MODE`] when needed.
///
/// The mode is applied to the open file *and* re-applied afterwards, so a pre-existing token file
/// with a wider mode is tightened rather than trusted.
pub fn write_token_file(path: &Path, token: &str) -> Result<(), LocalIpcError> {
    write_private_file(path, token)
}

/// Writes the discovered IPC coordinates to `path` (`~/.panel/ipc.addr`) with [`IPC_TOKEN_FILE_MODE`].
pub fn write_ipc_addr_file(path: &Path, base_url: &str) -> Result<(), LocalIpcError> {
    write_private_file(path, base_url)
}

/// Reads `~/.panel/ipc.addr` back, trimming the trailing newline a human may have added.
pub fn read_ipc_addr_file(path: &Path) -> Result<String, LocalIpcError> {
    let base_url = std::fs::read_to_string(path).map_err(|source| LocalIpcError::TokenFile {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(base_url.trim().to_string())
}

/// Writes `contents` to `path` with [`IPC_TOKEN_FILE_MODE`], creating `~/.panel` at
/// [`PANEL_DIR_MODE`] when needed.
///
/// The bytes go to a sibling temporary file that is created with the final mode and then **renamed**
/// over `path`. `rename` is atomic within one directory, so:
///
/// * a reader never sees a truncated or empty file (a bridge that reads the token mid-restart would
///   otherwise race the truncate);
/// * a pre-existing file with a wider mode is *replaced* rather than reopened, so the secret is never
///   live in a world-readable file even for the instant between `open` and `chmod`;
/// * the mode is applied before the secret is written, not after.
fn write_private_file(path: &Path, contents: &str) -> Result<(), LocalIpcError> {
    let file_error = |source: std::io::Error| LocalIpcError::TokenFile {
        path: path.to_path_buf(),
        source,
    };

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(file_error)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(PANEL_DIR_MODE))
                .map_err(file_error)?;
        }
    }

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "panel-ipc".to_string());
    let temporary = path.with_file_name(format!(".{file_name}.tmp-{}", std::process::id()));

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(IPC_TOKEN_FILE_MODE)
        .open(&temporary)
        .map_err(file_error)?;
    file.write_all(contents.as_bytes()).map_err(file_error)?;
    file.flush().map_err(file_error)?;
    // `mode` is masked by the process umask, so the exact mode is asserted before the rename.
    std::fs::set_permissions(
        &temporary,
        std::fs::Permissions::from_mode(IPC_TOKEN_FILE_MODE),
    )
    .map_err(file_error)?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(|source| {
        let _ = std::fs::remove_file(&temporary);
        file_error(source)
    })?;
    Ok(())
}

/// Reads the IPC token back, trimming the trailing newline a human may have added.
pub fn read_token_file(path: &Path) -> Result<String, LocalIpcError> {
    let token = std::fs::read_to_string(path).map_err(|source| LocalIpcError::TokenFile {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(token.trim().to_string())
}

// ---------------------------------------------------------------------------
// Decision inbox: the /ipc/v1/human/ask rendezvous
// ---------------------------------------------------------------------------

/// Correlates `/ipc/v1/human/ask` requests with incoming `HubCommand::DecisionReply` answers.
#[derive(Debug)]
struct DecisionInbox {
    pending: Mutex<DecisionPending>,
    ask_events: broadcast::Sender<String>,
}

#[derive(Debug, Default)]
struct DecisionPending {
    next_ask_id: u64,
    waiters: std::collections::BTreeMap<String, Waiter>,
    client_asks: HashMap<(String, String), String>,
}

#[derive(Debug)]
struct Waiter {
    session_id: String,
    sender: oneshot::Sender<AttentionResolution>,
}

impl Default for DecisionInbox {
    fn default() -> Self {
        Self {
            pending: Mutex::new(DecisionPending::default()),
            ask_events: broadcast::channel(HUMAN_ASK_CHANNEL_CAPACITY).0,
        }
    }
}

impl DecisionInbox {
    /// Registers a new ask or re-attaches a fresh waiter onto an existing `ask_id` when
    /// `client_ask_id` matches an open waiter or a persisted `restored_ask_id` across restarts.
    /// Returns `(ask_id, receiver, is_new)`.
    fn register_or_reattach(
        &self,
        session_id: &str,
        client_ask_id: Option<&str>,
        restored_ask_id: Option<&str>,
    ) -> (String, oneshot::Receiver<AttentionResolution>, bool) {
        let (sender, receiver) = oneshot::channel();
        let (ask_id, is_new) = {
            let mut pending = self.lock();
            if let Some(cid) = client_ask_id {
                let key = (session_id.to_string(), cid.to_string());
                if let Some(existing_ask_id) = pending.client_asks.get(&key).cloned() {
                    pending.waiters.insert(
                        existing_ask_id.clone(),
                        Waiter {
                            session_id: session_id.to_string(),
                            sender,
                        },
                    );
                    return (existing_ask_id, receiver, false);
                }
                if let Some(restored_id) = restored_ask_id {
                    pending.client_asks.insert(key, restored_id.to_string());
                    pending.waiters.insert(
                        restored_id.to_string(),
                        Waiter {
                            session_id: session_id.to_string(),
                            sender,
                        },
                    );
                    return (restored_id.to_string(), receiver, false);
                }
            }

            pending.next_ask_id += 1;
            let ask_id = format!("ask-{:06}", pending.next_ask_id);
            if let Some(cid) = client_ask_id {
                pending
                    .client_asks
                    .insert((session_id.to_string(), cid.to_string()), ask_id.clone());
            }
            pending.waiters.insert(
                ask_id.clone(),
                Waiter {
                    session_id: session_id.to_string(),
                    sender,
                },
            );
            (ask_id, true)
        };
        if is_new {
            let _ = self.ask_events.send(ask_id.clone());
        }
        (ask_id, receiver, is_new)
    }

    fn resolve(
        &self,
        identity: Option<&HumanAskIdentity>,
        resolution: AttentionResolution,
    ) -> bool {
        let Some(identity) = identity else {
            return false;
        };
        let waiter = {
            let mut pending = self.lock();
            let ask_id = match &identity.ask_id {
                Some(ask_id) => pending
                    .waiters
                    .get(ask_id)
                    .is_some_and(|waiter| waiter.session_id == identity.session_id)
                    .then(|| ask_id.clone()),
                None => pending
                    .waiters
                    .iter()
                    .find(|(_, waiter)| waiter.session_id == identity.session_id)
                    .map(|(ask_id, _)| ask_id.clone()),
            };
            if let Some(ref resolved_id) = ask_id {
                pending.client_asks.retain(|_, v| v != resolved_id);
            }
            ask_id.and_then(|ask_id| pending.waiters.remove(&ask_id))
        };
        match waiter {
            Some(waiter) => waiter.sender.send(resolution).is_ok(),
            None => false,
        }
    }

    fn forget(&self, ask_id: &str) {
        let mut pending = self.lock();
        pending.waiters.remove(ask_id);
        pending.client_asks.retain(|_, v| v != ask_id);
    }

    fn waiting_asks(&self) -> usize {
        self.lock().waiters.len()
    }

    fn has_open_ask(&self, session_id: &str) -> bool {
        self.lock()
            .waiters
            .values()
            .any(|waiter| waiter.session_id == session_id && !waiter.sender.is_closed())
    }

    fn cancel_session_asks(&self, session_id: &str) -> usize {
        let mut pending = self.lock();
        let matching: Vec<String> = pending
            .waiters
            .iter()
            .filter(|(_, waiter)| waiter.session_id == session_id)
            .map(|(ask_id, _)| ask_id.clone())
            .collect();
        let count = matching.len();
        for ask_id in matching {
            pending.waiters.remove(&ask_id);
        }
        pending.client_asks.retain(|(sid, _), _| sid != session_id);
        count
    }

    fn subscribe(&self) -> broadcast::Receiver<String> {
        self.ask_events.subscribe()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DecisionPending> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The per-session heartbeat ledger behind `POST /ipc/v1/unmanaged/heartbeat`.
///
/// Two jobs at once: reject a heartbeat whose `seq_id` does not advance, and keep the ledger
/// bounded so a long-lived daemon cannot accumulate one entry per session id forever. Entries
/// older than [`HEARTBEAT_SESSION_TTL`] are dropped first, then the oldest reports are evicted
/// until the ledger fits under [`MAX_TRACKED_HEARTBEAT_SESSIONS`].
///
/// The trade-off is deliberate: an evicted session loses its sequence history, so a stall it
/// already reported is accepted again — bounded memory matters more than remembering a session
/// that has been silent for an hour.
#[derive(Debug, Default)]
struct HeartbeatLedger {
    last_seen: HashMap<String, HeartbeatMark>,
}

#[derive(Debug, Clone, Copy)]
struct HeartbeatMark {
    seq_id: u64,
    reported_at_ms: i64,
}

impl HeartbeatLedger {
    /// Records a heartbeat, or reports the `seq_id` already recorded for the session.
    fn record(&mut self, session_id: &str, seq_id: u64, reported_at_ms: i64) -> Result<(), u64> {
        if let Some(mark) = self.last_seen.get(session_id) {
            if seq_id <= mark.seq_id {
                return Err(mark.seq_id);
            }
        }
        self.last_seen.insert(
            session_id.to_string(),
            HeartbeatMark {
                seq_id,
                reported_at_ms,
            },
        );
        self.prune(reported_at_ms);
        Ok(())
    }

    /// Drops stale sessions, then the oldest ones, until the ledger is back under its cap.
    fn prune(&mut self, now_ms: i64) {
        if self.last_seen.len() <= MAX_TRACKED_HEARTBEAT_SESSIONS {
            return;
        }
        let ttl_ms = HEARTBEAT_SESSION_TTL.as_millis().min(i64::MAX as u128) as i64;
        self.last_seen
            .retain(|_, mark| now_ms.saturating_sub(mark.reported_at_ms) < ttl_ms);
        while self.last_seen.len() > MAX_TRACKED_HEARTBEAT_SESSIONS {
            let oldest = self
                .last_seen
                .iter()
                .min_by_key(|(_, mark)| mark.reported_at_ms)
                .map(|(session_id, _)| session_id.clone());
            match oldest {
                Some(session_id) => {
                    self.last_seen.remove(&session_id);
                }
                None => break,
            }
        }
    }

    fn tracked(&self) -> usize {
        self.last_seen.len()
    }
}

/// A scrubbed Stage 2 artifact that passed every gate, published to the waiting runner.
///
/// The payloads sit behind an `Arc` because the channel clones the artifact once per subscriber,
/// and an accepted artifact is large enough that a copy per subscriber would be wasteful.
#[derive(Debug, Clone, PartialEq)]
pub enum AcceptedStage2Artifact {
    /// Stage 2.1 exploration output.
    Explore {
        /// The scrubbed response returned to the submitting session.
        accepted: Arc<Stage2ExploreAccepted>,
        /// Optional scrubbed `/grill-with-docs` domain doc updates forwarded to the event.
        domain_doc_draft: Option<DomainDocDraft>,
    },
    /// Stage 2.3 comparison output.
    Compare(Arc<Stage2CompareAccepted>),
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// An injectable [`ActiveSubagentProbe`] for [`LocalIpcConfig`], boxed so the config keeps its
/// derived `Debug` despite the trait object.
#[derive(Clone)]
pub struct ActiveSubagentProbeSlot(Arc<dyn ActiveSubagentProbe>);

impl std::fmt::Debug for ActiveSubagentProbeSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActiveSubagentProbe(...)")
    }
}

impl ActiveSubagentProbeSlot {
    /// Wraps a probe implementation.
    pub fn new(probe: Arc<dyn ActiveSubagentProbe>) -> Self {
        Self(probe)
    }

    /// The wrapped probe.
    pub fn probe(&self) -> &Arc<dyn ActiveSubagentProbe> {
        &self.0
    }
}

/// Everything the IPC server needs: where to listen, where the token lives, and the policy.
#[derive(Debug, Clone)]
pub struct LocalIpcConfig {
    /// The loopback address to bind; `127.0.0.1:0` picks an ephemeral port.
    pub bind_addr: SocketAddr,
    /// Where the `0600` IPC token is written.
    pub token_path: PathBuf,
    /// Where the `0600` bound base URL is written, for unmanaged `pi` discovery.
    pub addr_path: PathBuf,
    /// The default fallback outbound sanitizer applied when a session has no registered sanitizer.
    pub sanitizer: Sanitizer,
    /// Optional timeout for `/ipc/v1/human/ask`. `None` (default) holds the ask open indefinitely
    /// until answered or explicitly cancelled (`ADR-0017`).
    pub human_ask_timeout: Option<Duration>,
    /// Worker identifier used to derive `anon:<worker_id>`.
    pub worker_id: String,
    /// Real OS `$HOME` for `<HOME>`/`<EXTERNAL>` unmanaged cwd scrubbing.
    pub home_dir: PathBuf,
    /// Bound projects for worktree-aware unmanaged routing.
    pub projects: Vec<ProjectConfig>,
    /// Optional global `worktrees_dir`.
    pub worktrees_dir: Option<PathBuf>,
    /// Minimum turn duration (seconds) before `Running -> Idle` emits an inbox notice.
    pub idle_notify_min_turn_secs: u64,
    /// Single-tool elapsed duration (seconds) before emitting `UnmanagedLongToolDetected`.
    pub long_tool_threshold_secs: u64,
    /// Optional durable ledger path (`~/.panel/unmanaged-sessions.json`).
    pub unmanaged_ledger_path: Option<PathBuf>,
    /// Injectable active-subagent probe for the unmanaged idle-heartbeat gate.
    ///
    /// `None` (default) uses [`FileActiveSubagentProbe::from_env`], which reads pi-subagents'
    /// lifecycle artifacts from disk; tests and alternative hosts inject their own probe via
    /// [`Self::with_active_subagents`].
    pub active_subagents: Option<ActiveSubagentProbeSlot>,
}

impl LocalIpcConfig {
    /// A config on `127.0.0.1:0` with unbounded `/ipc/v1/human/ask` waiting (`None`).
    pub fn new(
        token_path: impl Into<PathBuf>,
        repo_root: impl Into<PathBuf>,
        home_dir: impl Into<PathBuf>,
    ) -> Self {
        let token_path = token_path.into();
        let home_dir = home_dir.into();
        // `ipc.addr` sits beside `ipc.token`, so an unmanaged `pi` finds both from `~/.panel`.
        let addr_path = token_path
            .parent()
            .map(|parent| parent.join(IPC_ADDR_FILE))
            .unwrap_or_else(|| PathBuf::from(IPC_ADDR_FILE));
        let unmanaged_ledger_path = token_path
            .parent()
            .map(|parent| parent.join("unmanaged-sessions.json"));
        Self {
            bind_addr: SocketAddr::from((LOOPBACK_ADDR, 0)),
            token_path,
            addr_path,
            sanitizer: Sanitizer::new(
                crate::sanitizer::SanitizerConfig::new(repo_root, home_dir.clone())
                    .with_enabled(true),
            ),
            human_ask_timeout: None,
            worker_id: "worker-local".to_string(),
            home_dir,
            projects: Vec::new(),
            worktrees_dir: None,
            idle_notify_min_turn_secs: DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS,
            long_tool_threshold_secs: DEFAULT_LONG_TOOL_THRESHOLD_SECS,
            unmanaged_ledger_path,
            active_subagents: None,
        }
    }

    /// A config whose token lives at `~/.panel/ipc.token`; `None` when the process has no `HOME`.
    pub fn with_default_token_path(
        repo_root: impl Into<PathBuf>,
        home_dir: impl Into<PathBuf>,
    ) -> Option<Self> {
        Self::with_default_token_path_in(panel_home_dir(), repo_root, home_dir)
    }

    /// [`Self::with_default_token_path`] against an explicit panel directory, so both the "has a
    /// `HOME`" and the "`HOME`-less process" branches are testable.
    pub fn with_default_token_path_in(
        panel_dir: Option<PathBuf>,
        repo_root: impl Into<PathBuf>,
        home_dir: impl Into<PathBuf>,
    ) -> Option<Self> {
        let token_path = panel_dir?.join(IPC_TOKEN_FILE);
        Some(Self::new(token_path, repo_root, home_dir))
    }

    /// Overrides the listen address; a non-loopback address is rejected at startup.
    pub fn with_bind_addr(mut self, bind_addr: impl Into<SocketAddr>) -> Self {
        self.bind_addr = bind_addr.into();
        self
    }

    /// Replaces the sanitizer every submitted artifact is scrubbed and validated with.
    pub fn with_sanitizer(mut self, sanitizer: Sanitizer) -> Self {
        self.sanitizer = sanitizer;
        self
    }

    /// Overrides how long a human `ask` waits for the Commander.
    pub fn with_human_ask_timeout(mut self, human_ask_timeout: Duration) -> Self {
        self.human_ask_timeout = Some(human_ask_timeout);
        self
    }

    /// Overrides the `/ipc/v1/human/ask` timeout (`None` = unbounded wait).
    pub fn with_human_ask_timeout_opt(mut self, human_ask_timeout: Option<Duration>) -> Self {
        self.human_ask_timeout = human_ask_timeout;
        self
    }

    /// Overrides where the discovered base URL is written.
    pub fn with_addr_path(mut self, addr_path: impl Into<PathBuf>) -> Self {
        self.addr_path = addr_path.into();
        self
    }

    /// Configures unmanaged session routing, thresholds, and durable ledger path.
    #[allow(clippy::too_many_arguments)]
    pub fn with_unmanaged_supervision(
        mut self,
        worker_id: impl Into<String>,
        home_dir: impl Into<PathBuf>,
        projects: Vec<ProjectConfig>,
        worktrees_dir: Option<PathBuf>,
        idle_notify_min_turn_secs: u64,
        long_tool_threshold_secs: u64,
        unmanaged_ledger_path: Option<PathBuf>,
    ) -> Self {
        self.worker_id = worker_id.into();
        self.home_dir = home_dir.into();
        self.projects = projects;
        self.worktrees_dir = worktrees_dir;
        self.idle_notify_min_turn_secs = idle_notify_min_turn_secs;
        self.long_tool_threshold_secs = long_tool_threshold_secs;
        self.unmanaged_ledger_path = unmanaged_ledger_path;
        self
    }

    /// Replaces the active-subagent probe used by the unmanaged idle-heartbeat gate.
    pub fn with_active_subagents(mut self, probe: impl ActiveSubagentProbe + 'static) -> Self {
        self.active_subagents = Some(ActiveSubagentProbeSlot(Arc::new(probe)));
        self
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// The state every handler shares.
#[derive(Clone)]
struct IpcState {
    token: Arc<String>,
    sanitizer: Sanitizer,
    outbound: Arc<dyn OutboundEventSink>,
    decisions: Arc<DecisionInbox>,
    accepted: broadcast::Sender<AcceptedStage2Artifact>,
    heartbeats: Arc<Mutex<HeartbeatLedger>>,
    session_briefs: Arc<Mutex<HashMap<String, String>>>,
    session_sanitizers: Arc<Mutex<HashMap<String, Sanitizer>>>,
    human_ask_timeout: Option<Duration>,
    worker_id: String,
    home_dir: PathBuf,
    projects: Arc<Mutex<Vec<ProjectConfig>>>,
    worktrees_dir: Option<PathBuf>,
    idle_notify_min_turn_secs: u64,
    long_tool_threshold_secs: u64,
    unmanaged_ledger: Arc<Mutex<UnmanagedSessionLedger>>,
    unmanaged_input_queues: Arc<UnmanagedInputQueues>,
    next_notification_id: Arc<AtomicU64>,
    active_subagents: Arc<dyn ActiveSubagentProbe>,
}

/// Per-session FIFO input queue + wakeup notifier for unmanaged `pi` remote replies.
#[derive(Default)]
struct UnmanagedInputQueues {
    inner: Mutex<HashMap<String, UnmanagedInputEntry>>,
}

struct UnmanagedInputEntry {
    messages: VecDeque<String>,
    notify: Arc<Notify>,
}

impl UnmanagedInputQueues {
    fn entry_notify(&self, session_id: &str) -> Arc<Notify> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard
            .entry(session_id.to_string())
            .or_insert_with(|| UnmanagedInputEntry {
                messages: VecDeque::new(),
                notify: Arc::new(Notify::new()),
            });
        Arc::clone(&entry.notify)
    }

    fn push(&self, session_id: &str, message: String) {
        let notify = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry =
                guard
                    .entry(session_id.to_string())
                    .or_insert_with(|| UnmanagedInputEntry {
                        messages: VecDeque::new(),
                        notify: Arc::new(Notify::new()),
                    });
            entry.messages.push_back(message);
            Arc::clone(&entry.notify)
        };
        notify.notify_waiters();
    }

    fn drain(&self, session_id: &str) -> Vec<String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.get_mut(session_id) else {
            return Vec::new();
        };
        entry.messages.drain(..).collect()
    }

    fn purge(&self, session_id: &str) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
        if let Some(entry) = removed {
            entry.notify.notify_waiters();
        }
    }
}

impl IpcState {
    fn sanitizer_for_session(&self, session_id: &str) -> Sanitizer {
        self.session_sanitizers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| self.sanitizer.clone())
    }

    fn is_managed_session(&self, session_id: &str) -> bool {
        self.session_briefs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(session_id)
    }

    fn resolve_unmanaged(&self, cwd: Option<&str>) -> ResolvedUnmanagedTarget {
        let projects = self
            .projects
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut resolved = resolve_unmanaged_target(
            cwd,
            &projects,
            &self.worker_id,
            &self.home_dir,
            self.worktrees_dir.as_deref(),
        );
        if self.sanitizer.config().enabled {
            let cfg = resolved.sanitizer.config().clone().with_enabled(true);
            resolved.sanitizer = Sanitizer::new(cfg);
        }
        resolved
    }
}

/// A running IPC server: its address, its token, and its shutdown handle.
pub struct RunningLocalIpc {
    addr: SocketAddr,
    token: String,
    token_path: PathBuf,
    addr_path: PathBuf,
    decisions: Arc<DecisionInbox>,
    heartbeats: Arc<Mutex<HeartbeatLedger>>,
    session_briefs: Arc<Mutex<HashMap<String, String>>>,
    session_sanitizers: Arc<Mutex<HashMap<String, Sanitizer>>>,
    unmanaged_ledger: Arc<Mutex<UnmanagedSessionLedger>>,
    unmanaged_input_queues: Arc<UnmanagedInputQueues>,
    long_tool_threshold_secs: u64,
    accepted: broadcast::Sender<AcceptedStage2Artifact>,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for RunningLocalIpc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningLocalIpc")
            .field("addr", &self.addr)
            .field("token_path", &self.token_path)
            .finish_non_exhaustive()
    }
}

impl RunningLocalIpc {
    /// The socket the server is listening on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The token clients must send as `X-Panel-Ipc-Token`.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The file the token was written to.
    pub fn token_path(&self) -> &Path {
        &self.token_path
    }

    /// The file the bound base URL was written to (`~/.panel/ipc.addr`).
    pub fn addr_path(&self) -> &Path {
        &self.addr_path
    }

    /// The base URL a client posts to, e.g. `http://127.0.0.1:41234`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Delivers the Commander's resolution to the `/ipc/v1/human/ask` it names.
    ///
    /// The identity comes from the resolution itself ([`AttentionResolution::answer_to`]): the Hub
    /// echoed back what the card carried, so the answer lands on the ask that is actually waiting
    /// rather than on a session id the daemon guessed.
    ///
    /// Returns `false` when nothing is waiting on that identity (an ask that already timed out, or a
    /// resolution for a session this process is not running), so the caller can record that the
    /// decision arrived too late instead of assuming it was applied.
    pub fn resolve_human_ask(&self, resolution: AttentionResolution) -> bool {
        let identity = resolution.answer_to.clone();
        self.decisions.resolve(identity.as_ref(), resolution)
    }

    /// Registers a managed session's `brief_id` so `/ipc/v1/human/ask` stamps it on
    /// `HumanDecisionRequestedEvent` even when `ticket_id` is absent (`implement_flow_orchestrator`).
    pub fn register_session_brief(
        &self,
        session_id: impl Into<String>,
        brief_id: impl Into<String>,
    ) {
        self.session_briefs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.into(), brief_id.into());
    }

    /// Removes a session's `brief_id` registration when the session ends.
    pub fn unregister_session_brief(&self, session_id: &str) {
        self.session_briefs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    /// Registers a per-session [`Sanitizer`] bound to the session's project `repo_root`,
    /// `worktrees_dir`, and active worktree/snapshot path (`ADR-0016`).
    pub fn register_session_sanitizer(&self, session_id: impl Into<String>, sanitizer: Sanitizer) {
        self.session_sanitizers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.into(), sanitizer);
    }

    /// Removes a session's registered [`Sanitizer`] once the session terminates.
    pub fn unregister_session_sanitizer(&self, session_id: &str) {
        self.session_sanitizers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    /// Whether `session_id` currently has a parked `/ipc/v1/human/ask` waiter.
    pub fn has_open_human_ask(&self, session_id: &str) -> bool {
        self.decisions.has_open_ask(session_id)
    }

    /// Cancels all parked `/ipc/v1/human/ask` waiters belonging to `session_id` (e.g. on
    /// `AbortSession` or `CancelBrief`), returning how many waiters were cancelled.
    pub fn cancel_session_asks(&self, session_id: &str) -> usize {
        self.decisions.cancel_session_asks(session_id)
    }

    /// How many `/ipc/v1/human/ask` requests are currently waiting for a Commander.
    pub fn pending_human_asks(&self) -> usize {
        self.decisions.waiting_asks()
    }

    /// Probes OS `pid` liveness and `long_tool_threshold_secs` across active unmanaged sessions.
    pub fn poll_unmanaged_supervision(&self) -> Vec<WorkerEvent> {
        let supervision = {
            let mut ledger = self
                .unmanaged_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ledger.poll_supervision(now_unix_millis())
        };
        for sid in supervision.cancel_asks_for_sessions {
            self.decisions.cancel_session_asks(&sid);
        }
        for event in &supervision.events {
            if let WorkerEvent::SessionEnded(ended) = event {
                self.unmanaged_input_queues.purge(&ended.session_id);
            }
        }
        supervision.events
    }

    /// Queues a remote `InjectFeedback` message for a live unmanaged `pi` session.
    ///
    /// Returns `true` if the session is active in `unmanaged_ledger` with
    /// `agent_kind == Some(AgentRuntimeKind::Pi)`.
    pub fn enqueue_unmanaged_pi_input(&self, session_id: &str, message: String) -> bool {
        let is_unmanaged_pi = {
            let ledger = self
                .unmanaged_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ledger
                .get(session_id)
                .is_some_and(|rec| rec.agent_kind == Some(panel_protocol::AgentRuntimeKind::Pi))
        };
        if !is_unmanaged_pi {
            return false;
        }
        self.unmanaged_input_queues.push(session_id, message);
        true
    }

    /// Clears any unread queued input messages for an ended unmanaged session.
    pub fn purge_unmanaged_input(&self, session_id: &str) {
        self.unmanaged_input_queues.purge(session_id);
    }

    /// Snapshot of active unmanaged sessions for `ReconcileSnapshot`.
    pub fn active_unmanaged_sessions(&self) -> Vec<ActiveSessionReport> {
        self.unmanaged_ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_session_reports()
    }

    /// Snoozes an active unmanaged long-tool reminder by another `long_tool_threshold_secs`.
    pub fn snooze_unmanaged_long_tool(&self, session_id: &str) -> bool {
        self.unmanaged_ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snooze_long_tool(session_id, now_unix_millis(), self.long_tool_threshold_secs)
    }

    /// How many unmanaged sessions the heartbeat ledger currently tracks.
    ///
    /// The ledger is bounded by [`MAX_TRACKED_HEARTBEAT_SESSIONS`]; this accessor is how the
    /// daemon's diagnostics (and the bound's own test) observe it.
    pub fn tracked_heartbeat_sessions(&self) -> usize {
        self.heartbeats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tracked()
    }

    /// Subscribes to the ask ids of newly registered `/ipc/v1/human/ask` requests.
    ///
    /// The daemon uses it to log an incoming ask; a test uses it to wait for registration
    /// deterministically instead of polling `pending_human_asks`.
    pub fn subscribe_human_asks(&self) -> broadcast::Receiver<String> {
        self.decisions.subscribe()
    }

    /// Subscribes to the accepted Stage 2 artifacts, for `explore_compare_runner`.
    pub fn subscribe(&self) -> broadcast::Receiver<AcceptedStage2Artifact> {
        self.accepted.subscribe()
    }

    /// Stops serving; in-flight requests finish first.
    pub async fn shutdown(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.join.await;
    }
}

/// The loopback IPC server.
pub struct LocalIpcServer;

impl LocalIpcServer {
    /// Binds `127.0.0.1`, writes the `0600` token file, and starts serving in the background.
    ///
    /// The token file is written **before** the listener starts, so a bridge that reads the token
    /// can never observe a running server whose token is still absent.
    pub async fn start(
        config: LocalIpcConfig,
        outbound: Arc<dyn OutboundEventSink>,
    ) -> Result<RunningLocalIpc, LocalIpcError> {
        if !config.bind_addr.ip().is_loopback() {
            return Err(LocalIpcError::NonLoopbackBind(config.bind_addr));
        }

        let token = generate_token()?;
        // Both files are written before the listener serves, so a client that reads `ipc.addr` and
        // then `ipc.token` can never observe a running server whose coordinates are still missing.
        write_token_file(&config.token_path, &token)?;

        let listener = TcpListener::bind(config.bind_addr)
            .await
            .map_err(|source| LocalIpcError::Bind {
                addr: config.bind_addr,
                source,
            })?;
        let addr = listener
            .local_addr()
            .map_err(|source| LocalIpcError::Bind {
                addr: config.bind_addr,
                source,
            })?;

        write_ipc_addr_file(&config.addr_path, &format!("http://{addr}"))?;

        let (accepted_tx, _) = broadcast::channel(ACCEPTED_ARTIFACT_CHANNEL_CAPACITY);
        let decisions = Arc::new(DecisionInbox::default());
        let heartbeats = Arc::new(Mutex::new(HeartbeatLedger::default()));
        let session_briefs = Arc::new(Mutex::new(HashMap::new()));
        let session_sanitizers = Arc::new(Mutex::new(HashMap::new()));
        let unmanaged_ledger = Arc::new(Mutex::new(UnmanagedSessionLedger::load(
            config.unmanaged_ledger_path.clone(),
        )));
        let unmanaged_input_queues = Arc::new(UnmanagedInputQueues::default());
        let active_subagents = config
            .active_subagents
            .map(|slot| Arc::clone(slot.probe()))
            .unwrap_or_else(|| Arc::new(FileActiveSubagentProbe::from_env()));
        let state = IpcState {
            token: Arc::new(token.clone()),
            sanitizer: config.sanitizer,
            outbound,
            decisions: Arc::clone(&decisions),
            accepted: accepted_tx.clone(),
            heartbeats: Arc::clone(&heartbeats),
            session_briefs: Arc::clone(&session_briefs),
            session_sanitizers: Arc::clone(&session_sanitizers),
            human_ask_timeout: config.human_ask_timeout,
            worker_id: config.worker_id,
            home_dir: config.home_dir,
            projects: Arc::new(Mutex::new(config.projects)),
            worktrees_dir: config.worktrees_dir,
            idle_notify_min_turn_secs: config.idle_notify_min_turn_secs,
            long_tool_threshold_secs: config.long_tool_threshold_secs,
            unmanaged_ledger: Arc::clone(&unmanaged_ledger),
            unmanaged_input_queues: Arc::clone(&unmanaged_input_queues),
            next_notification_id: Arc::new(AtomicU64::new(0)),
            active_subagents,
        };

        let router = ipc_router(state);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let join = tokio::spawn(async move {
            let _ = axum::serve(listener, router.into_make_service())
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        Ok(RunningLocalIpc {
            addr,
            token,
            token_path: config.token_path,
            addr_path: config.addr_path,
            decisions,
            heartbeats,
            session_briefs,
            session_sanitizers,
            unmanaged_ledger,
            unmanaged_input_queues,
            long_tool_threshold_secs: config.long_tool_threshold_secs,
            accepted: accepted_tx,
            shutdown: Some(shutdown_tx),
            join,
        })
    }
}

fn ipc_router(state: IpcState) -> Router {
    let mut router = Router::new();
    for endpoint in LocalIpcProtocol::ENDPOINTS {
        router = router.route(endpoint, post(handle_ipc));
    }

    router
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token))
        .with_state(state)
}

/// Rejects any request that does not carry the token from `~/.panel/ipc.token`.
async fn require_token(State(state): State<IpcState>, request: Request, next: Next) -> Response {
    let presented = request
        .headers()
        .get(IPC_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match presented {
        None => error_response(
            StatusCode::UNAUTHORIZED,
            IpcErrorCode::MissingIpcToken,
            format!(
                "every local_ipc request must carry the {} header holding ~/.panel/{IPC_TOKEN_FILE}",
                IPC_TOKEN_HEADER
            ),
        ),
        Some(presented) if !tokens_match(presented, state.token.as_str()) => error_response(
            StatusCode::UNAUTHORIZED,
            IpcErrorCode::InvalidIpcToken,
            format!(
                "the {} header does not match ~/.panel/{IPC_TOKEN_FILE}; re-read the file the daemon wrote",
                IPC_TOKEN_HEADER
            ),
        ),
        Some(_) => next.run(request).await,
    }
}

/// Compares the presented token with the daemon's, without an early exit on the first mismatch.
///
/// `panel_protocol::ipc` sanctions comparing the header verbatim, and this still does; the XOR
/// accumulation only removes the timing signal that a byte-by-byte `!=` leaks over a 256-bit
/// shared secret. The lengths are compared first because they are the one thing a local attacker
/// can already observe from the token file's size-independent format.
fn tokens_match(presented: &str, expected: &str) -> bool {
    let presented = presented.as_bytes();
    let expected = expected.as_bytes();
    let mut difference = presented.len() ^ expected.len();
    for (index, expected_byte) in expected.iter().enumerate() {
        let presented_byte = presented.get(index).copied().unwrap_or_default();
        difference |= usize::from(presented_byte ^ expected_byte);
    }
    difference == 0
}

fn error_response(status: StatusCode, code: IpcErrorCode, message: String) -> Response {
    let body = IpcErrorBody {
        status: status.as_u16(),
        code,
        message,
    };
    (status, Json(body)).into_response()
}

/// The single POST handler behind every declared endpoint.
///
/// The endpoint is derived from the request URI through
/// [`LocalIpcProtocol::request_kind_for`], so the route table and the wire union can never drift.
async fn handle_ipc(
    State(state): State<IpcState>,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let endpoint = uri.path().to_string();
    let request = match parse_request(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };

    let expected_kind = LocalIpcProtocol::request_kind_for(&endpoint);
    if expected_kind != Some(request.request_kind()) {
        return validation_response(
            Some(request.session_id().to_string()),
            vec![ViolationEntry::new(
                ViolationSource::Schema,
                "type",
                "ipc.endpoint_mismatch",
                format!(
                    "{endpoint} accepts {:?} only, but the body declared {:?}",
                    expected_kind.unwrap_or("no request kind"),
                    request.request_kind()
                ),
                format!(
                    "post a `{}` envelope to {endpoint}",
                    expected_kind.unwrap_or("declared")
                ),
            )],
        );
    }

    match request {
        LocalIpcRequest::Stage2SubmitExplore(request) => handle_explore(state, request).await,
        LocalIpcRequest::Stage2SubmitCompare(request) => handle_compare(state, request).await,
        LocalIpcRequest::Tier2GateCheck(_) => {
            ipc_response(LocalIpcResponse::Tier2GateResolved(Tier2GateDecision {
                decision: Tier2Decision::Block,
                reason: "Tier 2 gate check retired in ADR-0014".to_string(),
            }))
        }
        LocalIpcRequest::HumanAsk(request) => handle_human_ask(state, request).await,
        LocalIpcRequest::UnmanagedHeartbeat(request) => handle_heartbeat(state, request).await,
        LocalIpcRequest::UnmanagedNotify(request) => handle_unmanaged_notify(state, request).await,
        LocalIpcRequest::UnmanagedPollInput(request) => {
            handle_unmanaged_poll_input(state, request).await
        }
    }
}

const LOCAL_IPC_REQUEST_SCHEMA_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../schemas/json/LocalIpcRequest.schema.json"
));
const MAX_SCHEMA_VIOLATIONS: usize = 50;

struct RequestSchemaValidators {
    root: jsonschema::Validator,
    by_kind: HashMap<&'static str, jsonschema::Validator>,
}

fn schema_validators() -> &'static RequestSchemaValidators {
    static VALIDATORS: std::sync::OnceLock<RequestSchemaValidators> = std::sync::OnceLock::new();
    VALIDATORS.get_or_init(|| {
        let mut root_schema: serde_json::Value =
            serde_json::from_str(LOCAL_IPC_REQUEST_SCHEMA_JSON)
                .expect("committed LocalIpcRequest.schema.json is valid JSON");
        let root = jsonschema::validator_for(&root_schema)
            .expect("committed LocalIpcRequest.schema.json compiles");

        let mut by_kind = HashMap::new();
        let kind_defs = [
            (
                "stage2_submit_explore",
                "#/$defs/Stage2ExploreSubmitRequest",
            ),
            (
                "stage2_submit_compare",
                "#/$defs/Stage2CompareSubmitRequest",
            ),
            ("tier2_gate_check", "#/$defs/Tier2GateCheckRequest"),
            ("human_ask", "#/$defs/HumanAskRequest"),
            ("unmanaged_heartbeat", "#/$defs/UnmanagedHeartbeatRequest"),
        ];
        if let Some(obj) = root_schema.as_object_mut() {
            obj.remove("oneOf");
        }
        for (kind, def_ref) in kind_defs {
            let mut sub_schema = root_schema.clone();
            if let Some(obj) = sub_schema.as_object_mut() {
                obj.insert(
                    "$ref".to_string(),
                    serde_json::Value::String(def_ref.to_string()),
                );
            }
            let validator = jsonschema::validator_for(&sub_schema)
                .unwrap_or_else(|e| panic!("sub-schema for {kind} compiles: {e}"));
            by_kind.insert(kind, validator);
        }

        RequestSchemaValidators { root, by_kind }
    })
}

fn format_schema_field_path(prefix: &str, instance_path: &str) -> String {
    let mut out = String::from(prefix);
    for segment in instance_path.split('/').filter(|s| !s.is_empty()) {
        if let Ok(index) = segment.parse::<usize>() {
            out.push('[');
            out.push_str(&index.to_string());
            out.push(']');
        } else {
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(segment);
        }
    }
    if out.is_empty() {
        "$".to_string()
    } else {
        out
    }
}

fn collect_schema_violations(body: &[u8]) -> (Option<String>, Vec<ViolationEntry>) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, Vec::new());
    };
    let session_id = value
        .get("data")
        .and_then(|d| d.get("session_id"))
        .and_then(|s| s.as_str())
        .map(str::to_string);

    let validators = schema_validators();
    let kind = value.get("type").and_then(|t| t.as_str());
    let (validator, target, prefix) = match kind.and_then(|k| validators.by_kind.get(k)) {
        Some(sub_validator) if value.get("data").is_some() => {
            (sub_validator, &value["data"], "data")
        }
        _ => (&validators.root, &value, ""),
    };

    let hint = format!(
        "fix this field to match the LocalIpcRequest schema ({})",
        LocalIpcProtocol::ENDPOINTS.join(", ")
    );
    let violations = validator
        .iter_errors(target)
        .take(MAX_SCHEMA_VIOLATIONS)
        .map(|error| {
            let path_str = error.instance_path().to_string();
            ViolationEntry::new(
                ViolationSource::Schema,
                format_schema_field_path(prefix, &path_str),
                "schema.invalid_request",
                error.to_string(),
                hint.clone(),
            )
        })
        .collect();

    (session_id, violations)
}

fn parse_request(body: &[u8]) -> Result<LocalIpcRequest, Box<Response>> {
    serde_json::from_slice::<LocalIpcRequest>(body).map_err(|error| {
        let (session_id, violations) = collect_schema_violations(body);
        if !violations.is_empty() {
            return Box::new(validation_response(session_id, violations));
        }
        Box::new(validation_response(
            session_id,
            vec![ViolationEntry::new(
                ViolationSource::Schema,
                "$",
                "schema.invalid_request",
                error.to_string(),
                format!(
                    "post one of the LocalIpcRequest envelopes declared by panel-protocol ({})",
                    LocalIpcProtocol::ENDPOINTS.join(", ")
                ),
            )],
        ))
    })
}

// ---------------------------------------------------------------------------
// Responses and shared helpers
// ---------------------------------------------------------------------------

fn ipc_response(response: LocalIpcResponse) -> Response {
    let status = StatusCode::from_u16(response.http_status()).unwrap_or(StatusCode::OK);
    (status, Json(response)).into_response()
}

fn validation_response(session_id: Option<String>, violations: Vec<ViolationEntry>) -> Response {
    ipc_response(LocalIpcResponse::Violations(
        IpcValidationErrorResponse::new(session_id, violations),
    ))
}

fn schema_violation(
    field_path: impl Into<String>,
    code: &str,
    message: impl Into<String>,
    remediation_hint: impl Into<String>,
) -> ViolationEntry {
    ViolationEntry::new(
        ViolationSource::Schema,
        field_path,
        code,
        message,
        remediation_hint,
    )
}

/// One "this field must not be blank" rule.
///
/// Every endpoint rejects a missing required field the same way, so the rule lives in one type and
/// the checks cannot drift apart as endpoints are added.
struct RequiredText<'a> {
    field_path: &'a str,
    value: &'a str,
    code: &'a str,
    message: &'a str,
    remediation_hint: &'a str,
}

impl<'a> RequiredText<'a> {
    /// A rule that reports `field_path` as a `schema` violation when `value` is blank.
    fn new(
        field_path: &'a str,
        value: &'a str,
        code: &'a str,
        message: &'a str,
        remediation_hint: &'a str,
    ) -> Self {
        Self {
            field_path,
            value,
            code,
            message,
            remediation_hint,
        }
    }
}

/// Collects one [`ViolationEntry`] per blank required field, in declaration order.
fn require_text(rules: &[RequiredText<'_>]) -> Vec<ViolationEntry> {
    rules
        .iter()
        .filter(|rule| rule.value.trim().is_empty())
        .map(|rule| {
            schema_violation(
                rule.field_path,
                rule.code,
                rule.message,
                rule.remediation_hint,
            )
        })
        .collect()
}

/// Scrubs `artifact` in place and returns its violations with `prefix` prepended to each path.
///
/// The prefix matters: the agent has to be told *where in the submitted request body* the problem
/// is (`worker_proposal.understanding`), not just inside the nested struct (`understanding`).
fn scrub_artifact<T>(sanitizer: &Sanitizer, prefix: &str, artifact: &mut T) -> Vec<ViolationEntry>
where
    T: Serialize + DeserializeOwned,
{
    match sanitizer.scrub_and_validate(artifact) {
        Ok(()) => Vec::new(),
        Err(SanitizerError::Violations(violations)) => violations
            .iter()
            .map(|violation| prefixed(violation.to_violation_entry(), prefix))
            .collect(),
        Err(SanitizerError::Serde(error)) => vec![schema_violation(
            if prefix.is_empty() { "$" } else { prefix },
            "schema.unserializable_artifact",
            error.to_string(),
            "keep every field JSON-representable so the Worker can scrub and forward it",
        )],
    }
}

fn prefixed(mut entry: ViolationEntry, prefix: &str) -> ViolationEntry {
    if prefix.is_empty() {
        return entry;
    }
    entry.field_path = if entry.field_path == "$" {
        prefix.to_string()
    } else {
        format!("{prefix}.{}", entry.field_path)
    };
    entry
}

fn outbound_unavailable(error: &HubLinkError) -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        IpcErrorCode::OutboundQueueUnavailable,
        format!("the Worker could not buffer the outbound event: {error}"),
    )
}

// ---------------------------------------------------------------------------
// Stage 2.1 / 2.3 submissions
// ---------------------------------------------------------------------------

/// Stage 2.1: validate the exploration envelope, scrub it, and hand it to the runner.
///
/// `panel-protocol` ships a structural validator for the Stage 2.3 report
/// ([`panel_protocol::ComparisonReport::validate`], which runs `TicketDAGDraft::validate`) but none
/// for [`SanitizedRepoFacts`], so this endpoint enforces the envelope invariants Stage 2.1 depends
/// on (session, brief, HEAD commit, 1-based round, the 24 KB facts budget) and then runs
/// [`Sanitizer::scrub_and_validate`]. That is the whole validator set that exists for this payload;
/// the ticket's "both structural validators" is only meaningful for the comparison endpoint.
async fn handle_explore(state: IpcState, request: Stage2ExploreSubmitRequest) -> Response {
    let mut violations = validate_explore_envelope(&request);

    let mut repo_facts = request.repo_facts.clone();
    let mut proposal = request.worker_proposal.clone();
    let mut grill_questions = request.grill_questions.clone();
    let mut exposed_files = request.exposed_files.clone();
    let mut domain_doc_draft = request.domain_doc_draft.clone();
    violations.extend(validate_domain_doc_draft(
        "domain_doc_draft",
        domain_doc_draft.as_ref(),
    ));
    let sanitizer = state.sanitizer_for_session(&request.session_id);
    violations.extend(scrub_artifact(&sanitizer, "repo_facts", &mut repo_facts));
    violations.extend(scrub_artifact(&sanitizer, "worker_proposal", &mut proposal));
    violations.extend(scrub_artifact(
        &sanitizer,
        "grill_questions",
        &mut grill_questions,
    ));
    violations.extend(scrub_artifact(
        &sanitizer,
        "exposed_files",
        &mut exposed_files,
    ));
    violations.extend(scrub_artifact(
        &sanitizer,
        "domain_doc_draft",
        &mut domain_doc_draft,
    ));
    violations.extend(facts_size_violation(&repo_facts));

    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    let accepted = Stage2ExploreAccepted {
        session_id: request.session_id,
        scrubbed_repo_facts: repo_facts,
        scrubbed_worker_proposal: proposal,
        scrubbed_grill_questions: grill_questions,
        scrubbed_exposed_files: exposed_files,
    };
    if let Err(response) = publish_accepted(
        &state,
        AcceptedStage2Artifact::Explore {
            accepted: Arc::new(accepted.clone()),
            domain_doc_draft,
        },
    ) {
        return *response;
    }
    ipc_response(LocalIpcResponse::Stage2ExploreAccepted(accepted))
}

fn validate_explore_envelope(request: &Stage2ExploreSubmitRequest) -> Vec<ViolationEntry> {
    let mut violations = require_text(&[
        RequiredText::new(
            "session_id",
            &request.session_id,
            "stage2.empty_session_id",
            "the submission carries no PANEL_SESSION_ID",
            "echo the PANEL_SESSION_ID the Worker injected into this session",
        ),
        RequiredText::new(
            "brief_id",
            &request.brief_id,
            "stage2.empty_brief_id",
            "the submission names no RequirementBrief",
            "set brief_id to the frozen RequirementBrief this round explores",
        ),
        RequiredText::new(
            "head_commit_sha",
            &request.head_commit_sha,
            "stage2.empty_head_commit",
            "the submission names no HEAD commit",
            "set head_commit_sha to the commit the read-only snapshot worktree is detached at",
        ),
    ]);
    if request.proposal_round == 0 {
        violations.push(schema_violation(
            "proposal_round",
            "stage2.zero_proposal_round",
            "proposal_round must be 1-based",
            "set proposal_round to 1 for the first Stage 2 round",
        ));
    }

    violations
}

fn validate_domain_doc_draft(prefix: &str, draft: Option<&DomainDocDraft>) -> Vec<ViolationEntry> {
    let Some(draft) = draft else {
        return Vec::new();
    };
    let mut violations = Vec::new();
    for (idx, entry) in draft.glossary_updates.iter().enumerate() {
        if entry.term.trim().is_empty() {
            violations.push(schema_violation(
                format!("{prefix}.glossary_updates[{idx}].term"),
                "stage2.empty_glossary_term",
                "glossary entry term must not be blank",
                "provide the canonical domain term for GLOSSARY.md",
            ));
        }
        if entry.definition.trim().is_empty() {
            violations.push(schema_violation(
                format!("{prefix}.glossary_updates[{idx}].definition"),
                "stage2.empty_glossary_definition",
                "glossary entry definition must not be blank",
                "provide a concise definition for the glossary term",
            ));
        }
    }
    for (idx, adr) in draft.adr_drafts.iter().enumerate() {
        if let Err(err) = validate_adr_filename(&adr.filename) {
            violations.push(schema_violation(
                format!("{prefix}.adr_drafts[{idx}].filename"),
                "stage2.invalid_adr_filename",
                err.to_string(),
                "use a safe filename like 0016-short-slug.md with no slashes or '..'",
            ));
        }
        if adr.title.trim().is_empty() {
            violations.push(schema_violation(
                format!("{prefix}.adr_drafts[{idx}].title"),
                "stage2.empty_adr_title",
                "ADR draft title must not be blank",
                "provide a human-facing ADR title",
            ));
        }
    }
    violations
}

fn facts_size_violation(facts: &SanitizedRepoFacts) -> Vec<ViolationEntry> {
    let size = serde_json::to_string(facts)
        .map(|json| json.len())
        .unwrap_or(0);
    if size <= MAX_SANITIZED_FACTS_BYTES {
        return Vec::new();
    }
    vec![schema_violation(
        "repo_facts",
        "stage2.facts_too_large",
        format!(
            "SanitizedRepoFacts is {size} bytes, over the {MAX_SANITIZED_FACTS_BYTES}-byte budget"
        ),
        "summarise the public contracts and constraints instead of pasting them all",
    )]
}

async fn handle_compare(state: IpcState, request: Stage2CompareSubmitRequest) -> Response {
    let mut violations = require_text(&[RequiredText::new(
        "session_id",
        &request.session_id,
        "stage2.empty_session_id",
        "the submission carries no PANEL_SESSION_ID",
        "echo the PANEL_SESSION_ID the Worker injected into this session",
    )]);

    let sanitizer = state.sanitizer_for_session(&request.session_id);
    let mut report = request.report.clone();
    // Normalize L2 paths (`active_worktree` / `repo_root` -> `<REPO_ROOT>`, `worktrees_dir` ->
    // `<WORKTREES_DIR>`) before `ComparisonReport::validate()` so raw checkout citations satisfy
    // `<REPO_ROOT>/...` validation rules (`ADR-0016`).
    violations.extend(scrub_artifact(&sanitizer, "", &mut report));
    if let Err(error) = report.validate() {
        violations.push(ViolationEntry::from_report_error(&error));
    }
    violations.extend(validate_domain_doc_draft(
        "domain_doc_draft",
        report.domain_doc_draft.as_ref(),
    ));

    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    let accepted = Stage2CompareAccepted {
        session_id: request.session_id,
        scrubbed_report: report,
    };
    if let Err(response) = publish_accepted(
        &state,
        AcceptedStage2Artifact::Compare(Arc::new(accepted.clone())),
    ) {
        return *response;
    }
    ipc_response(LocalIpcResponse::Stage2CompareAccepted(accepted))
}

// ---------------------------------------------------------------------------
// Tier 2 gate check
// ---------------------------------------------------------------------------

/// Hands an accepted Stage 2 artifact to the waiting `explore_compare_runner`.
///
/// A channel with no receiver means the submission would be acknowledged and then dropped, so
/// that case answers `503` instead of a `200 OK` the Work PC cannot honour.
fn publish_accepted(
    state: &IpcState,
    artifact: AcceptedStage2Artifact,
) -> Result<(), Box<Response>> {
    if state.accepted.receiver_count() == 0 {
        return Err(Box::new(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            IpcErrorCode::NoArtifactSubscriber,
            concat!(
                "no explore_compare_runner is subscribed to this server, so the accepted artifact ",
                "would be dropped; retry once the runner holds a RunningLocalIpc::subscribe receiver"
            )
            .to_string(),
        )));
    }
    state.accepted.send(artifact).map(|_| ()).map_err(|_| {
        Box::new(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            IpcErrorCode::NoArtifactSubscriber,
            "the Stage 2 runner dropped its subscription before the artifact was delivered"
                .to_string(),
        ))
    })
}

/// Buffers one outbound event, which must already be built from scrubbed values.
fn enqueue_sanitized(
    state: &IpcState,
    event: WorkerEvent,
) -> Result<WorkerEventEnvelope, Box<Response>> {
    state
        .outbound
        .enqueue_event(event)
        .map_err(|error| Box::new(outbound_unavailable(&error)))
}

// ---------------------------------------------------------------------------
// Human ask
// ---------------------------------------------------------------------------

async fn handle_human_ask(state: IpcState, request: HumanAskRequest) -> Response {
    let mut violations = require_text(&[
        RequiredText::new(
            "session_id",
            &request.session_id,
            "human_ask.empty_session_id",
            "the ask carries no PANEL_SESSION_ID",
            "echo the PANEL_SESSION_ID the Worker injected into this session",
        ),
        RequiredText::new(
            "question",
            &request.question,
            "human_ask.empty_question",
            "the ask carries no question",
            "state the decision the Commander has to make",
        ),
    ]);
    if request.options.is_empty() {
        violations.push(schema_violation(
            "options",
            "human_ask.empty_options",
            "the ask offers no options",
            "offer at least one option the Commander can choose",
        ));
    }
    if request
        .options
        .iter()
        .any(|option| option.trim().is_empty())
    {
        violations.push(schema_violation(
            "options",
            "human_ask.blank_option",
            "one of the offered options is blank",
            "give every option a non-empty label",
        ));
    }
    if !request.options.is_empty()
        && !request
            .options
            .iter()
            .any(|option| option == &request.recommended_option)
    {
        violations.push(schema_violation(
            "recommended_option",
            "human_ask.recommended_not_offered",
            format!(
                "recommended_option {:?} is not one of the offered options",
                request.recommended_option
            ),
            "set recommended_option to one of the labels in options",
        ));
    }

    let is_managed = state.is_managed_session(&request.session_id);
    let (sanitizer, resolved_project_id, resolved_cwd) = if is_managed {
        (state.sanitizer_for_session(&request.session_id), None, None)
    } else {
        let existing_rec = state
            .unmanaged_ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&request.session_id)
            .cloned();
        let target = state.resolve_unmanaged(request.cwd.as_deref());
        let project_id = if request.cwd.is_some() {
            target.project_id
        } else {
            existing_rec
                .as_ref()
                .map(|r| r.project_id.clone())
                .unwrap_or(target.project_id)
        };
        let session_cwd = target
            .session_cwd
            .or_else(|| existing_rec.as_ref().and_then(|r| r.session_cwd.clone()));
        (target.sanitizer, Some(project_id), session_cwd)
    };
    let mut scrubbed = request.clone();
    violations.extend(scrub_artifact(&sanitizer, "", &mut scrubbed));
    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    let restored_ask_id = if !is_managed {
        scrubbed.client_ask_id.as_deref().and_then(|cid| {
            state
                .unmanaged_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&scrubbed.session_id)
                .and_then(|rec| rec.pending_ask.as_ref())
                .filter(|ask| ask.client_ask_id.as_deref() == Some(cid))
                .map(|ask| ask.ask_id.clone())
        })
    } else {
        None
    };

    let (ask_id, receiver, is_new_ask) = state.decisions.register_or_reattach(
        &scrubbed.session_id,
        scrubbed.client_ask_id.as_deref(),
        restored_ask_id.as_deref(),
    );
    let brief_id = state
        .session_briefs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&scrubbed.session_id)
        .cloned();
    if is_new_ask {
        let session_cwd = resolved_cwd.or_else(|| forwarded_cwd(scrubbed.cwd.as_deref()));
        let event = WorkerEvent::HumanDecisionRequested(HumanDecisionRequestedEvent {
            project_id: resolved_project_id.clone(),
            brief_id,
            session_id: scrubbed.session_id.clone(),
            ask_id: ask_id.clone(),
            ticket_id: scrubbed
                .ticket_id
                .clone()
                .unwrap_or_else(|| UNBOUND_TICKET.to_string()),
            agent_kind: scrubbed.agent_kind,
            session_cwd: session_cwd.clone(),
            session_label: scrubbed.session_label.clone(),
            question: scrubbed.question.clone(),
            options: scrubbed.options.clone(),
            recommended_option: scrubbed.recommended_option.clone(),
            context: scrubbed.context.clone(),
        });
        if let Err(response) = enqueue_sanitized(&state, event) {
            state.decisions.forget(&ask_id);
            return *response;
        }
        if !is_managed {
            state
                .unmanaged_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .set_pending_ask(
                    &scrubbed.session_id,
                    resolved_project_id
                        .as_deref()
                        .unwrap_or("anon:worker-local"),
                    scrubbed.agent_kind,
                    session_cwd,
                    scrubbed.session_label.clone(),
                    PendingUnmanagedAsk {
                        ask_id: ask_id.clone(),
                        client_ask_id: scrubbed.client_ask_id.clone(),
                        question: scrubbed.question.clone(),
                    },
                    now_unix_millis(),
                );
        }
    }

    let resolution = match state.human_ask_timeout {
        Some(budget) => match tokio::time::timeout(budget, receiver).await {
            Ok(Ok(resolution)) => resolution,
            Ok(Err(_)) => {
                state.decisions.forget(&ask_id);
                cancelled_resolution(&scrubbed.session_id, Some(&ask_id))
            }
            Err(_) => {
                state.decisions.forget(&ask_id);
                unanswered_resolution(&scrubbed.session_id, Some(&ask_id), budget)
            }
        },
        None => match receiver.await {
            Ok(resolution) => resolution,
            Err(_) => {
                state.decisions.forget(&ask_id);
                cancelled_resolution(&scrubbed.session_id, Some(&ask_id))
            }
        },
    };
    if !is_managed {
        state
            .unmanaged_ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear_pending_ask(&scrubbed.session_id, Some(&ask_id));
    }

    ipc_response(LocalIpcResponse::HumanAnswered(HumanAskAnswer {
        resolution,
    }))
}

/// The `cwd` a heartbeat may forward: only a directory the sanitizer rewrote into a placeholder.
///
/// [`Sanitizer::scrub_str`](crate::sanitizer::Sanitizer::scrub_str) rewrites exactly two absolute
/// roots — the bound `repo_root` and `home_dir` — and production binds `home_dir = repo_root.parent()`,
/// so a directory outside the work tree survives scrubbing verbatim: `/mnt/c/Users/<name>/proj` on
/// WSL, a sibling checkout, an NFS mount. Forwarding that would put a raw host path on the Hub, which
/// is exactly what the `<REPO_ROOT>`/`<HOME>` placeholders exist to prevent, so an un-normalized
/// directory is reported as `None` instead. The Fleet Monitor then shows the session without a
/// directory rather than the workstation's file-system layout — a missing column beats a leak.
fn forwarded_cwd(cwd: Option<&str>) -> Option<String> {
    let cwd = cwd?;
    let normalized = cwd.starts_with(crate::sanitizer::REPO_ROOT_PLACEHOLDER)
        || cwd.starts_with(crate::sanitizer::WORKTREES_DIR_PLACEHOLDER)
        || cwd.starts_with(crate::sanitizer::HOME_PLACEHOLDER)
        || cwd.starts_with(EXTERNAL_PLACEHOLDER);
    normalized.then(|| cwd.to_string())
}

fn superseded_resolution(
    session_id: &str,
    ask_id: Option<&str>,
    note: String,
) -> AttentionResolution {
    AttentionResolution {
        card_id: format!("ipc-ask-{session_id}"),
        // The ask's own identity, so a late `DecisionReply` is recognisable as *this* ask's answer
        // and an operator can correlate the two logs.
        answer_to: Some(HumanAskIdentity {
            session_id: session_id.to_string(),
            ask_id: ask_id.map(str::to_string),
        }),
        // A superseded ask approves nothing: the agent must not run a Tier 2 command from it.
        tier2_approval: None,
        resolution_kind: AttentionResolutionKind::Superseded,
        chosen_option_id: None,
        open_question_answers: Vec::new(),
        note,
        resolved_by: WORKER_RESOLVER.to_string(),
        resolved_at_ms: now_unix_millis(),
    }
}

fn cancelled_resolution(session_id: &str, ask_id: Option<&str>) -> AttentionResolution {
    superseded_resolution(
        session_id,
        ask_id,
        "human ask was cancelled before receiving a Commander reply".to_string(),
    )
}

/// The resolution returned when no Commander answer arrived in time.
///
/// `Superseded` is the honest wire value: the card left the inbox without a decision, so the agent
/// must not proceed as if one had been made.
fn unanswered_resolution(
    session_id: &str,
    ask_id: Option<&str>,
    budget: Duration,
) -> AttentionResolution {
    superseded_resolution(
        session_id,
        ask_id,
        format!(
            "no Commander answer within {}s; the ask was superseded — stop and wait for a reply",
            budget.as_secs()
        ),
    )
}

// ---------------------------------------------------------------------------
// Unmanaged heartbeat
// ---------------------------------------------------------------------------

async fn handle_heartbeat(state: IpcState, request: UnmanagedHeartbeatRequest) -> Response {
    let mut violations = require_text(&[RequiredText::new(
        "session_id",
        &request.session_id,
        "heartbeat.empty_session_id",
        "the heartbeat carries no session id",
        "report the session id pi-panel-bridge derived for this terminal session",
    )]);
    // `None` means the bridge could not resolve its directory, which is a legitimate state rather
    // than a violation (`docs/adr/0008` §5). A field that is *present* must carry something: an
    // unmanaged session that names a directory has to name a real one.
    if let Some(cwd) = request.cwd.as_deref() {
        violations.extend(require_text(&[RequiredText::new(
            "cwd",
            cwd,
            "heartbeat.empty_cwd",
            "the heartbeat carries an empty working directory",
            "report the <REPO_ROOT>-normalised directory the unmanaged session runs in, or omit cwd when it is unknown",
        )]));
    }
    if request.reported_at_ms <= 0 {
        violations.push(schema_violation(
            "reported_at_ms",
            "heartbeat.invalid_timestamp",
            "reported_at_ms must be a positive Unix millisecond timestamp",
            "set reported_at_ms to the observation time in Unix milliseconds",
        ));
    }
    // `agent_session_id` follows the same rule as `cwd` (`docs/adr/0008` §5): a bridge that cannot
    // resolve its Pi session identity omits the field, but one that sends it must send something.
    if let Some(agent_session_id) = request.agent_session_id.as_deref() {
        violations.extend(require_text(&[RequiredText::new(
            "agent_session_id",
            agent_session_id,
            "heartbeat.empty_agent_session_id",
            "the heartbeat carries an empty Pi session identity",
            "report pi's getSessionFile() ?? getSessionId() identity, or omit agent_session_id when it is unknown",
        )]));
    }

    let target = state.resolve_unmanaged(request.cwd.as_deref());
    let mut scrubbed = request.clone();
    if let Some(summary) = scrubbed.turn_summary.as_deref() {
        scrubbed.turn_summary = Some(target.sanitizer.redact_last_assistant_message(summary));
    }
    violations.extend(scrub_artifact(&target.sanitizer, "", &mut scrubbed));
    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    let recorded = {
        let mut heartbeats = state
            .heartbeats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        heartbeats.record(
            &scrubbed.session_id,
            scrubbed.seq_id,
            scrubbed.reported_at_ms,
        )
    };
    if let Err(previous) = recorded {
        return validation_response(
            Some(scrubbed.session_id.clone()),
            vec![schema_violation(
                "seq_id",
                "heartbeat.stale_seq_id",
                format!(
                    "seq_id {} does not advance past the recorded {previous}",
                    scrubbed.seq_id
                ),
                "send a strictly increasing seq_id per session so reordering cannot move the state backwards",
            )],
        );
    }

    let session_cwd = target
        .session_cwd
        .or_else(|| forwarded_cwd(scrubbed.cwd.as_deref()));
    // Candidate identities for the active-subagent gate: the Pi session identity the bridge sent
    // (`getSessionFile() ?? getSessionId()`), verbatim, plus whatever the sanitizer left of the
    // scrubbed copy (a `<HOME>`-rewritten path cannot match a live `status.json`, but passing both
    // costs nothing and keeps the probe's contract exact-match based).
    let agent_session_identities: Vec<String> = {
        let mut identities: Vec<String> = Vec::new();
        for candidate in [
            request.agent_session_id.as_deref(),
            scrubbed.agent_session_id.as_deref(),
        ] {
            if let Some(identity) = candidate.map(str::trim).filter(|id| !id.is_empty()) {
                if !identities.iter().any(|seen| seen == identity) {
                    identities.push(identity.to_string());
                }
            }
        }
        identities
    };
    let events = {
        let mut ledger = state
            .unmanaged_ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut update = UnmanagedHeartbeatUpdate {
            session_id: scrubbed.session_id.clone(),
            project_id: target.project_id,
            agent_kind: scrubbed.agent_kind,
            pid: scrubbed.pid,
            session_cwd,
            session_label: scrubbed.session_label.clone(),
            state: scrubbed.state,
            active_tool: scrubbed.active_tool.clone(),
            tool_call_id: scrubbed.tool_call_id.clone(),
            tool_started_at_ms: scrubbed.tool_started_at_ms,
            last_turn_duration_ms: scrubbed.last_turn_duration_ms,
            turn_summary: scrubbed.turn_summary.clone(),
            reported_at_ms: scrubbed.reported_at_ms,
        };
        // Idle gate (`docs/adr/0021`): a main session whose turn stopped may still own live
        // detached subagent runs. While the probe says so, an `Idle` heartbeat is pressed back to
        // the previous active state with its turn summary dropped, so the panel never shows the
        // session as Idle nor uploads a stale last message; `agent_session_id` itself never enters
        // any outbound `WorkerEvent`.
        if update.state == AgentRunState::Idle && !agent_session_identities.is_empty() {
            let subagents_active = state
                .active_subagents
                .has_active_runs(&agent_session_identities);
            if subagents_active {
                update.state = match ledger.get(&update.session_id).map(|record| record.state) {
                    Some(
                        previous @ (AgentRunState::Running
                        | AgentRunState::Starting
                        | AgentRunState::AwaitingHuman),
                    ) => previous,
                    _ => AgentRunState::Running,
                };
                update.turn_summary = None;
                update.last_turn_duration_ms = None;
            }
        }
        ledger.record_heartbeat(
            update,
            state.idle_notify_min_turn_secs,
            state.long_tool_threshold_secs,
        )
    };
    for event in events {
        if let WorkerEvent::SessionEnded(ended) = &event {
            state.unmanaged_input_queues.purge(&ended.session_id);
        }
        if let Err(response) = enqueue_sanitized(&state, event) {
            return *response;
        }
    }

    ipc_response(LocalIpcResponse::HeartbeatAcknowledged(
        HeartbeatAcknowledged {
            session_id: scrubbed.session_id,
            acknowledged_seq_id: scrubbed.seq_id,
        },
    ))
}

// ---------------------------------------------------------------------------
// Unmanaged non-blocking notify
// ---------------------------------------------------------------------------

async fn handle_unmanaged_notify(state: IpcState, request: UnmanagedNotifyRequest) -> Response {
    let mut violations = require_text(&[
        RequiredText::new(
            "session_id",
            &request.session_id,
            "notify.empty_session_id",
            "the notification carries no session id",
            "include the session id for the unmanaged session",
        ),
        RequiredText::new(
            "title",
            &request.title,
            "notify.empty_title",
            "the notification carries no title",
            "provide a short title for the Attention Inbox card",
        ),
        RequiredText::new(
            "message",
            &request.message,
            "notify.empty_message",
            "the notification carries no message",
            "provide a concise notification message",
        ),
    ]);

    let existing_rec = state
        .unmanaged_ledger
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&request.session_id)
        .cloned();
    let target = state.resolve_unmanaged(request.cwd.as_deref());
    let project_id = if request.cwd.is_some() {
        target.project_id
    } else {
        existing_rec
            .as_ref()
            .map(|r| r.project_id.clone())
            .unwrap_or(target.project_id)
    };
    let session_cwd = target
        .session_cwd
        .or_else(|| existing_rec.as_ref().and_then(|r| r.session_cwd.clone()));

    let mut scrubbed = request.clone();
    violations.extend(scrub_artifact(&target.sanitizer, "", &mut scrubbed));
    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    let seq = state.next_notification_id.fetch_add(1, Ordering::Relaxed) + 1;
    let notification_id = format!("notif-{}-{seq:06}", scrubbed.session_id);
    let reported_at_ms = scrubbed.reported_at_ms.unwrap_or_else(now_unix_millis);
    let event = WorkerEvent::UnmanagedNotificationRequested(UnmanagedNotificationRequestedEvent {
        notification_id: notification_id.clone(),
        session_id: scrubbed.session_id.clone(),
        project_id: Some(project_id),
        agent_kind: scrubbed
            .agent_kind
            .or_else(|| existing_rec.as_ref().and_then(|r| r.agent_kind)),
        session_cwd,
        session_label: scrubbed
            .session_label
            .or_else(|| existing_rec.as_ref().and_then(|r| r.session_label.clone())),
        title: scrubbed.title,
        message: scrubbed.message,
        reported_at_ms,
    });
    if let Err(response) = enqueue_sanitized(&state, event) {
        return *response;
    }

    ipc_response(LocalIpcResponse::NotifyAccepted(UnmanagedNotifyAccepted {
        session_id: scrubbed.session_id,
        notification_id,
    }))
}

// ---------------------------------------------------------------------------
// Unmanaged `pi` input poll
// ---------------------------------------------------------------------------

async fn handle_unmanaged_poll_input(
    state: IpcState,
    request: UnmanagedPollInputRequest,
) -> Response {
    let violations = require_text(&[RequiredText::new(
        "session_id",
        &request.session_id,
        "poll_input.empty_session_id",
        "the poll request carries no session id",
        "report the session id derived for this unmanaged pi session",
    )]);
    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    let initial = state.unmanaged_input_queues.drain(&request.session_id);
    if !initial.is_empty() {
        return ipc_response(LocalIpcResponse::UnmanagedInputBatch(UnmanagedInputBatch {
            session_id: request.session_id,
            messages: initial,
        }));
    }

    let wait_ms = request.wait_ms.unwrap_or(15_000).min(25_000);
    if wait_ms > 0 {
        let notify = state
            .unmanaged_input_queues
            .entry_notify(&request.session_id);
        let notified = notify.notified();
        // Re-check after registering `notified()` so a concurrent push is never missed.
        let quick = state.unmanaged_input_queues.drain(&request.session_id);
        if !quick.is_empty() {
            return ipc_response(LocalIpcResponse::UnmanagedInputBatch(UnmanagedInputBatch {
                session_id: request.session_id,
                messages: quick,
            }));
        }
        let _ = tokio::time::timeout(Duration::from_millis(wait_ms), notified).await;
    }

    let messages = state.unmanaged_input_queues.drain(&request.session_id);
    ipc_response(LocalIpcResponse::UnmanagedInputBatch(UnmanagedInputBatch {
        session_id: request.session_id,
        messages,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use crate::hub_link::{HubLink, HubLinkConfig};

    use panel_protocol::{
        AdoptedIdea, AgentRunState, AssumptionProvenance, AttentionResolution,
        AttentionResolutionKind, ComparisonReport, ContractItemKind, EstimatedScope,
        ProposalAssumption, ProposalBody, PublicContractFact, RealityCheckItem, RealityVerdict,
        RejectedIdea, RiskMitigation, ScopeComplexity, Stage2ExploreSubmitRequest, TicketDAGDraft,
        TicketDraftItem, STAGE2_SCHEMA_VERSION,
    };

    const SESSION_ID: &str = "sess-stage2-1";

    // -- fixtures ---------------------------------------------------------

    fn sample_proposal() -> ProposalBody {
        ProposalBody {
            understanding: "Stage 2 must submit a validated ticket DAG.".to_string(),
            architecture_changes: vec!["add a loopback IPC server".to_string()],
            interface_and_data_flow: "pi-panel-bridge -> local_ipc -> hub_link".to_string(),
            ux_or_interaction_design: "the agent repairs a 422 in the same turn".to_string(),
            assumptions: vec![ProposalAssumption {
                statement: "the task accepts a local IPC port".to_string(),
                provenance: AssumptionProvenance::VerifiedInRepo,
            }],
            risks_and_mitigations: vec![RiskMitigation {
                risk: "the port is reachable from other local users".to_string(),
                mitigation: "bind loopback only and require the ipc token".to_string(),
            }],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Small,
                modules_touched: vec![
                    "<REPO_ROOT>/crates/panel-worker/src/local_ipc.rs".to_string()
                ],
                estimated_ticket_count: 1,
            },
        }
    }

    fn sample_ticket(ticket_id: &str) -> TicketDraftItem {
        TicketDraftItem {
            ticket_id: ticket_id.to_string(),
            title: "own the loopback IPC surface".to_string(),
            objective: "validate every Stage 2 submission in-turn".to_string(),
            depends_on: Vec::new(),
            owned_paths: vec!["crates/panel-worker/src/local_ipc.rs".to_string()],
            shared_readonly_paths: Vec::new(),
            verify_cmds: vec!["cargo test -p panel-worker local_ipc::".to_string()],
            acceptance_criteria: vec!["a violation is a structured 422".to_string()],
        }
    }

    fn sample_dag() -> TicketDAGDraft {
        TicketDAGDraft {
            brief_id: "brief-42".to_string(),
            tickets: vec![sample_ticket("T1")],
        }
    }

    fn sample_report() -> ComparisonReport {
        ComparisonReport {
            degraded_single_proposal: false,
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 1,
            parent_round: None,
            head_commit_sha: "c41031e".to_string(),
            fast_track: false,
            worker_proposal: sample_proposal(),
            mcp_proposal: Some(sample_proposal()),
            reality_checks: vec![RealityCheckItem {
                assumption: "the IPC port stays loopback-only".to_string(),
                verdict: RealityVerdict::Verified,
                code_reference: "<REPO_ROOT>/crates/panel-worker/src/lib.rs:1".to_string(),
                note: "the listener rejects a non-loopback bind".to_string(),
            }],
            mcp_steelman_strengths: vec!["explicit schema versioning".to_string()],
            adopted_from_mcp: vec![AdoptedIdea {
                idea: "structure the 422 body".to_string(),
                rationale: "one repair round fixes every violation".to_string(),
            }],
            rejected_from_mcp: vec![RejectedIdea {
                idea: "open the port on all interfaces".to_string(),
                code_reference: "<REPO_ROOT>/GLOSSARY.md:1".to_string(),
                reason: "the Worker must never accept inbound public traffic".to_string(),
            }],
            synthesized_proposal: sample_proposal(),
            execution_plan: sample_dag(),
            open_questions: Vec::new(),
            domain_doc_draft: None,
        }
    }

    fn explore_request(repo_facts: SanitizedRepoFacts) -> LocalIpcRequest {
        LocalIpcRequest::Stage2SubmitExplore(Stage2ExploreSubmitRequest {
            session_id: SESSION_ID.to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 1,
            head_commit_sha: "c41031e".to_string(),
            repo_facts,
            worker_proposal: sample_proposal(),
            grill_questions: vec![],
            exposed_files: vec![],
            domain_doc_draft: None,
        })
    }

    fn compare_request(report: ComparisonReport) -> LocalIpcRequest {
        LocalIpcRequest::Stage2SubmitCompare(Stage2CompareSubmitRequest {
            session_id: SESSION_ID.to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 1,
            head_commit_sha: "c41031e".to_string(),
            report,
        })
    }

    fn human_ask(question: &str, context: &str) -> LocalIpcRequest {
        LocalIpcRequest::HumanAsk(HumanAskRequest {
            session_id: SESSION_ID.to_string(),
            client_ask_id: None,
            agent_kind: None,
            cwd: None,
            session_label: None,
            ticket_id: Some("T1".to_string()),
            question: question.to_string(),
            options: vec!["reuse".to_string(), "extract".to_string()],
            recommended_option: "reuse".to_string(),
            context: context.to_string(),
        })
    }

    fn heartbeat(seq_id: u64, cwd: &str) -> LocalIpcRequest {
        heartbeat_with_cwd(seq_id, Some(cwd))
    }

    fn heartbeat_with_cwd(seq_id: u64, cwd: Option<&str>) -> LocalIpcRequest {
        LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
            session_id: "sess-terminal".to_string(),
            agent_kind: None,
            pid: None,
            cwd: cwd.map(ToString::to_string),
            session_label: None,
            agent_session_id: None,
            state: AgentRunState::Running,
            active_tool: Some("edit".to_string()),
            tool_call_id: None,
            tool_started_at_ms: None,
            last_turn_duration_ms: None,
            turn_summary: None,
            seq_id,
            reported_at_ms: 1_732_000_000_000,
        })
    }

    // -- harness ----------------------------------------------------------

    /// The outbound seam, recorded instead of written to SQLite.
    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<WorkerEvent>>,
        assigned: AtomicU64,
        broken: AtomicBool,
    }

    impl RecordingSink {
        fn events(&self) -> Vec<WorkerEvent> {
            self.events.lock().unwrap().clone()
        }

        fn break_queue(&self) {
            self.broken.store(true, Ordering::SeqCst);
        }
    }

    impl OutboundEventSink for RecordingSink {
        fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
            if self.broken.load(Ordering::SeqCst) {
                return Err(HubLinkError::UnexpectedStatus {
                    endpoint: "outbound_events".to_string(),
                    status: 500,
                });
            }
            let seq_id = self.assigned.fetch_add(1, Ordering::SeqCst) + 1;
            self.events.lock().unwrap().push(event.clone());
            Ok(WorkerEventEnvelope {
                seq_id,
                worker_id: "worker-7".to_string(),
                emitted_at_ms: now_unix_millis(),
                event,
            })
        }
    }

    struct TestIpc {
        server: RunningLocalIpc,
        sink: Arc<RecordingSink>,
        repo_root: PathBuf,
        home_dir: PathBuf,
        client: reqwest::Client,
        _dir: tempfile::TempDir,
    }

    impl TestIpc {
        async fn start() -> Self {
            Self::start_with(|config| config).await
        }

        async fn start_with(tune: impl FnOnce(LocalIpcConfig) -> LocalIpcConfig) -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let repo_root = dir.path().join("repo");
            let home_dir = dir.path().join("home");
            std::fs::create_dir_all(&repo_root).expect("repo dir");
            std::fs::create_dir_all(&home_dir).expect("home dir");

            let token_path = dir.path().join("panel").join(IPC_TOKEN_FILE);
            let config = tune(
                LocalIpcConfig::new(token_path, &repo_root, &home_dir).with_unmanaged_supervision(
                    "worker-7",
                    &home_dir,
                    vec![ProjectConfig::new("proj-test", "Test", &repo_root)],
                    None,
                    DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS,
                    DEFAULT_LONG_TOOL_THRESHOLD_SECS,
                    Some(dir.path().join("panel").join("unmanaged-sessions.json")),
                ),
            );
            let sink = Arc::new(RecordingSink::default());
            let server = LocalIpcServer::start(config, sink.clone())
                .await
                .expect("start the IPC server");

            Self {
                server,
                sink,
                repo_root,
                home_dir,
                client: reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .expect("http client"),
                _dir: dir,
            }
        }

        fn url(&self, endpoint: &str) -> String {
            format!("{}{}", self.server.base_url(), endpoint)
        }

        async fn post(&self, request: &LocalIpcRequest) -> (u16, serde_json::Value) {
            self.post_with_token(request, Some(self.server.token()))
                .await
        }

        async fn post_with_token(
            &self,
            request: &LocalIpcRequest,
            token: Option<&str>,
        ) -> (u16, serde_json::Value) {
            self.post_body(
                request.endpoint(),
                serde_json::to_vec(request).unwrap(),
                token,
            )
            .await
        }

        async fn post_body(
            &self,
            endpoint: &str,
            body: Vec<u8>,
            token: Option<&str>,
        ) -> (u16, serde_json::Value) {
            let mut request = self.client.post(self.url(endpoint)).body(body);
            if let Some(token) = token {
                request = request.header(IPC_TOKEN_HEADER, token);
            }
            let response = request.send().await.expect("ipc request");
            let status = response.status().as_u16();
            let body = response.text().await.expect("response body");
            let body = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
            (status, body)
        }
    }

    fn codes(body: &serde_json::Value) -> Vec<String> {
        body["data"]["violations"]
            .as_array()
            .map(|violations| {
                violations
                    .iter()
                    .map(|violation| violation["code"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn field_paths(body: &serde_json::Value) -> Vec<String> {
        body["data"]["violations"]
            .as_array()
            .map(|violations| {
                violations
                    .iter()
                    .map(|violation| {
                        violation["field_path"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Posts `request` as one detached HTTP call, so the test can answer it while it waits.
    fn spawn_post(
        ipc: &TestIpc,
        request: &LocalIpcRequest,
    ) -> tokio::task::JoinHandle<(u16, serde_json::Value)> {
        let client = ipc.client.clone();
        let url = ipc.url(request.endpoint());
        let token = ipc.server.token().to_string();
        let body = serde_json::to_vec(request).expect("serialise the request");
        tokio::spawn(async move {
            let response = client
                .post(url)
                .header(IPC_TOKEN_HEADER, token)
                .body(body)
                .send()
                .await
                .expect("ipc request");
            let status = response.status().as_u16();
            let text = response.text().await.expect("response body");
            (
                status,
                serde_json::from_str::<serde_json::Value>(&text).unwrap_or(serde_json::Value::Null),
            )
        })
    }

    // -- the loopback bind and the token file ------------------------------

    #[tokio::test]
    async fn binds_only_to_loopback_and_writes_a_private_token() {
        let ipc = TestIpc::start().await;

        assert_eq!(
            ipc.server.addr().ip(),
            std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
            "the IPC server binds 127.0.0.1 only"
        );
        assert!(ipc.server.base_url().starts_with("http://127.0.0.1:"));

        let token_path = ipc.server.token_path().to_path_buf();
        let mode = std::fs::metadata(&token_path)
            .expect("the token file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, IPC_TOKEN_FILE_MODE, "the token file is 0600");
        assert_eq!(
            read_token_file(&token_path).expect("read the token"),
            ipc.server.token()
        );
        assert_eq!(ipc.server.token().len(), IPC_TOKEN_BYTES * 2);
        assert_ne!(
            generate_token().expect("token"),
            generate_token().expect("token")
        );

        let parent_mode = std::fs::metadata(token_path.parent().expect("parent"))
            .expect("the panel dir exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, PANEL_DIR_MODE, "~/.panel is 0700");

        // A token file rewritten by an older release is tightened, not trusted.
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o666))
            .expect("widen the mode");
        write_token_file(&token_path, "fresh-token").expect("rewrite the token");
        let mode = std::fs::metadata(&token_path)
            .expect("the token file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, IPC_TOKEN_FILE_MODE);
        assert_eq!(read_token_file(&token_path).expect("read"), "fresh-token");
    }

    /// P1-8: an unmanaged `pi` has no `PANEL_IPC_URL`, so the Worker publishes the port it bound in
    /// `~/.panel/ipc.addr`, beside the token and with the same mode.
    #[tokio::test]
    async fn the_bound_base_url_is_published_for_unmanaged_discovery() {
        let ipc = TestIpc::start().await;

        let addr_path = ipc.server.addr_path().to_path_buf();
        assert_eq!(
            addr_path.file_name().and_then(|name| name.to_str()),
            Some(IPC_ADDR_FILE)
        );
        assert_eq!(
            addr_path.parent(),
            ipc.server.token_path().parent(),
            "the coordinates live beside the token in ~/.panel"
        );
        let mode = std::fs::metadata(&addr_path)
            .expect("the addr file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, IPC_TOKEN_FILE_MODE, "ipc.addr is 0600 as well");
        assert_eq!(
            read_ipc_addr_file(&addr_path).expect("read the address"),
            ipc.server.base_url(),
            "the file carries the base URL a bridge can post to"
        );

        // Rewriting replaces the file atomically and keeps the mode: a wider file is never reused.
        std::fs::set_permissions(&addr_path, std::fs::Permissions::from_mode(0o666))
            .expect("widen the mode");
        write_ipc_addr_file(&addr_path, "http://127.0.0.1:41234").expect("rewrite");
        let mode = std::fs::metadata(&addr_path)
            .expect("the addr file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, IPC_TOKEN_FILE_MODE);
        assert_eq!(
            read_ipc_addr_file(&addr_path).expect("read"),
            "http://127.0.0.1:41234"
        );
    }

    #[tokio::test]
    async fn refuses_to_bind_any_non_loopback_address() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = LocalIpcConfig::new(
            dir.path().join(IPC_TOKEN_FILE),
            dir.path().join("repo"),
            dir.path().join("home"),
        )
        .with_bind_addr(SocketAddr::from(([0, 0, 0, 0], 0)));

        let error = LocalIpcServer::start(config, Arc::new(RecordingSink::default()))
            .await
            .expect_err("a wildcard bind must be refused");
        assert!(
            matches!(error, LocalIpcError::NonLoopbackBind(_)),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn rejects_a_request_without_or_with_a_wrong_token() {
        let ipc = TestIpc::start().await;
        let request = heartbeat(1, &format!("{}/services/api", ipc.repo_root.display()));

        let (status, body) = ipc.post_with_token(&request, None).await;
        assert_eq!(status, 401);
        assert_eq!(body["code"], "missing_ipc_token");
        assert_eq!(body["status"], 401);

        let (status, body) = ipc.post_with_token(&request, Some("not-the-token")).await;
        assert_eq!(status, 401);
        assert_eq!(body["code"], "invalid_ipc_token");

        let (status, _) = ipc.post(&request).await;
        assert_eq!(status, 200, "the token from ~/.panel/ipc.token is accepted");
    }

    // -- Stage 2.1 / 2.3 submissions ---------------------------------------

    #[tokio::test]
    async fn submit_explore_returns_200_with_the_scrubbed_artifact() {
        let ipc = TestIpc::start().await;
        let mut subscriber = ipc.server.subscribe();

        let facts = SanitizedRepoFacts {
            brief_id: "brief-42".to_string(),
            head_commit_sha: "c41031e".to_string(),
            public_contracts: vec![PublicContractFact {
                path: format!("{}/crates/panel-worker/src/lib.rs", ipc.repo_root.display()),
                item_kind: ContractItemKind::Struct,
                signature: "pub struct Sanitizer { .. }".to_string(),
            }],
            constraints_and_debt: vec![format!("{}/.cargo/config.toml", ipc.home_dir.display())],
        };

        let (status, body) = ipc.post(&explore_request(facts)).await;
        assert_eq!(status, 200, "body: {body}");
        assert_eq!(body["type"], "stage2_explore_accepted");
        assert_eq!(body["data"]["session_id"], SESSION_ID);
        assert_eq!(
            body["data"]["scrubbed_repo_facts"]["public_contracts"][0]["path"],
            "<REPO_ROOT>/crates/panel-worker/src/lib.rs"
        );
        assert_eq!(
            body["data"]["scrubbed_repo_facts"]["constraints_and_debt"][0],
            "<HOME>/.cargo/config.toml",
            "both the repository root and the home directory are rewritten"
        );

        let artifact = subscriber.try_recv().expect("the runner is signalled");
        match artifact {
            AcceptedStage2Artifact::Explore { accepted, .. } => {
                assert_eq!(accepted.session_id, SESSION_ID);
                assert_eq!(
                    accepted.scrubbed_repo_facts.constraints_and_debt[0],
                    "<HOME>/.cargo/config.toml"
                );
            }
            other => panic!("unexpected artifact: {other:?}"),
        }
        assert!(
            ipc.sink.events().is_empty(),
            "a Stage 2 submission is not itself a Hub event; the runner emits it"
        );
    }

    #[tokio::test]
    async fn submit_explore_rejects_a_credential_with_a_structured_422() {
        let ipc = TestIpc::start().await;
        let facts = SanitizedRepoFacts {
            brief_id: "brief-42".to_string(),
            head_commit_sha: "c41031e".to_string(),
            public_contracts: Vec::new(),
            constraints_and_debt: vec![
                "the CI runner reads AKIAIOSFODNN7EXAMPLE from the environment".to_string(),
            ],
        };

        let (status, body) = ipc.post(&explore_request(facts)).await;
        assert_eq!(status, 422);
        assert_eq!(body["type"], "violations");
        assert_eq!(body["data"]["status"], 422);
        assert_eq!(codes(&body), vec!["sanitizer.secret_detected"]);
        assert_eq!(
            field_paths(&body),
            vec!["repo_facts.constraints_and_debt[0]"]
        );
        assert_eq!(body["data"]["violations"][0]["source"], "sanitizer");
        for field in ["field_path", "code", "message", "remediation_hint"] {
            let value = body["data"]["violations"][0][field]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert!(!value.is_empty(), "a 422 violation must carry {field}");
        }
    }

    #[tokio::test]
    async fn submit_compare_reports_a_cyclic_ticket_dag_as_422() {
        let ipc = TestIpc::start().await;
        let mut report = sample_report();
        let mut first = sample_ticket("T1");
        first.depends_on = vec!["T2".to_string()];
        let mut second = sample_ticket("T2");
        second.depends_on = vec!["T1".to_string()];
        second.owned_paths = vec!["crates/panel-worker/src/hub_link.rs".to_string()];
        report.execution_plan = TicketDAGDraft {
            brief_id: "brief-42".to_string(),
            tickets: vec![first, second],
        };

        let (status, body) = ipc.post(&compare_request(report)).await;
        assert_eq!(status, 422);
        assert_eq!(codes(&body), vec!["dag.cycle_detected"]);
        assert_eq!(
            field_paths(&body),
            vec!["execution_plan.tickets[*].depends_on"]
        );
        assert_eq!(body["data"]["violations"][0]["source"], "dag");
    }

    #[tokio::test]
    async fn submit_compare_reports_report_and_sanitizer_violations_together() {
        let ipc = TestIpc::start().await;
        let mut report = sample_report();
        report.mcp_steelman_strengths = Vec::new();
        report.worker_proposal.understanding =
            "reuse the client built with sk-proj-abcdefghijklmnopqrstuvwxyz012345".to_string();
        report.synthesized_proposal.ux_or_interaction_design =
            "mirror the staging box at 10.10.2.5".to_string();

        let (status, body) = ipc.post(&compare_request(report)).await;
        assert_eq!(status, 422);

        let codes = codes(&body);
        assert!(
            codes.contains(&"report.missing_steelman_strengths".to_string()),
            "the report validator runs: {codes:?}"
        );
        assert!(
            codes.contains(&"sanitizer.secret_detected".to_string()),
            "the sanitizer runs: {codes:?}"
        );
        assert!(
            codes.contains(&"sanitizer.private_network_leak".to_string()),
            "every violation is reported at once so one repair round fixes them all: {codes:?}"
        );

        let paths = field_paths(&body);
        assert!(
            paths.contains(&"mcp_steelman_strengths".to_string()),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"worker_proposal.understanding".to_string()),
            "the field path points at the offending JSON field: {paths:?}"
        );
        assert!(
            ipc.sink.events().is_empty(),
            "a rejected submission never reaches the Hub"
        );
    }

    #[tokio::test]
    async fn submit_compare_accepts_a_valid_report() {
        let ipc = TestIpc::start().await;
        let mut subscriber = ipc.server.subscribe();

        let (status, body) = ipc.post(&compare_request(sample_report())).await;
        assert_eq!(status, 200, "body: {body}");
        assert_eq!(body["type"], "stage2_compare_accepted");
        assert_eq!(
            body["data"]["scrubbed_report"]["execution_plan"]["tickets"][0]["ticket_id"],
            "T1"
        );
        assert!(matches!(
            subscriber.try_recv().expect("signalled"),
            AcceptedStage2Artifact::Compare(_)
        ));
    }

    #[tokio::test]
    async fn a_stage2_submission_without_a_waiting_runner_is_a_503() {
        let ipc = TestIpc::start().await;

        let (status, body) = ipc.post(&compare_request(sample_report())).await;
        assert_eq!(
            status, 503,
            "an accepted artifact nobody is waiting for would be lost: {body}"
        );
        assert_eq!(body["code"], "no_artifact_subscriber");
        assert_eq!(body["status"], 503);
        let message = body["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("RunningLocalIpc::subscribe"),
            "the hint must point at the subscription the runner is missing: {message:?}"
        );
        assert!(
            !message.contains("  "),
            "the hint must not carry a broken line wrap: {message:?}"
        );

        // Once a runner subscribes the same submission succeeds.
        let mut subscriber = ipc.server.subscribe();
        let (status, _) = ipc.post(&compare_request(sample_report())).await;
        assert_eq!(status, 200);
        assert!(matches!(
            subscriber.try_recv().expect("delivered"),
            AcceptedStage2Artifact::Compare(_)
        ));
    }

    #[tokio::test]
    async fn an_endpoint_mismatch_and_a_garbled_body_are_422s() {
        let ipc = TestIpc::start().await;

        // A compare envelope posted to the explore endpoint.
        let (status, body) = ipc
            .post_body(
                LocalIpcProtocol::STAGE2_SUBMIT_EXPLORE,
                serde_json::to_vec(&compare_request(sample_report())).unwrap(),
                Some(ipc.server.token()),
            )
            .await;
        assert_eq!(status, 422);
        assert_eq!(codes(&body), vec!["ipc.endpoint_mismatch"]);

        let (status, body) = ipc
            .post_body(
                LocalIpcProtocol::STAGE2_SUBMIT_COMPARE,
                b"{\"type\":\"stage2_submit_compare\",\"data\":{}}".to_vec(),
                Some(ipc.server.token()),
            )
            .await;
        assert_eq!(status, 422);
        assert_eq!(
            body["data"]["violations"][0]["code"],
            "schema.invalid_request"
        );
        assert_eq!(body["data"]["violations"][0]["source"], "schema");
    }

    #[tokio::test]
    async fn submit_compare_reports_multiple_schema_errors_in_one_422() {
        let ipc = TestIpc::start().await;
        let mut report = serde_json::to_value(sample_report()).unwrap();
        // Introduce 3 distinct nested schema errors at once:
        // 1) reality_checks[0]: remove `assumption` and set `verdict` to an invalid variant
        let rc0 = report["reality_checks"][0].as_object_mut().unwrap();
        rc0.remove("assumption");
        rc0.insert("verdict".to_string(), serde_json::json!("confirmed"));
        // 2) execution_plan.tickets[0]: remove `ticket_id`
        report["execution_plan"]["tickets"][0]
            .as_object_mut()
            .unwrap()
            .remove("ticket_id");

        let payload = serde_json::json!({
            "type": "stage2_submit_compare",
            "data": {
                "session_id": "sess-multi",
                "brief_id": "brief-1",
                "proposal_round": 1,
                "head_commit_sha": "abc1234",
                "report": report,
            }
        });

        let (status, body) = ipc
            .post_body(
                LocalIpcProtocol::STAGE2_SUBMIT_COMPARE,
                serde_json::to_vec(&payload).unwrap(),
                Some(ipc.server.token()),
            )
            .await;
        assert_eq!(status, 422);
        let violations = body["data"]["violations"].as_array().unwrap();
        assert!(
            violations.len() >= 3,
            "expected all 3 schema violations in one response, got: {violations:#?}"
        );
        let joined = serde_json::to_string(violations).unwrap();
        assert!(
            joined.contains("assumption"),
            "missing assumption violation: {joined}"
        );
        assert!(
            joined.contains("verdict"),
            "missing verdict violation: {joined}"
        );
        assert!(
            joined.contains("ticket_id"),
            "missing ticket_id violation: {joined}"
        );
    }

    #[tokio::test]
    async fn unknown_paths_are_404_and_declared_paths_take_post_only() {
        let ipc = TestIpc::start().await;

        let response = ipc
            .client
            .post(ipc.url("/ipc/v1/nope"))
            .header(IPC_TOKEN_HEADER, ipc.server.token())
            .body(b"{}".to_vec())
            .send()
            .await
            .expect("request");
        assert_eq!(response.status().as_u16(), 404);

        let response = ipc
            .client
            .get(ipc.url(LocalIpcProtocol::TIER2_GATE_CHECK))
            .header(IPC_TOKEN_HEADER, ipc.server.token())
            .send()
            .await
            .expect("request");
        assert_eq!(response.status().as_u16(), 405);
    }

    // -- Tier 2 gate checks ------------------------------------------------

    fn ask_identity(session_id: &str, ask_id: &str) -> HumanAskIdentity {
        HumanAskIdentity {
            session_id: session_id.to_string(),
            ask_id: Some(ask_id.to_string()),
        }
    }

    fn commander_resolution(
        answer_to: Option<HumanAskIdentity>,
        option: &str,
    ) -> AttentionResolution {
        AttentionResolution {
            card_id: "card_9f3a1c2b".to_string(),
            answer_to,
            tier2_approval: None,
            resolution_kind: AttentionResolutionKind::Resolved,
            chosen_option_id: Some(option.to_string()),
            open_question_answers: Vec::new(),
            note: "extract it".to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 1_732_000_100_000,
        }
    }

    #[tokio::test]
    async fn human_ask_returns_the_commanders_resolution() {
        let ipc = TestIpc::start().await;
        let request = human_ask(
            "Should T2 reuse the glob helper?",
            "the helper normalises both",
        );
        let mut asks = ipc.server.subscribe_human_asks();

        let call = spawn_post(&ipc, &request);
        // Deterministic sync: the inbox announces the ask id, so the test never polls.
        let ask_id = asks.recv().await.expect("the ask is registered");
        assert_eq!(ipc.server.pending_human_asks(), 1);
        assert_eq!(
            ipc.sink.events().len(),
            1,
            "the ask is forwarded to the Hub before the Worker waits"
        );
        let WorkerEvent::HumanDecisionRequested(event) = &ipc.sink.events()[0] else {
            panic!("expected HumanDecisionRequested");
        };
        assert_eq!(
            event.ask_id, ask_id,
            "the card the Hub opens carries the identity this process can resolve"
        );
        assert_eq!(event.session_id, SESSION_ID);

        let resolution = commander_resolution(Some(ask_identity(SESSION_ID, &ask_id)), "extract");
        assert!(
            ipc.server.resolve_human_ask(resolution.clone()),
            "the waiting ask is resolved by the identity the card carried"
        );

        let (status, body) = call.await.expect("the ask returns");
        assert_eq!(status, 200);
        assert_eq!(body["type"], "human_answered");
        assert_eq!(body["data"]["resolution"]["chosen_option_id"], "extract");
        assert_eq!(
            body["data"]["resolution"]["answer_to"]["ask_id"], ask_id,
            "the answer names the ask it answers, so a late reply is recognisable"
        );
        assert_eq!(ipc.server.pending_human_asks(), 0);
        assert!(
            !ipc.server.resolve_human_ask(resolution),
            "a decision that arrives twice is not applied twice"
        );
    }

    /// The bug this fixes: a `DecisionReply` whose only identity is the Hub's `card_id` reached no
    /// waiter, so every ask ran out its timeout as `superseded`.
    #[tokio::test]
    async fn a_resolution_without_the_waiting_identity_is_not_applied() {
        let ipc = TestIpc::start().await;
        let mut asks = ipc.server.subscribe_human_asks();
        let call = spawn_post(&ipc, &human_ask("Reuse the helper?", "the helper exists"));
        let ask_id = asks.recv().await.expect("the ask is registered");

        assert!(
            !ipc.server
                .resolve_human_ask(commander_resolution(None, "reuse")),
            "a decision with no agent ask on it must not be delivered to a guess"
        );
        assert!(
            !ipc.server.resolve_human_ask(commander_resolution(
                Some(ask_identity("sess-someone-else", &ask_id)),
                "reuse",
            )),
            "another session's identity is not this ask"
        );
        assert!(
            !ipc.server.resolve_human_ask(commander_resolution(
                Some(ask_identity(SESSION_ID, "ask-999999")),
                "reuse",
            )),
            "a stale ask id names no waiter"
        );
        assert_eq!(
            ipc.server.pending_human_asks(),
            1,
            "the ask is still waiting after three unmatched decisions"
        );

        assert!(
            ipc.server.resolve_human_ask(commander_resolution(
                Some(ask_identity(SESSION_ID, &ask_id)),
                "reuse"
            )),
            "the ask's own identity resolves it"
        );
        let (status, _body) = call.await.expect("the ask returns");
        assert_eq!(status, 200);
        assert_eq!(ipc.server.pending_human_asks(), 0);
    }

    #[tokio::test]
    async fn two_concurrent_asks_from_one_session_are_both_answered() {
        let ipc = TestIpc::start().await;
        let mut asks = ipc.server.subscribe_human_asks();

        let first = spawn_post(&ipc, &human_ask("Reuse the helper?", "the helper exists"));
        asks.recv().await.expect("the first ask is registered");
        let second = spawn_post(&ipc, &human_ask("Extract instead?", "the helper is narrow"));
        let second_ask_id = asks.recv().await.expect("the second ask is registered");
        assert_eq!(
            ipc.server.pending_human_asks(),
            2,
            "the second ask must not overwrite the first waiter"
        );

        // The first answer names only the session (the shape a Tier 2 gate produces) and reaches the
        // session's oldest open ask; the second names its own ask id and reaches that exact waiter.
        let session_only = commander_resolution(
            Some(HumanAskIdentity {
                session_id: SESSION_ID.to_string(),
                ask_id: None,
            }),
            "reuse",
        );
        assert!(ipc.server.resolve_human_ask(session_only));
        assert!(ipc.server.resolve_human_ask(commander_resolution(
            Some(ask_identity(SESSION_ID, &second_ask_id)),
            "extract"
        )));

        let mut answered = Vec::new();
        for call in [first, second] {
            let (status, body) = call.await.expect("the ask returns");
            assert_eq!(status, 200, "body: {body}");
            answered.push(
                body["data"]["resolution"]["chosen_option_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
        answered.sort();
        assert_eq!(answered, vec!["extract", "reuse"]);
        assert_eq!(ipc.server.pending_human_asks(), 0);
    }

    #[tokio::test]
    async fn human_ask_times_out_as_superseded_when_no_decision_arrives() {
        let ipc =
            TestIpc::start_with(|config| config.with_human_ask_timeout(Duration::from_millis(40)))
                .await;

        let (status, body) = ipc
            .post(&human_ask(
                "Should T2 reuse the glob helper?",
                "the helper exists",
            ))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["resolution"]["resolution_kind"], "superseded");
        assert!(body["data"]["resolution"]["chosen_option_id"].is_null());
        assert!(
            body["data"]["resolution"]["note"]
                .as_str()
                .unwrap_or_default()
                .contains("superseded"),
            "the agent is told no decision was made: {body}"
        );
        assert_eq!(ipc.server.pending_human_asks(), 0);
    }

    #[tokio::test]
    async fn human_ask_rejects_a_recommendation_that_is_not_offered() {
        let ipc = TestIpc::start().await;
        let request = LocalIpcRequest::HumanAsk(HumanAskRequest {
            session_id: SESSION_ID.to_string(),
            client_ask_id: None,
            agent_kind: None,
            cwd: None,
            session_label: None,
            ticket_id: None,
            question: "Which way?".to_string(),
            options: vec!["reuse".to_string()],
            recommended_option: "rewrite".to_string(),
            context: String::new(),
        });

        let (status, body) = ipc.post(&request).await;
        assert_eq!(status, 422);
        assert_eq!(codes(&body), vec!["human_ask.recommended_not_offered"]);
        assert_eq!(field_paths(&body), vec!["recommended_option"]);
        assert!(ipc.sink.events().is_empty());
    }

    // -- unmanaged heartbeats ---------------------------------------------

    #[tokio::test]
    async fn unmanaged_heartbeat_is_sequenced_scrubbed_and_buffered() {
        let ipc = TestIpc::start().await;
        let cwd = format!("{}/services/api", ipc.repo_root.display());

        let (status, body) = ipc.post(&heartbeat(1, &cwd)).await;
        assert_eq!(status, 200, "body: {body}");
        assert_eq!(body["type"], "heartbeat_acknowledged");
        assert_eq!(body["data"]["session_id"], "sess-terminal");
        assert_eq!(body["data"]["acknowledged_seq_id"], 1);

        let events = ipc.sink.events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            WorkerEvent::AgentHeartbeat(heartbeat) => {
                assert_eq!(heartbeat.session_id, "sess-terminal");
                assert!(!heartbeat.managed, "a terminal session is unmanaged");
                assert_eq!(heartbeat.state, AgentRunState::Running);
                assert_eq!(
                    heartbeat.reported_at_ms, 1_732_000_000_000,
                    "the observation time is the client's, not the server's"
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let (status, body) = ipc.post(&heartbeat(2, &cwd)).await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["acknowledged_seq_id"], 2);

        let (status, body) = ipc.post(&heartbeat(2, &cwd)).await;
        assert_eq!(
            status, 422,
            "a reordered heartbeat cannot move the state back"
        );
        assert_eq!(codes(&body), vec!["heartbeat.stale_seq_id"]);
        assert_eq!(field_paths(&body), vec!["seq_id"]);
        assert_eq!(ipc.sink.events().len(), 2);
    }

    /// `cwd` is optional: an unknown directory is a silent `None`, an explicitly blank one is still
    /// malformed (`docs/adr/0008` §5).
    #[tokio::test]
    async fn a_heartbeat_without_a_known_cwd_is_accepted_and_an_empty_one_is_rejected() {
        let ipc = TestIpc::start().await;

        let (status, body) = ipc.post(&heartbeat_with_cwd(1, None)).await;
        assert_eq!(
            status, 200,
            "a bridge that cannot resolve its directory still reports the session: {body}"
        );
        let events = ipc.sink.events();
        let WorkerEvent::AgentHeartbeat(heartbeat) = &events[0] else {
            panic!("expected an AgentHeartbeat, got {:?}", events[0]);
        };
        assert_eq!(
            heartbeat.session_id, "sess-terminal",
            "the missing directory does not cost the session its heartbeat"
        );

        for blank in ["", "   "] {
            let (status, body) = ipc
                .post(&heartbeat_with_cwd(2 + blank.len() as u64, Some(blank)))
                .await;
            assert_eq!(
                status, 422,
                "a heartbeat that names a blank directory is malformed: {body}"
            );
            assert_eq!(codes(&body), vec!["heartbeat.empty_cwd"]);
            assert_eq!(field_paths(&body), vec!["cwd"]);
        }
        assert_eq!(
            ipc.sink.events().len(),
            1,
            "only the accepted heartbeat is buffered"
        );
    }

    /// A fake [`ActiveSubagentProbe`] whose verdict a test flips at runtime; it records every
    /// identity set it was asked about so tests can assert the candidate identities the gate
    /// consulted.
    #[derive(Clone, Default)]
    struct FakeActiveSubagentProbe {
        active: Arc<AtomicBool>,
        queried: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl FakeActiveSubagentProbe {
        fn set_active(&self, active: bool) {
            self.active.store(active, Ordering::SeqCst);
        }

        fn queried_identity_sets(&self) -> Vec<Vec<String>> {
            self.queried.lock().unwrap().clone()
        }
    }

    impl ActiveSubagentProbe for FakeActiveSubagentProbe {
        fn has_active_runs(&self, session_identities: &[String]) -> bool {
            self.queried
                .lock()
                .unwrap()
                .push(session_identities.to_vec());
            self.active.load(Ordering::SeqCst)
        }
    }

    /// The Pi session identity an (imaginary) bridge reports: `getSessionFile() ?? getSessionId()`.
    const PI_SESSION_FILE: &str = "/home/dev/.pi/agent/sessions/demo-gate.jsonl";

    fn gated_heartbeat(
        seq_id: u64,
        agent_session_id: Option<&str>,
        state: AgentRunState,
        turn_summary: Option<&str>,
    ) -> LocalIpcRequest {
        LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
            session_id: "pi-gate-1".to_string(),
            agent_kind: Some(panel_protocol::AgentRuntimeKind::Pi),
            pid: None,
            cwd: None,
            session_label: None,
            agent_session_id: agent_session_id.map(ToString::to_string),
            state,
            active_tool: None,
            tool_call_id: None,
            tool_started_at_ms: None,
            last_turn_duration_ms: Some(5_000),
            turn_summary: turn_summary.map(ToString::to_string),
            seq_id,
            reported_at_ms: 1_732_000_000_000 + i64::try_from(seq_id).unwrap_or(0),
        })
    }

    /// While the probe reports live detached subagent runs, an `Idle` heartbeat is pressed back to
    /// the previous active state (no idle notice, no stale `turn_summary`); once the probe says the
    /// subagents settled, the next idle heartbeat is accepted and carries the last `turn_summary`.
    #[tokio::test]
    async fn an_idle_heartbeat_with_live_subagents_is_pressed_back_to_running_until_they_settle() {
        let probe = FakeActiveSubagentProbe::default();
        probe.set_active(true);
        let ipc = TestIpc::start_with(|config| config.with_active_subagents(probe.clone())).await;

        // The session is mid-turn, then stops its turn while a detached subagent still runs.
        let (status, body) = ipc
            .post(&gated_heartbeat(
                1,
                Some(PI_SESSION_FILE),
                AgentRunState::Running,
                Some("mid-turn note"),
            ))
            .await;
        assert_eq!(status, 200, "body: {body}");

        let (idle_status, idle_body) = ipc
            .post(&gated_heartbeat(
                2,
                Some(PI_SESSION_FILE),
                AgentRunState::Idle,
                Some("final answer"),
            ))
            .await;
        assert_eq!(idle_status, 200, "idle body: {idle_body}");

        let events = ipc.sink.events();
        let WorkerEvent::AgentHeartbeat(heartbeat) = events.last().expect("a heartbeat event")
        else {
            panic!("expected an AgentHeartbeat, got {:?}", events.last());
        };
        assert_eq!(
            heartbeat.state,
            AgentRunState::Running,
            "the idle heartbeat is pressed back to the previous active state"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, WorkerEvent::UnmanagedInteractiveIdleReported(_))),
            "no idle notice while detached subagents still run"
        );
        assert!(
            probe
                .queried_identity_sets()
                .iter()
                .any(|set| set == &[PI_SESSION_FILE.to_string()]),
            "the gate probes the raw Pi session identity: {:?}",
            probe.queried_identity_sets()
        );

        // The detached subagents settle; the next idle heartbeat is accepted as idle again.
        probe.set_active(false);
        let (after_status, after_body) = ipc
            .post(&gated_heartbeat(
                3,
                Some(PI_SESSION_FILE),
                AgentRunState::Idle,
                Some("final answer"),
            ))
            .await;
        assert_eq!(after_status, 200, "body: {after_body}");

        let events = ipc.sink.events();
        let last_heartbeat = events
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::AgentHeartbeat(heartbeat) => Some(heartbeat),
                _ => None,
            })
            .next_back()
            .expect("an AgentHeartbeat event");
        assert_eq!(last_heartbeat.state, AgentRunState::Idle);
        let idle_event = events
            .iter()
            .find_map(|event| match event {
                WorkerEvent::UnmanagedInteractiveIdleReported(ev) => Some(ev),
                _ => None,
            })
            .expect("the idle notice is emitted once subagents settle");
        assert_eq!(idle_event.turn_summary.as_deref(), Some("final answer"));
        assert_eq!(idle_event.last_turn_duration_ms, 5_000);
    }

    /// A bridge that cannot resolve its Pi session identity (or a probe that answers false) leaves
    /// the idle behaviour untouched: the heartbeat passes through and the idle notice fires.
    #[tokio::test]
    async fn an_idle_heartbeat_without_a_pi_session_identity_is_never_gated() {
        let probe = FakeActiveSubagentProbe::default();
        probe.set_active(true);
        let ipc = TestIpc::start_with(|config| config.with_active_subagents(probe.clone())).await;

        let (status, body) = ipc
            .post(&gated_heartbeat(1, None, AgentRunState::Running, None))
            .await;
        assert_eq!(status, 200, "body: {body}");

        let (idle_status, idle_body) = ipc
            .post(&gated_heartbeat(
                2,
                None,
                AgentRunState::Idle,
                Some("final answer"),
            ))
            .await;
        assert_eq!(idle_status, 200, "idle body: {idle_body}");

        let events = ipc.sink.events();
        let last_heartbeat = events
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::AgentHeartbeat(heartbeat) => Some(heartbeat),
                _ => None,
            })
            .next_back()
            .expect("an AgentHeartbeat event");
        assert_eq!(
            last_heartbeat.state,
            AgentRunState::Idle,
            "without an identity to match there is nothing to gate on"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, WorkerEvent::UnmanagedInteractiveIdleReported(_))),
            "the idle notice fires exactly as before the gate existed"
        );
        assert!(
            probe.queried_identity_sets().is_empty(),
            "no candidate identities means the probe is never consulted"
        );
    }

    /// An explicitly blank `agent_session_id` is malformed, exactly like a blank `cwd`.
    #[tokio::test]
    async fn a_blank_agent_session_id_is_rejected_like_a_blank_cwd() {
        let ipc = TestIpc::start().await;

        let (status, body) = ipc
            .post(&gated_heartbeat(1, Some("   "), AgentRunState::Idle, None))
            .await;
        assert_eq!(status, 422, "body: {body}");
        assert_eq!(codes(&body), vec!["heartbeat.empty_agent_session_id"]);
        assert_eq!(field_paths(&body), vec!["agent_session_id"]);
        assert!(ipc.sink.events().is_empty());
    }

    /// The wire accepts the heartbeat with and without `agent_session_id`: old bridges keep
    /// working, and a value that is sent is preserved through deserialisation.
    #[tokio::test]
    async fn the_heartbeat_wire_accepts_requests_with_and_without_agent_session_id() {
        let ipc = TestIpc::start().await;

        let heartbeat_with_identity = serde_json::json!({
            "type": "unmanaged_heartbeat",
            "data": {
                "session_id": "pi-wire-1",
                "agent_session_id": "/home/dev/.pi/agent/sessions/wire.jsonl",
                "state": "idle",
                "active_tool": null,
                "tool_call_id": null,
                "tool_started_at_ms": null,
                "last_turn_duration_ms": null,
                "turn_summary": null,
                "seq_id": 1,
                "reported_at_ms": 1_732_000_000_000i64,
            }
        });
        let (with_status, with_body) = ipc
            .post_body(
                "/ipc/v1/unmanaged/heartbeat",
                serde_json::to_vec(&heartbeat_with_identity).unwrap(),
                Some(ipc.server.token()),
            )
            .await;
        assert_eq!(with_status, 200, "body: {with_body}");

        let mut heartbeat_without_identity = heartbeat_with_identity.clone();
        heartbeat_without_identity["data"]
            .as_object_mut()
            .expect("the payload is an object")
            .remove("agent_session_id");
        heartbeat_without_identity["data"]["seq_id"] = serde_json::json!(2);
        let (without_status, without_body) = ipc
            .post_body(
                "/ipc/v1/unmanaged/heartbeat",
                serde_json::to_vec(&heartbeat_without_identity).unwrap(),
                Some(ipc.server.token()),
            )
            .await;
        assert_eq!(without_status, 200, "body: {without_body}");

        let heartbeats = ipc
            .sink
            .events()
            .iter()
            .filter(|event| matches!(event, WorkerEvent::AgentHeartbeat(_)))
            .count();
        assert_eq!(heartbeats, 2);
    }

    #[tokio::test]
    async fn the_heartbeat_ledger_stays_bounded_and_evicts_the_oldest_session() {
        let ipc = TestIpc::start().await;

        let mut ledger = HeartbeatLedger::default();
        for index in 0..(MAX_TRACKED_HEARTBEAT_SESSIONS + 8) {
            let session_id = format!("sess-{index:04}");
            let reported_at_ms = 1_732_000_000_000 + index as i64;
            ledger
                .record(&session_id, 1, reported_at_ms)
                .expect("a fresh session is recorded");
        }

        assert_eq!(
            ledger.tracked(),
            MAX_TRACKED_HEARTBEAT_SESSIONS,
            "the ledger is capped instead of growing with every session id"
        );
        assert!(
            !ledger.last_seen.contains_key("sess-0000"),
            "the oldest session is the one evicted"
        );
        assert!(
            ledger
                .last_seen
                .contains_key(&format!("sess-{:04}", MAX_TRACKED_HEARTBEAT_SESSIONS + 7)),
            "the newest session is kept"
        );
        // A session that is still tracked keeps rejecting a rewound seq_id.
        assert!(ledger.record("sess-0008", 1, 1_732_000_100_000).is_err());
        assert_eq!(ipc.server.tracked_heartbeat_sessions(), 0);
    }

    #[test]
    fn tokens_are_compared_in_full() {
        let expected = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(tokens_match(expected, expected));
        assert!(!tokens_match("", expected));
        assert!(
            !tokens_match(&expected[..expected.len() - 1], expected),
            "a prefix is not a match"
        );
        assert!(
            !tokens_match(&format!("{expected}0"), expected),
            "a longer token is not a match"
        );
        let mut tampered = expected.to_string();
        tampered.replace_range(63..64, "e");
        assert!(!tokens_match(&tampered, expected), "one byte differs");
    }

    #[tokio::test]
    async fn unmanaged_heartbeat_sanitizes_the_submitted_payload() {
        let ipc = TestIpc::start().await;

        // An absolute in-repo directory is normalized (and therefore accepted and forwarded), while a
        // private-network fingerprint is rejected before anything reaches the Hub.
        let cwd = format!("{}/services/api", ipc.repo_root.display());
        let (status, body) = ipc.post(&heartbeat(1, &cwd)).await;
        assert_eq!(status, 200, "a plain in-repo cwd is accepted: {body}");

        let (status, body) = ipc
            .post(&heartbeat(2, "http://10.10.2.5/services/api"))
            .await;
        assert_eq!(
            status, 422,
            "a private-network cwd must not reach the outbound queue: {body}"
        );
        assert_eq!(codes(&body), vec!["sanitizer.private_network_leak"]);
        assert_eq!(field_paths(&body), vec!["cwd"]);
        assert_eq!(
            ipc.sink.events().len(),
            1,
            "only the accepted heartbeat is buffered"
        );
    }

    /// The Fleet Monitor's directory column is fed from `AgentHeartbeatEvent.cwd` — but only with a
    /// path the sanitizer actually rewrote. An out-of-tree directory is dropped rather than shipped
    /// verbatim, because `scrub_str` only knows the bound `repo_root` and `home_dir`.
    #[tokio::test]
    async fn a_heartbeat_forwards_only_a_directory_the_sanitizer_normalized() {
        let ipc = TestIpc::start().await;

        let in_repo = format!("{}/services/api", ipc.repo_root.display());
        let (status, body) = ipc.post(&heartbeat(1, &in_repo)).await;
        assert_eq!(status, 200, "{body}");
        let in_home = format!("{}/notes", ipc.home_dir.display());
        let (status, body) = ipc.post(&heartbeat(2, &in_home)).await;
        assert_eq!(status, 200, "{body}");
        // A real WSL terminal directory: nothing under this repository, so nothing safe to forward.
        let (status, body) = ipc.post(&heartbeat(3, "/mnt/c/Users/alice/proj")).await;
        assert_eq!(status, 200, "the session is still reported: {body}");

        let forwarded: Vec<Option<String>> = ipc
            .sink
            .events()
            .iter()
            .map(|event| match event {
                WorkerEvent::AgentHeartbeat(heartbeat) => heartbeat.cwd.clone(),
                other => panic!("expected AgentHeartbeat, got {other:?}"),
            })
            .collect();
        assert_eq!(
            forwarded,
            vec![
                Some("<REPO_ROOT>/services/api".to_string()),
                Some("<HOME>/notes".to_string()),
                Some("<EXTERNAL>/proj".to_string()),
            ],
            "bound repo -> <REPO_ROOT>, home -> <HOME>, external -> <EXTERNAL>"
        );
    }

    #[tokio::test]
    async fn a_broken_outbound_queue_is_a_503_not_a_silent_success() {
        let ipc = TestIpc::start().await;
        ipc.sink.break_queue();

        let (status, body) = ipc.post(&heartbeat(1, "<REPO_ROOT>")).await;
        assert_eq!(status, 503);
        assert_eq!(body["code"], "outbound_queue_unavailable");
    }

    #[test]
    fn the_default_token_path_lives_in_the_panel_home() {
        let panel_dir = crate::panel_home_dir_from(Some(std::ffi::OsString::from("/home/dev")))
            .expect("a HOME yields the panel directory");
        assert!(
            crate::panel_home_dir_from(None).is_none(),
            "a HOME-less process has no panel directory to offer"
        );

        let config =
            LocalIpcConfig::with_default_token_path_in(Some(panel_dir), "/repo", "/home/dev")
                .expect("a panel directory yields the default token path");
        assert_eq!(
            config.token_path,
            PathBuf::from("/home/dev/.panel").join(IPC_TOKEN_FILE)
        );
        assert!(
            config.token_path.ends_with(".panel/ipc.token"),
            "the token lives in ~/.panel, got {:?}",
            config.token_path
        );
        assert_eq!(config.sanitizer.config().repo_root, PathBuf::from("/repo"));
        assert!(
            LocalIpcConfig::with_default_token_path_in(None, "/repo", "/home/dev").is_none(),
            "without a HOME there is nowhere private to write the token"
        );
        assert_eq!(
            config.bind_addr.ip(),
            std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
            "the default bind is loopback"
        );
        assert_eq!(config.human_ask_timeout, None);
        assert_eq!(
            config.addr_path,
            PathBuf::from("/home/dev/.panel").join(IPC_ADDR_FILE),
            "the discovery file sits beside the token"
        );
    }

    #[tokio::test]
    async fn buffered_events_land_in_the_hub_link_wal_queue() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo_root = dir.path().join("repo");
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&repo_root).expect("repo dir");
        std::fs::create_dir_all(&home_dir).expect("home dir");

        // A real hub_link: nothing is listening, so the event must only reach the WAL queue.
        let link = Arc::new(
            HubLink::new(
                HubLinkConfig::new(
                    "https://127.0.0.1:1",
                    "worker-7",
                    "node-token-7",
                    dir.path().join(crate::hub_link::STATE_DB_FILE),
                )
                .with_proxy(crate::hub_link::ProxyConfig::Disabled),
            )
            .expect("hub link"),
        );
        let sink: Arc<dyn OutboundEventSink> = link.clone();

        let server = LocalIpcServer::start(
            LocalIpcConfig::new(
                dir.path().join("panel").join(IPC_TOKEN_FILE),
                repo_root.clone(),
                home_dir.clone(),
            ),
            sink,
        )
        .await
        .expect("start the IPC server");

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let response = client
            .post(format!(
                "{}{}",
                server.base_url(),
                LocalIpcProtocol::UNMANAGED_HEARTBEAT
            ))
            .header(IPC_TOKEN_HEADER, server.token())
            .json(&heartbeat(
                1,
                &format!("{}/services/api", repo_root.display()),
            ))
            .send()
            .await
            .expect("heartbeat");
        assert_eq!(response.status().as_u16(), 200);

        assert_eq!(
            link.pending_len().expect("pending"),
            1,
            "local_ipc hands the sanitized event to hub_link's durable queue"
        );
        assert_eq!(link.highest_assigned_seq_id().expect("assigned"), 1);
        assert_eq!(link.last_ack_seq_id().expect("ack"), 0);

        server.shutdown().await;
    }

    // -- the pure pieces ---------------------------------------------------

    #[tokio::test]
    async fn submit_explore_scrubs_and_forwards_open_question_recommended_and_domain_doc_draft() {
        let ipc = TestIpc::start().await;
        let mut subscriber = ipc.server.subscribe();
        let repo_root = ipc.repo_root.display().to_string();

        let request = LocalIpcRequest::Stage2SubmitExplore(Stage2ExploreSubmitRequest {
            session_id: SESSION_ID.to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 1,
            head_commit_sha: "c41031e".to_string(),
            repo_facts: SanitizedRepoFacts {
                brief_id: "brief-42".to_string(),
                head_commit_sha: "c41031e".to_string(),
                public_contracts: vec![],
                constraints_and_debt: vec![],
            },
            worker_proposal: sample_proposal(),
            grill_questions: vec![panel_protocol::OpenQuestion {
                question_id: "q1".to_string(),
                question: "Which path?".to_string(),
                options: vec!["A".to_string(), "B".to_string()],
                mandatory: true,
                answer: None,
                recommended: Some(format!("Use {repo_root}/GLOSSARY.md")),
                allow_custom_answer: true,
            }],
            exposed_files: vec![],
            domain_doc_draft: Some(DomainDocDraft {
                glossary_updates: vec![panel_protocol::GlossaryEntryDraft {
                    term: "Spec Query".to_string(),
                    definition: format!("Reads {repo_root}/.scratch/brief-42/spec.md"),
                    section: None,
                }],
                adr_drafts: vec![panel_protocol::AdrDraft {
                    filename: "0016-spec-query.md".to_string(),
                    title: "ADR 0016".to_string(),
                    status: "proposed".to_string(),
                    context: format!("See {repo_root}/docs/adr/"),
                    decision: "Run stateless pi.".to_string(),
                    consequences: vec![],
                }],
            }),
        });

        let (status, _) = ipc.post(&request).await;
        assert_eq!(status, 200);

        match subscriber.try_recv().expect("accepted") {
            AcceptedStage2Artifact::Explore {
                accepted,
                domain_doc_draft,
            } => {
                assert_eq!(
                    accepted.scrubbed_grill_questions[0].recommended.as_deref(),
                    Some("Use <REPO_ROOT>/GLOSSARY.md")
                );
                let draft = domain_doc_draft.expect("forwarded domain_doc_draft");
                assert_eq!(
                    draft.glossary_updates[0].definition,
                    "Reads <REPO_ROOT>/.scratch/brief-42/spec.md"
                );
                assert_eq!(draft.adr_drafts[0].context, "See <REPO_ROOT>/docs/adr/");
            }
            other => panic!("unexpected artifact: {other:?}"),
        }
    }

    #[tokio::test]
    async fn submit_explore_rejects_secret_in_recommended_and_traversal_in_adr_filename() {
        let ipc = TestIpc::start().await;
        let _subscriber = ipc.server.subscribe();

        let request = LocalIpcRequest::Stage2SubmitExplore(Stage2ExploreSubmitRequest {
            session_id: SESSION_ID.to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 1,
            head_commit_sha: "c41031e".to_string(),
            repo_facts: SanitizedRepoFacts {
                brief_id: "brief-42".to_string(),
                head_commit_sha: "c41031e".to_string(),
                public_contracts: vec![],
                constraints_and_debt: vec![],
            },
            worker_proposal: sample_proposal(),
            grill_questions: vec![panel_protocol::OpenQuestion {
                question_id: "q1".to_string(),
                question: "Which token?".to_string(),
                options: vec!["A".to_string()],
                mandatory: true,
                answer: None,
                recommended: Some("ghp_1234567890abcdef1234567890abcdef1234".to_string()),
                allow_custom_answer: false,
            }],
            exposed_files: vec![],
            domain_doc_draft: Some(DomainDocDraft {
                glossary_updates: vec![],
                adr_drafts: vec![panel_protocol::AdrDraft {
                    filename: "../escape.md".to_string(),
                    title: "Bad".to_string(),
                    status: "proposed".to_string(),
                    context: "10.0.0.1".to_string(),
                    decision: "No".to_string(),
                    consequences: vec![],
                }],
            }),
        });

        let (status, body) = ipc.post(&request).await;
        assert_eq!(status, 422, "expected 422, got {body}");
        let violations = body["data"]["violations"].as_array().expect("violations");
        assert!(
            violations
                .iter()
                .any(|v| v["code"] == "stage2.invalid_adr_filename"),
            "expected invalid_adr_filename in {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|v| v["code"] == "sanitizer.secret_detected"),
            "expected secret_detected in {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|v| v["code"] == "sanitizer.private_network_leak"),
            "expected private_network_leak in {violations:?}"
        );
    }

    #[tokio::test]
    async fn compare_normalizes_checkout_paths_before_validation_and_routes_per_session_sanitizer()
    {
        let ipc = TestIpc::start().await;
        let mut accepted_rx = ipc.server.subscribe();

        // Register a second project with its own repo_root, worktrees_dir, and snapshot checkout.
        let proj2_repo = ipc._dir.path().join("proj2");
        let worktrees_dir = ipc._dir.path().join("custom-wt");
        let snapshot_dir = worktrees_dir
            .join("proj-2")
            .join("brief-2-stage2-compare-r1");
        std::fs::create_dir_all(&proj2_repo).unwrap();
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        let session_sanitizer = Sanitizer::new(
            crate::sanitizer::SanitizerConfig::new(&proj2_repo, &ipc.home_dir)
                .with_worktrees_dir(&worktrees_dir)
                .with_active_worktree(&snapshot_dir)
                .with_enabled(true),
        );
        ipc.server
            .register_session_sanitizer("sess-proj2", session_sanitizer);

        // Submit raw checkout path in reality_checks[0].code_reference and rejected_from_mcp[0].
        // Before normalization, this does NOT start with `<REPO_ROOT>/`; normalizing first must make
        // `ComparisonReport::validate()` pass!
        let raw_ref = format!("{}/src/lib.rs:42", snapshot_dir.display());
        let mut report = sample_report();
        report.brief_id = "brief-2".to_string();
        report.execution_plan.brief_id = "brief-2".to_string();
        report.reality_checks[0].code_reference = raw_ref.clone();
        report.rejected_from_mcp[0].code_reference = raw_ref;

        let req = LocalIpcRequest::Stage2SubmitCompare(Stage2CompareSubmitRequest {
            session_id: "sess-proj2".to_string(),
            brief_id: "brief-2".to_string(),
            proposal_round: 1,
            head_commit_sha: "c41031e".to_string(),
            report,
        });
        let (status, body) = ipc.post(&req).await;
        assert_eq!(
            status, 200,
            "expected 200 after pre-validate L2 norm, got {body}"
        );

        let artifact = accepted_rx.try_recv().expect("accepted artifact");
        let AcceptedStage2Artifact::Compare(accepted) = artifact else {
            panic!("expected Compare");
        };
        assert_eq!(
            accepted.scrubbed_report.reality_checks[0].code_reference,
            "<REPO_ROOT>/src/lib.rs:42"
        );
        assert_eq!(
            accepted.scrubbed_report.rejected_from_mcp[0].code_reference,
            "<REPO_ROOT>/src/lib.rs:42"
        );
    }

    #[tokio::test]
    async fn human_ask_with_no_timeout_stays_open_until_cancelled_or_resolved() {
        let ipc = TestIpc::start().await;
        assert_eq!(ipc.server.pending_human_asks(), 0);
        assert!(!ipc.server.has_open_human_ask("sess-unbounded"));

        let mut asks = ipc.server.subscribe_human_asks();
        let client = reqwest::Client::new();
        let url = format!("{}/ipc/v1/human/ask", ipc.server.base_url());
        let token = ipc.server.token().to_string();
        let req = LocalIpcRequest::HumanAsk(HumanAskRequest {
            session_id: "sess-unbounded".to_string(),
            client_ask_id: None,
            agent_kind: None,
            cwd: None,
            session_label: None,
            ticket_id: None,
            question: "Proceed?".to_string(),
            options: vec!["yes".to_string(), "no".to_string()],
            recommended_option: "yes".to_string(),
            context: "waiting indefinitely".to_string(),
        });

        let handle = tokio::spawn(async move {
            client
                .post(&url)
                .header(IPC_TOKEN_HEADER, token)
                .json(&req)
                .send()
                .await
                .unwrap()
                .json::<LocalIpcResponse>()
                .await
                .unwrap()
        });

        let _ask_id = tokio::time::timeout(Duration::from_secs(2), asks.recv())
            .await
            .expect("ask registered")
            .expect("ask id");
        assert!(ipc.server.has_open_human_ask("sess-unbounded"));

        // Remains open past a short sleep without timing out.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(ipc.server.has_open_human_ask("sess-unbounded"));
        assert!(!handle.is_finished());

        // Cancelling wakes the parked request with Superseded.
        assert_eq!(ipc.server.cancel_session_asks("sess-unbounded"), 1);
        assert!(!ipc.server.has_open_human_ask("sess-unbounded"));
        let resp = handle.await.unwrap();
        let LocalIpcResponse::HumanAnswered(ans) = resp else {
            panic!("expected HumanAnswered, got {resp:?}");
        };
        assert_eq!(
            ans.resolution.resolution_kind,
            AttentionResolutionKind::Superseded
        );
    }

    #[tokio::test]
    async fn idle_heartbeat_redacts_in_place_without_422_while_notify_still_rejects() {
        let ipc = TestIpc::start().await;

        let mut impl_lines = vec!["fn helper() {".to_string()];
        for i in 0..20 {
            impl_lines.push(format!("    if x == {i} {{ return; }}"));
        }
        impl_lines.push("}".to_string());
        let huge_prefix = "P".repeat(17_000);
        let raw_summary = format!(
            "{huge_prefix}\nRead {}/src/lib.rs with sk-1234567890abcdef123456 on 192.168.10.5.\n{}\nShould I proceed with plan A?",
            ipc.repo_root.display(),
            impl_lines.join("\n")
        );

        let (idle_status, idle_body) = ipc
            .post(&LocalIpcRequest::UnmanagedHeartbeat(
                UnmanagedHeartbeatRequest {
                    session_id: "pi-unm-1".to_string(),
                    agent_kind: Some(panel_protocol::AgentRuntimeKind::Pi),
                    pid: None,
                    cwd: None,
                    session_label: None,
                    agent_session_id: None,
                    state: AgentRunState::Idle,
                    active_tool: None,
                    tool_call_id: None,
                    tool_started_at_ms: None,
                    last_turn_duration_ms: None,
                    turn_summary: Some(raw_summary),
                    seq_id: 1,
                    reported_at_ms: 1_732_000_000_000,
                },
            ))
            .await;
        assert_eq!(idle_status, 200, "idle body: {idle_body}");
        let events = ipc.sink.events();
        let idle_event = events
            .iter()
            .find_map(|event| match event {
                WorkerEvent::UnmanagedInteractiveIdleReported(ev) => Some(ev),
                _ => None,
            })
            .expect("UnmanagedInteractiveIdleReported emitted");
        let summary = idle_event.turn_summary.as_deref().expect("turn_summary");
        assert!(summary.len() <= 16_384);
        assert!(summary.contains("[REDACTED_SECRET]"));
        assert!(summary.contains("[REDACTED_ADDR]"));
        assert!(summary.contains("[REDACTED_CODE_BLOCK:"));
        assert!(summary.ends_with("Should I proceed with plan A?"));

        // Notify still rejects L1/L2/L3 violations with 422.
        let (notify_status, _) = ipc
            .post(&LocalIpcRequest::UnmanagedNotify(UnmanagedNotifyRequest {
                session_id: "pi-unm-1".to_string(),
                agent_kind: Some(panel_protocol::AgentRuntimeKind::Pi),
                cwd: None,
                session_label: None,
                title: "Leak".to_string(),
                message: "Key sk-1234567890abcdef123456".to_string(),
                reported_at_ms: None,
            }))
            .await;
        assert_eq!(notify_status, 422);
    }

    #[tokio::test]
    async fn unmanaged_pi_input_queue_wakes_poll_in_fifo_order_and_purges_on_end() {
        let ipc = TestIpc::start().await;

        // Register an active unmanaged `pi` session via heartbeat.
        let (hb_status, hb_body) = ipc
            .post(&LocalIpcRequest::UnmanagedHeartbeat(
                UnmanagedHeartbeatRequest {
                    session_id: "pi-poll-1".to_string(),
                    agent_kind: Some(panel_protocol::AgentRuntimeKind::Pi),
                    pid: None,
                    cwd: None,
                    session_label: None,
                    agent_session_id: None,
                    state: AgentRunState::Idle,
                    active_tool: None,
                    tool_call_id: None,
                    tool_started_at_ms: None,
                    last_turn_duration_ms: None,
                    turn_summary: None,
                    seq_id: 1,
                    reported_at_ms: 1_732_000_000_000,
                },
            ))
            .await;
        assert_eq!(hb_status, 200, "hb body: {hb_body}");

        // Start a long poll in the background.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!(
            "{}{}",
            ipc.server.base_url(),
            LocalIpcProtocol::UNMANAGED_POLL_INPUT
        );
        let token = ipc.server.token().to_string();
        let poll_task = tokio::spawn(async move {
            client
                .post(url)
                .header(IPC_TOKEN_HEADER, token)
                .json(&LocalIpcRequest::UnmanagedPollInput(
                    UnmanagedPollInputRequest {
                        session_id: "pi-poll-1".to_string(),
                        wait_ms: Some(5000),
                    },
                ))
                .send()
                .await
                .unwrap()
                .json::<LocalIpcResponse>()
                .await
                .unwrap()
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(ipc
            .server
            .enqueue_unmanaged_pi_input("pi-poll-1", "First reply".to_string()));
        assert!(ipc
            .server
            .enqueue_unmanaged_pi_input("pi-poll-1", "Second reply".to_string()));

        let resp = tokio::time::timeout(Duration::from_secs(2), poll_task)
            .await
            .expect("poll woke up")
            .unwrap();
        let LocalIpcResponse::UnmanagedInputBatch(batch) = resp else {
            panic!("expected UnmanagedInputBatch, got {resp:?}");
        };
        assert_eq!(batch.session_id, "pi-poll-1");
        assert_eq!(batch.messages, vec!["First reply", "Second reply"]);

        // Queue another message, then end the session; unread queue must be purged.
        assert!(ipc
            .server
            .enqueue_unmanaged_pi_input("pi-poll-1", "Stale reply".to_string()));
        let (end_status, _) = ipc
            .post(&LocalIpcRequest::UnmanagedHeartbeat(
                UnmanagedHeartbeatRequest {
                    session_id: "pi-poll-1".to_string(),
                    agent_kind: Some(panel_protocol::AgentRuntimeKind::Pi),
                    pid: None,
                    cwd: None,
                    session_label: None,
                    agent_session_id: None,
                    state: AgentRunState::Completed,
                    active_tool: None,
                    tool_call_id: None,
                    tool_started_at_ms: None,
                    last_turn_duration_ms: None,
                    turn_summary: None,
                    seq_id: 2,
                    reported_at_ms: 1_732_000_005_000,
                },
            ))
            .await;
        assert_eq!(end_status, 200);

        let (after_status, after_val) = ipc
            .post(&LocalIpcRequest::UnmanagedPollInput(
                UnmanagedPollInputRequest {
                    session_id: "pi-poll-1".to_string(),
                    wait_ms: Some(0),
                },
            ))
            .await;
        assert_eq!(after_status, 200);
        let after_end: LocalIpcResponse = serde_json::from_value(after_val).unwrap();
        let LocalIpcResponse::UnmanagedInputBatch(after_batch) = after_end else {
            panic!("expected UnmanagedInputBatch, got {after_end:?}");
        };
        assert!(after_batch.messages.is_empty());
    }
}
