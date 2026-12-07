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

use std::collections::HashMap;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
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
    AgentHeartbeatEvent, AttentionResolution, AttentionResolutionKind, HeartbeatAcknowledged,
    HumanAskAnswer, HumanAskIdentity, HumanAskRequest, HumanDecisionRequestedEvent,
    IpcValidationErrorResponse, LocalIpcProtocol, LocalIpcRequest, LocalIpcResponse,
    SanitizedRepoFacts, Stage2CompareAccepted, Stage2CompareSubmitRequest, Stage2ExploreAccepted,
    Stage2ExploreSubmitRequest, Tier2ApprovalRequestedEvent, Tier2ApprovalTarget,
    Tier2GateCheckRequest, Tier2GateDecision, UnmanagedHeartbeatRequest, ViolationEntry,
    ViolationSource, WorkerEvent, WorkerEventEnvelope,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot};

pub use panel_protocol::Tier2Decision;

pub use panel_protocol::IPC_TOKEN_HEADER;

use crate::hub_link::{HubLinkError, OutboundEventSink};
use crate::sanitizer::{Sanitizer, SanitizerError};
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

/// How long `POST /ipc/v1/tier2/gate-check` holds the live `tool_call` open for the Commander.
pub const DEFAULT_TIER2_GATE_TIMEOUT: Duration = Duration::from_secs(600);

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
// Tier 2 policy
// ---------------------------------------------------------------------------

/// The deterministic Tier 2 policy consulted from the bridge's `tool_call` hook.
///
/// Both lists are matched against one canonical form per operation (`operation_form`), so the
/// spelling an agent types cannot sidestep a pattern: git's global flags (`git -C . push`), `rm`'s
/// reordered or long flags (`rm -Rf /`, `rm --recursive --force /`), and a command hidden inside a
/// shell wrapper (`sh -c '…'`, `eval '…'`, `python3 -c '…'`, `node -e '…'`) all grade like the plain
/// spelling.
///
/// Every rule is a fixed pattern list, never a model call: the gate has to answer inside the
/// agent's turn. The one input beyond the request and these lists is the Commander's one-shot
/// approvals ([`Tier2Approvals`]), and it can only ever turn an `await_human_approval` into an
/// `allow` once, for the operation that was approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier2Policy {
    /// Command substrings that may only run with an explicit Commander approval.
    pub approval_commands: Vec<String>,
    /// Command substrings that are never allowed, approval or not.
    pub forbidden_commands: Vec<String>,
}

impl Default for Tier2Policy {
    fn default() -> Self {
        Self {
            approval_commands: [
                "git push",
                "git reset --hard",
                "git checkout",
                "git switch",
                "git worktree",
                "git remote",
                "git config",
                "git tag -d",
                ".git/config",
                "curl ",
                "wget ",
                "ssh ",
                "scp ",
                "rsync ",
                "nc ",
                "ncat ",
            ]
            .iter()
            .map(|pattern| (*pattern).to_string())
            .collect(),
            forbidden_commands: ["rm -rf /", "rm -rf ~", "sudo ", "mkfs", "chmod 777 /"]
                .iter()
                .map(|pattern| (*pattern).to_string())
                .collect(),
        }
    }
}

impl Tier2Policy {
    /// A policy with no rules at all; only the `owned_paths` boundary still applies.
    pub fn permissive() -> Self {
        Self {
            approval_commands: Vec::new(),
            forbidden_commands: Vec::new(),
        }
    }

    /// The verdict for one pre-execution gate check, with the Commander's one-shot approvals applied.
    ///
    /// The pattern lists are fixed, so the same request produces the same verdict — except when the
    /// Commander has already allowed **that exact operation for that ticket**, in which case the grant
    /// is spent here and the verdict is `allow`. That is what makes an approval executable *after*
    /// the fact: a gate that timed out (or a Worker that restarted) has already refused the call, so
    /// the Commander's decision reaches the Worker on the resolution that resumes the ticket and the
    /// resumed session re-issues the identical command
    /// (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). The primary path does not need this
    /// ledger at all: `POST /ipc/v1/tier2/gate-check` blocks in place and answers `allow` directly
    /// (`docs/adr/0013-…`). Every other command, and the same command a second time, still gates.
    ///
    /// The forbidden list is consulted first: a grant can only ever be issued for a command that
    /// needed approval, so a pattern that is never allowed stays blocked even if it appears in the
    /// same command line as an approved one.
    pub fn evaluate(
        &self,
        request: &Tier2GateCheckRequest,
        approvals: &Tier2Approvals,
    ) -> Tier2Verdict {
        let tool = request.tool_name.trim().to_ascii_lowercase();
        let target = request.target.trim();

        if SHELL_TOOLS.contains(&tool.as_str()) {
            // One form for the pattern match, the reason and the grant key. `normalize_command`
            // drops shell quoting and collapses whitespace; `operation_form` goes one step further
            // and rewrites the spellings that mean the same operation — `git -C . push`,
            // `git --no-pager reset --hard`, `git --git-dir=… checkout`, `rm -Rf /`, `rm -fr /`,
            // `rm --recursive --force /`. Without that normalization a re-typed command sidesteps the
            // patterns *and* the approval they granted.
            //
            // Normalization happens exactly once, here: the grant key is built from the form passed
            // down, so an escaped character (`\`, `"`) cannot be eaten by a second pass.
            let command = normalize_command(target);
            let operation = operation_form(&command);
            if let Some(pattern) = self
                .forbidden_commands
                .iter()
                .find(|pattern| operation.contains(pattern.as_str()))
            {
                return Tier2Verdict::blocked(format!(
                    "the command matches the forbidden Tier 2 pattern {pattern:?}; it is never allowed"
                ));
            }
            if let Some(pattern) = self
                .approval_commands
                .iter()
                .find(|pattern| operation.contains(pattern.as_str()))
            {
                let ticket_id = request.ticket_id.as_deref().unwrap_or(UNBOUND_TICKET);
                if approvals.consume(request.brief_id.as_deref(), ticket_id, &tool, &operation) {
                    return Tier2Verdict::allowed(format!(
                        "the Commander allowed `{command}` once for ticket `{ticket_id}` (Tier 2 pattern {pattern:?}); this gate check spends that approval"
                    ));
                }
                return Tier2Verdict::await_human(format!(
                    "the command matches the Tier 2 pattern {pattern:?} and needs Commander approval"
                ));
            }
            return Tier2Verdict::allowed("the command matches no Tier 2 pattern");
        }

        if WRITE_TOOLS.contains(&tool.as_str()) {
            if request.owned_paths.is_empty() {
                return Tier2Verdict::blocked(format!(
                    "{tool} would write {target:?} but the session declared no owned_paths"
                ));
            }
            if !crate::owned_paths::path_is_owned(&request.owned_paths, target) {
                return Tier2Verdict::blocked(format!(
                    "{target:?} is outside the ticket's owned_paths ({}); Phase A would reject it",
                    request.owned_paths.join(", ")
                ));
            }
            return Tier2Verdict::allowed(format!("{target:?} is inside the ticket's owned_paths"));
        }

        Tier2Verdict::allowed(format!("{tool} is not a write or shell tool"))
    }
}

/// One Tier 2 verdict: the decision wire value plus the reason handed back to the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier2Verdict {
    /// What the bridge must do.
    pub decision: Tier2Decision,
    /// Why, phrased so the agent can rephrase or stop.
    pub reason: String,
}

impl Tier2Verdict {
    fn allowed(reason: impl Into<String>) -> Self {
        Self {
            decision: Tier2Decision::Allow,
            reason: reason.into(),
        }
    }

    fn blocked(reason: impl Into<String>) -> Self {
        Self {
            decision: Tier2Decision::Block,
            reason: reason.into(),
        }
    }

    fn await_human(reason: impl Into<String>) -> Self {
        Self {
            decision: Tier2Decision::AwaitHumanApproval,
            reason: reason.into(),
        }
    }

    /// True when the Commander must be asked before the operation may run.
    pub fn needs_approval(&self) -> bool {
        self.decision == Tier2Decision::AwaitHumanApproval
    }
}

/// The Commander's one-shot Tier 2 approvals, keyed by
/// `(brief_id, ticket_id, tool_name, normalized command)`.
///
/// This ledger is the **fallback**, not the primary path. A gate that blocks in place answers from the
/// Commander's `DecisionReply` directly (`docs/adr/0013-…`), so a grant only has to be spent when that
/// wait expired or the Worker restarted before an answer arrived: the approval then travels on the
/// resolution the Hub resumes the ticket with
/// ([`panel_protocol::domain::AttentionResolution::tier2_approval`],
/// `docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). Holding the grants beside the loopback
/// surface the gate is consulted through is what makes that late approval executable: the resumed
/// session re-issues the identical command, this ledger answers it `allow` once, and any other
/// command — or the same command a second time — still gates. It is a `Mutex` over a `BTreeMap` because a directive
/// and a gate check are two tasks racing for one ticket, and a grant must never be spendable twice.
#[derive(Debug, Default)]
pub struct Tier2Approvals {
    grants: Mutex<std::collections::BTreeMap<(String, String, String, String), ()>>,
}

impl Tier2Approvals {
    /// Records `target` as approved once, replacing an unspent grant of the same operation.
    ///
    /// Returns `true` when this is a new grant, so a caller can tell a first approval from a duplicate
    /// directive without reading the ledger's size.
    pub fn grant(&self, target: &Tier2ApprovalTarget) -> bool {
        let operation = operation_form(&normalize_command(&target.target));
        self.lock()
            .insert(
                tier2_grant_key(
                    target.brief_id.as_deref(),
                    &target.ticket_id,
                    &target.tool_name,
                    &operation,
                ),
                (),
            )
            .is_none()
    }

    /// Spends the grant for one gate check, if the Commander issued one for exactly this operation.
    ///
    /// `operation` is already in [`operation_form`]: normalizing twice here was the bug that made an
    /// approved command unfindable when it carried an escaped character, because the second pass ate
    /// the backslash the first pass had preserved.
    fn consume(
        &self,
        brief_id: Option<&str>,
        ticket_id: &str,
        tool_name: &str,
        operation: &str,
    ) -> bool {
        self.lock()
            .remove(&tier2_grant_key(brief_id, ticket_id, tool_name, operation))
            .is_some()
    }

    /// How many approvals are outstanding; the daemon's diagnostics and the gate's tests read it.
    pub fn pending(&self) -> usize {
        self.lock().len()
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<(String, String, String, String), ()>>
    {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The identity a Tier 2 approval is spent against: its brief, its ticket, and the operation.
///
/// The operation is the tool name (lower-cased) plus the command in [`operation_form`] — the same form
/// the policy matches patterns against, so an approval cannot be granted for one spelling of a
/// command and spent on another. `brief_id` scopes the grant to one requirement: two concurrent briefs
/// that happen to declare the same `ticket_id` must never share an approval
/// (`docs/adr/0011-…`, `docs/adr/0013-…`).
fn tier2_grant_key(
    brief_id: Option<&str>,
    ticket_id: &str,
    tool_name: &str,
    operation: &str,
) -> (String, String, String, String) {
    (
        brief_id.unwrap_or_default().to_string(),
        ticket_id.to_string(),
        tool_name.trim().to_ascii_lowercase(),
        operation.to_string(),
    )
}

/// A command line in the form the Tier 2 gate compares patterns against and keys grants by.
///
/// A command line is re-typed by an agent and reaches the gate as typed, so one operation has many
/// spellings: `git push`, `git   push`, `git\tpush`, `git\ push` and `git "push"` are all the same
/// push. The gate therefore drops shell quoting — quote characters and backslashes, keeping a
/// backslash-escaped space as a space — and collapses every whitespace run to one space, so the
/// pattern match, the reason and the grant key all see one form.
///
/// Dropping quoting can only make the match *less* precise (a quoted `'rm -rf /'` inside an `echo`
/// is gated too), which is the fail-closed direction: over-asking the Commander, never under-asking.
///
/// `packages/pi-panel-bridge/src/tool-call-guard.ts::normalizeCommand` is this same function, and
/// its test asserts the same fixture table. The bridge decides only *whether to ask* and the Worker
/// decides the answer, so the two must agree on what counts as the same command — otherwise the
/// bridge gates a spelling the Worker grades `allow` and no card is ever opened.
fn normalize_command(target: &str) -> String {
    let mut unquoted = String::with_capacity(target.len());
    let mut escaped = false;
    for ch in target.chars() {
        if escaped {
            unquoted.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' | '\'' => {}
            ch => unquoted.push(ch),
        }
    }
    unquoted.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `git` global options that sit between `git` and the subcommand without changing the operation.
const GIT_GLOBAL_FLAGS: &[&str] = &[
    "-p",
    "--paginate",
    "--no-pager",
    "--bare",
    "--no-replace-objects",
    "--literal-pathspecs",
    "--no-optional-locks",
    "--no-advice",
];

/// `git` global options that consume the following token as their value.
const GIT_GLOBAL_VALUE_FLAGS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
    "--config-env",
    "--super-prefix",
];

/// `git` global options whose value may be **attached** to the flag instead of separate.
///
/// git accepts `-C<path>` and `-c<name>=<value>` exactly like `-C <path>` and `-c name=value`, so
/// `git -C. push` and `git -cuser.name=x push` are the same operation as `git push`. Leaving the
/// attached spelling in the operation form would make both bypass the approval patterns.
const GIT_ATTACHED_VALUE_FLAGS: &[&str] = &["-C", "-c"];

/// The operation a normalized command line really performs, for pattern matching and grant keys.
///
/// [`normalize_command`] already collapses one operation's whitespace and quoting variants. This adds
/// the *flag* variants, which are the ones an agent reaches for when a plain spelling is refused:
///
/// * `git -C . push`, `git -C. push`, `git -cuser.name=x push`, `git --no-pager reset --hard`,
///   `git --git-dir=… checkout`: git's global flags sit between `git` and the subcommand, so the
///   pattern `git push` never appeared in the command;
/// * `rm -Rf /`, `rm -fr /`, `rm -r -f /`, `rm --recursive --force /`: one flag set has many
///   spellings, so a recursive-and-force `rm` is rewritten to `rm -rf …`;
/// * `sh -c '…'`, `bash -c '…'`, `eval '…'`, `python3 -c '…'`, `node -e '…'`: once quoting is
///   dropped the inner command is part of the same line, so the patterns grade it too.
fn operation_form(command: &str) -> String {
    let tokens: Vec<&str> = command
        .split(' ')
        .filter(|token| !token.is_empty())
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index];
        let bare = command_word(token);
        if bare == "git" {
            out.push("git".to_string());
            index += 1;
            while index < tokens.len() {
                let option = tokens[index];
                if GIT_GLOBAL_VALUE_FLAGS.contains(&option) {
                    index += 2;
                    continue;
                }
                // `--git-dir=/x` (inline long form) and `-C/x`, `-cuser.name=x` (attached short
                // form) are the same global option with the value glued on.
                let inline_value = GIT_GLOBAL_VALUE_FLAGS
                    .iter()
                    .any(|flag| option.starts_with(&format!("{flag}=")));
                let attached_value = GIT_ATTACHED_VALUE_FLAGS
                    .iter()
                    .any(|flag| option.len() > flag.len() && option.starts_with(flag));
                if GIT_GLOBAL_FLAGS.contains(&option) || inline_value || attached_value {
                    index += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if bare == "rm" {
            let (recursive, force, next) = scan_rm_flags(&tokens, index + 1);
            out.push("rm".to_string());
            if recursive && force {
                out.push("-rf".to_string());
            } else {
                out.extend(
                    tokens[index + 1..next]
                        .iter()
                        .map(|flag| (*flag).to_string()),
                );
            }
            index = next;
            continue;
        }
        out.push(token.to_string());
        index += 1;
    }
    out.join(" ")
}

/// The command word inside one token: the last path segment, with the shell punctuation that wraps a
/// nested command stripped off.
///
/// A wrapper hands an interpreter a string (`os.system("rm -fr /")`), so after quoting is dropped the
/// command word sits inside the token — `os.system(rm`. Reading it out of the token is what lets the
/// nested command be graded exactly like a top-level one.
fn command_word(token: &str) -> &str {
    let innermost = token
        .rsplit(['(', ')', ';', '&', '|', '`', '"', '\''])
        .find(|segment| !segment.is_empty())
        .unwrap_or(token);
    innermost
        .rsplit('/')
        .next()
        .unwrap_or(innermost)
        .trim_matches(|c: char| matches!(c, '[' | ']' | '{' | '}' | ',' | ':'))
}

/// Reads the flag tokens of one `rm` invocation, reporting whether it is recursive and forced.
///
/// Returns `(recursive, force, index_after_flags)`. Long forms (`--recursive`, `--force`,
/// `--recursive=true`) and short clusters (`-rf`, `-fr`, `-Rf`, `-r -f`) are both understood.
fn scan_rm_flags(tokens: &[&str], start: usize) -> (bool, bool, usize) {
    let mut recursive = false;
    let mut force = false;
    let mut index = start;
    while index < tokens.len() {
        let token = tokens[index];
        if !token.starts_with('-') || token == "-" || token == "--" {
            break;
        }
        if let Some(long) = token.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            match name {
                "recursive" => recursive = true,
                "force" => force = true,
                _ => {}
            }
        } else {
            for flag in token.chars().skip(1) {
                match flag {
                    'r' | 'R' => recursive = true,
                    'f' => force = true,
                    _ => {}
                }
            }
        }
        index += 1;
    }
    (recursive, force, index)
}

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

/// The rendezvous between waiting `/ipc/v1/human/ask` requests and the Commander's
/// `DecisionReply`.
///
/// Waiters are keyed by an ask id, not by session, so a second ask from one session cannot
/// silently replace the first waiter. The ask id travels to the Hub on the card
/// ([`HumanAskIdentity`]) and comes back on the `AttentionResolution`, which is what makes an
/// answer deliverable: the Hub's own `card_id` is generated there and the Worker has never seen it.
///
/// A resolution that names only its session (a Tier 2 gate has no registered ask) goes to that
/// session's oldest open ask, which keeps the FIFO behaviour for the gates that cannot identify
/// themselves precisely. Ask ids are zero-padded, so `BTreeMap` order *is* registration order.
#[derive(Debug)]
struct DecisionInbox {
    pending: Mutex<DecisionPending>,
    ask_events: broadcast::Sender<String>,
    gate_events: broadcast::Sender<String>,
}

#[derive(Debug, Default)]
struct DecisionPending {
    next_ask_id: u64,
    waiters: std::collections::BTreeMap<String, Waiter>,
}

/// Which request a registered waiter belongs to.
///
/// The kind is a field, not a spelling of the id: the session-scoped fallback in
/// [`DecisionInbox::resolve`] must be able to skip every Tier 2 gate, and an id prefix would make that
/// rule depend on string formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaiterKind {
    /// `POST /ipc/v1/human/ask`.
    Ask,
    /// `POST /ipc/v1/tier2/gate-check`, holding a live `tool_call` open.
    Gate,
}

#[derive(Debug)]
struct Waiter {
    kind: WaiterKind,
    session_id: String,
    sender: oneshot::Sender<AttentionResolution>,
}

impl Default for DecisionInbox {
    fn default() -> Self {
        Self {
            pending: Mutex::new(DecisionPending::default()),
            ask_events: broadcast::channel(HUMAN_ASK_CHANNEL_CAPACITY).0,
            gate_events: broadcast::channel(HUMAN_ASK_CHANNEL_CAPACITY).0,
        }
    }
}

impl DecisionInbox {
    fn register(&self, session_id: &str) -> (String, oneshot::Receiver<AttentionResolution>) {
        self.register_with(WaiterKind::Ask, session_id, |inbox, id| {
            let _ = inbox.ask_events.send(id.to_string());
        })
    }

    /// Registers one Tier 2 gate waiter, returning its process-unique `gate_id`.
    ///
    /// The gate id travels on [`Tier2ApprovalRequestedEvent::gate_id`], the Hub puts it on the card as
    /// `answer_to.ask_id`, and the Commander's `DecisionReply` comes back addressed to it — which is
    /// what lets this exactly-one request be woken out of many (`docs/adr/0013-…`).
    fn register_gate(&self, session_id: &str) -> (String, oneshot::Receiver<AttentionResolution>) {
        self.register_with(WaiterKind::Gate, session_id, |inbox, id| {
            let _ = inbox.gate_events.send(id.to_string());
        })
    }

    fn register_with(
        &self,
        kind: WaiterKind,
        session_id: &str,
        announce: impl FnOnce(&Self, &str),
    ) -> (String, oneshot::Receiver<AttentionResolution>) {
        let (sender, receiver) = oneshot::channel();
        let ask_id = {
            let mut pending = self.lock();
            pending.next_ask_id += 1;
            let prefix = match kind {
                WaiterKind::Ask => "ask",
                WaiterKind::Gate => "gate",
            };
            let ask_id = format!("{prefix}-{:06}", pending.next_ask_id);
            pending.waiters.insert(
                ask_id.clone(),
                Waiter {
                    kind,
                    session_id: session_id.to_string(),
                    sender,
                },
            );
            ask_id
        };
        // Announced outside the lock: a receiver must never be able to re-enter this type.
        announce(self, &ask_id);
        (ask_id, receiver)
    }

    /// Delivers `resolution` to the ask `identity` names.
    ///
    /// An exact `ask_id` wins: that is the waiter the card was addressed to, and it is the only
    /// delivery rule a Tier 2 gate accepts — its `gate_id` is what tells several gates of one session
    /// apart (`docs/adr/0013-…`).
    ///
    /// Without an `ask_id` the resolution goes to the session's oldest open **ask**, never to a gate:
    /// a legacy `/ipc/v1/human/ask` card may arrive without one
    /// (`docs/adr/0006-decisions-are-delivered-by-the-ask-identity.md`), while a gate that cannot name
    /// itself has no safe receiver — answering it from a session-scoped resolution would run a gated
    /// command the Commander never saw. A resolution with no identity at all matches nothing, because
    /// guessing would deliver one Commander's answer to another agent's question.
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
                // Both halves must agree: an ask id is process-unique, so a mismatched session means
                // the card and this inbox are talking about different asks.
                Some(ask_id) => pending
                    .waiters
                    .get(ask_id)
                    .is_some_and(|waiter| waiter.session_id == identity.session_id)
                    .then(|| ask_id.clone()),
                // The session-scoped fallback is ask-only: a gate that cannot name itself must not be
                // answered from a card that never saw it (`docs/adr/0013-…`).
                None => pending
                    .waiters
                    .iter()
                    .find(|(_, waiter)| {
                        waiter.kind == WaiterKind::Ask && waiter.session_id == identity.session_id
                    })
                    .map(|(ask_id, _)| ask_id.clone()),
            };
            ask_id.and_then(|ask_id| pending.waiters.remove(&ask_id))
        };
        match waiter {
            Some(waiter) => waiter.sender.send(resolution).is_ok(),
            None => false,
        }
    }

    fn forget(&self, ask_id: &str) {
        self.lock().waiters.remove(ask_id);
    }

    /// How many `/ipc/v1/human/ask` requests are waiting (Tier 2 gates are counted separately).
    fn waiting_asks(&self) -> usize {
        self.waiting(WaiterKind::Ask)
    }

    /// How many `/ipc/v1/tier2/gate-check` requests are holding a `tool_call` open.
    fn waiting_gates(&self) -> usize {
        self.waiting(WaiterKind::Gate)
    }

    fn waiting(&self, kind: WaiterKind) -> usize {
        self.lock()
            .waiters
            .values()
            .filter(|waiter| waiter.kind == kind)
            .count()
    }

    fn subscribe(&self) -> broadcast::Receiver<String> {
        self.ask_events.subscribe()
    }

    fn subscribe_gates(&self) -> broadcast::Receiver<String> {
        self.gate_events.subscribe()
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
    Explore(Arc<Stage2ExploreAccepted>),
    /// Stage 2.3 comparison output.
    Compare(Arc<Stage2CompareAccepted>),
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Everything the IPC server needs: where to listen, where the token lives, and the policy.
#[derive(Debug, Clone)]
pub struct LocalIpcConfig {
    /// The loopback address to bind; `127.0.0.1:0` picks an ephemeral port.
    pub bind_addr: SocketAddr,
    /// Where the `0600` IPC token is written.
    pub token_path: PathBuf,
    /// Where the `0600` bound base URL is written, for unmanaged `pi` discovery.
    pub addr_path: PathBuf,
    /// The outbound sanitizer applied to every submitted artifact.
    pub sanitizer: Sanitizer,
    /// The Tier 2 command and boundary policy.
    pub tier2_policy: Tier2Policy,
    /// How long `/ipc/v1/human/ask` waits for the Commander.
    pub human_ask_timeout: Duration,
    /// How long `/ipc/v1/tier2/gate-check` holds a gated `tool_call` open for the Commander.
    pub tier2_gate_timeout: Duration,
}

impl LocalIpcConfig {
    /// A config on `127.0.0.1:0` with the default Tier 2 policy.
    pub fn new(
        token_path: impl Into<PathBuf>,
        repo_root: impl Into<PathBuf>,
        home_dir: impl Into<PathBuf>,
    ) -> Self {
        let token_path = token_path.into();
        // `ipc.addr` sits beside `ipc.token`, so an unmanaged `pi` finds both from `~/.panel`.
        let addr_path = token_path
            .parent()
            .map(|parent| parent.join(IPC_ADDR_FILE))
            .unwrap_or_else(|| PathBuf::from(IPC_ADDR_FILE));
        Self {
            bind_addr: SocketAddr::from((LOOPBACK_ADDR, 0)),
            token_path,
            addr_path,
            sanitizer: Sanitizer::new(crate::sanitizer::SanitizerConfig::new(repo_root, home_dir)),
            tier2_policy: Tier2Policy::default(),
            human_ask_timeout: DEFAULT_HUMAN_ASK_TIMEOUT,
            tier2_gate_timeout: DEFAULT_TIER2_GATE_TIMEOUT,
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
    ///
    /// The daemon passes the *same* instance `hub_link` and `verify_loop` use, so the process has one
    /// `<REPO_ROOT>`/`<HOME>` policy rather than one per module.
    pub fn with_sanitizer(mut self, sanitizer: Sanitizer) -> Self {
        self.sanitizer = sanitizer;
        self
    }

    /// Overrides how long a human `ask` waits for the Commander.
    pub fn with_human_ask_timeout(mut self, human_ask_timeout: Duration) -> Self {
        self.human_ask_timeout = human_ask_timeout;
        self
    }

    /// Overrides the Tier 2 policy.
    pub fn with_tier2_policy(mut self, tier2_policy: Tier2Policy) -> Self {
        self.tier2_policy = tier2_policy;
        self
    }

    /// Overrides where the discovered base URL is written.
    pub fn with_addr_path(mut self, addr_path: impl Into<PathBuf>) -> Self {
        self.addr_path = addr_path.into();
        self
    }

    /// Overrides how long a Tier 2 gate holds the `tool_call` open (a short window in tests).
    pub fn with_tier2_gate_timeout(mut self, tier2_gate_timeout: Duration) -> Self {
        self.tier2_gate_timeout = tier2_gate_timeout;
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
    policy: Tier2Policy,
    approvals: Arc<Tier2Approvals>,
    outbound: Arc<dyn OutboundEventSink>,
    decisions: Arc<DecisionInbox>,
    accepted: broadcast::Sender<AcceptedStage2Artifact>,
    heartbeats: Arc<Mutex<HeartbeatLedger>>,
    human_ask_timeout: Duration,
    tier2_gate_timeout: Duration,
}

/// A running IPC server: its address, its token, and its shutdown handle.
pub struct RunningLocalIpc {
    addr: SocketAddr,
    token: String,
    token_path: PathBuf,
    addr_path: PathBuf,
    decisions: Arc<DecisionInbox>,
    approvals: Arc<Tier2Approvals>,
    heartbeats: Arc<Mutex<HeartbeatLedger>>,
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

    /// Records the Commander's approval of one Tier 2 operation, so the **next** identical gate check
    /// for that ticket is allowed and any other command keeps gating.
    ///
    /// The resolution that carries it names the operation only when the Commander allowed it, so a
    /// refusal grants nothing (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). Returns
    /// whether an unspent approval of the same operation already existed.
    pub fn approve_tier2_command(&self, target: &Tier2ApprovalTarget) -> bool {
        self.approvals.grant(target)
    }

    /// How many Tier 2 approvals the Commander has given and the gate has not spent yet.
    pub fn pending_tier2_approvals(&self) -> usize {
        self.approvals.pending()
    }

    /// How many `/ipc/v1/human/ask` requests are currently waiting for a Commander.
    pub fn pending_human_asks(&self) -> usize {
        self.decisions.waiting_asks()
    }

    /// How many `/ipc/v1/tier2/gate-check` requests are currently holding a `tool_call` open.
    pub fn pending_tier2_gates(&self) -> usize {
        self.decisions.waiting_gates()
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

    /// Subscribes to the ids of newly registered Tier 2 gate waiters.
    ///
    /// The daemon logs them; a test uses it to answer a blocking gate deterministically instead of
    /// polling (the `gate_id` is also on the `Tier2ApprovalRequested` event, but the request is
    /// already blocked by the time a test could read the sink).
    pub fn subscribe_tier2_gates(&self) -> broadcast::Receiver<String> {
        self.decisions.subscribe_gates()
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
        let approvals = Arc::new(Tier2Approvals::default());
        let heartbeats = Arc::new(Mutex::new(HeartbeatLedger::default()));
        let state = IpcState {
            token: Arc::new(token.clone()),
            sanitizer: config.sanitizer,
            policy: config.tier2_policy,
            approvals: Arc::clone(&approvals),
            outbound,
            decisions: Arc::clone(&decisions),
            accepted: accepted_tx.clone(),
            heartbeats: Arc::clone(&heartbeats),
            human_ask_timeout: config.human_ask_timeout,
            tier2_gate_timeout: config.tier2_gate_timeout,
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
            approvals,
            heartbeats,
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
        LocalIpcRequest::Tier2GateCheck(request) => handle_gate_check(state, request).await,
        LocalIpcRequest::HumanAsk(request) => handle_human_ask(state, request).await,
        LocalIpcRequest::UnmanagedHeartbeat(request) => handle_heartbeat(state, request).await,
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
        let mut root_schema: serde_json::Value = serde_json::from_str(LOCAL_IPC_REQUEST_SCHEMA_JSON)
            .expect("committed LocalIpcRequest.schema.json is valid JSON");
        let root = jsonschema::validator_for(&root_schema)
            .expect("committed LocalIpcRequest.schema.json compiles");

        let mut by_kind = HashMap::new();
        let kind_defs = [
            ("stage2_submit_explore", "#/$defs/Stage2ExploreSubmitRequest"),
            ("stage2_submit_compare", "#/$defs/Stage2CompareSubmitRequest"),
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
    violations.extend(scrub_artifact(
        &state.sanitizer,
        "repo_facts",
        &mut repo_facts,
    ));
    violations.extend(scrub_artifact(
        &state.sanitizer,
        "worker_proposal",
        &mut proposal,
    ));
    violations.extend(scrub_artifact(
        &state.sanitizer,
        "grill_questions",
        &mut grill_questions,
    ));
    violations.extend(scrub_artifact(
        &state.sanitizer,
        "exposed_files",
        &mut exposed_files,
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
        AcceptedStage2Artifact::Explore(Arc::new(accepted.clone())),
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

    let mut report = request.report.clone();
    // Structural first: `ComparisonReport::validate` runs `TicketDAGDraft::validate` on the
    // execution plan, so a cyclic or overlapping DAG is reported against the tickets the agent
    // has to rewrite.
    if let Err(error) = report.validate() {
        violations.push(ViolationEntry::from_report_error(&error));
    }
    violations.extend(scrub_artifact(&state.sanitizer, "", &mut report));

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

async fn handle_gate_check(state: IpcState, request: Tier2GateCheckRequest) -> Response {
    let violations = require_text(&[
        RequiredText::new(
            "session_id",
            &request.session_id,
            "tier2.empty_session_id",
            "the gate check carries no PANEL_SESSION_ID",
            "echo the PANEL_SESSION_ID the Worker injected into this session",
        ),
        RequiredText::new(
            "tool_name",
            &request.tool_name,
            "tier2.empty_tool_name",
            "the gate check names no tool",
            "set tool_name to the tool the hook is about to run, e.g. bash or edit",
        ),
        RequiredText::new(
            "target",
            &request.target,
            "tier2.empty_target",
            "the gate check names no command or path",
            "set target to the command line or repository-relative path the tool wants",
        ),
    ]);
    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    // The gate check is a policy *decision*, not a submission, so a command that carries a
    // credential or a private-network fingerprint is blocked outright (it must never become an
    // outbound event). Paths are still scrubbed first: `owned_paths::path_is_owned` strips the
    // `<REPO_ROOT>` placeholder again, so an in-repo absolute path keeps matching the ticket's
    // globs instead of being reported as out of bounds.
    let mut scrubbed = request.clone();
    let leaks = scrub_artifact(&state.sanitizer, "", &mut scrubbed);
    if !leaks.is_empty() {
        let verdict = Tier2Verdict::blocked(format!(
            "the command carries {} sanitizer violation(s) ({}) and must not be forwarded to the Hub",
            leaks.len(),
            leaks
                .iter()
                .map(|leak| leak.code.clone())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        return gate_decision(verdict.decision, verdict.reason);
    }

    let verdict = state.policy.evaluate(&scrubbed, &state.approvals);
    if !verdict.needs_approval() {
        return gate_decision(verdict.decision, verdict.reason);
    }

    await_tier2_decision(&state, &scrubbed, verdict.reason).await
}

/// Hold one gated `tool_call` open until the Commander decides, and answer from that decision.
///
/// Split out of [`handle_gate_check`] so the three exits read as one decision point: approved, refused,
/// and failed-closed on timeout. The card is emitted **before** the wait, because a card the Hub never
/// received can never be answered and holding the call open would only stall the agent.
async fn await_tier2_decision(
    state: &IpcState,
    request: &Tier2GateCheckRequest,
    reason: String,
) -> Response {
    // ADR-0013: the Commander's answer arrives as a `DecisionReply` addressed to this exact `gate_id`,
    // so exactly one tool call wakes up.
    let (gate_id, receiver) = state.decisions.register_gate(&request.session_id);
    let event = WorkerEvent::Tier2ApprovalRequested(Tier2ApprovalRequestedEvent {
        brief_id: request.brief_id.clone(),
        gate_id: Some(gate_id.clone()),
        session_id: request.session_id.clone(),
        ticket_id: request
            .ticket_id
            .clone()
            .unwrap_or_else(|| UNBOUND_TICKET.to_string()),
        tool_name: request.tool_name.clone(),
        target: request.target.clone(),
        reason,
    });
    if let Err(response) = enqueue_sanitized(state, event) {
        state.decisions.forget(&gate_id);
        return *response;
    }

    let resolution = match tokio::time::timeout(state.tier2_gate_timeout, receiver).await {
        Ok(Ok(resolution)) => resolution,
        Ok(Err(_)) | Err(_) => {
            state.decisions.forget(&gate_id);
            // Fail closed: no answer is a refusal, never an approval. The card may still be decided
            // later, and that late approval reaches the resumed session through the one-shot
            // `Tier2Approvals` ledger (`docs/adr/0009-…`, `docs/adr/0013-…` §2).
            return gate_decision(
                Tier2Decision::Block,
                format!(
                    "no Commander decision on gate {gate_id} for `{}` within {}s, so the call is refused (fail-closed); if the Commander approves later, the approval reaches the resumed session",
                    request.target,
                    state.tier2_gate_timeout.as_secs()
                ),
            );
        }
    };

    if commander_approved(&resolution) {
        return gate_decision(
            Tier2Decision::Allow,
            format!(
                "the Commander approved `{}` for this call (gate {gate_id}); it may run now",
                request.target
            ),
        );
    }
    gate_decision(
        Tier2Decision::Block,
        format!(
            "the Commander refused `{}` (gate {gate_id}){}",
            request.target,
            if resolution.note.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", resolution.note.trim())
            }
        ),
    )
}

/// True when the Commander's resolution allows the gated operation.
///
/// An approval is either the Tier 2 card's `tier2_approve` option or a `tier2_approval` payload the
/// Hub replayed from the card. A `Superseded` card approves nothing, so it can never unlock a call.
fn commander_approved(resolution: &AttentionResolution) -> bool {
    if resolution.resolution_kind != AttentionResolutionKind::Resolved {
        return false;
    }
    resolution.tier2_approval.is_some()
        || resolution.chosen_option_id.as_deref() == Some(panel_protocol::CARD_OPTION_TIER2_APPROVE)
}

fn gate_decision(decision: Tier2Decision, reason: String) -> Response {
    ipc_response(LocalIpcResponse::Tier2GateResolved(Tier2GateDecision {
        decision,
        reason,
    }))
}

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

    let mut scrubbed = request.clone();
    violations.extend(scrub_artifact(&state.sanitizer, "", &mut scrubbed));
    if !violations.is_empty() {
        return validation_response(Some(request.session_id), violations);
    }

    let (ask_id, receiver) = state.decisions.register(&scrubbed.session_id);
    let event = WorkerEvent::HumanDecisionRequested(HumanDecisionRequestedEvent {
        brief_id: None,
        session_id: scrubbed.session_id.clone(),
        ask_id: ask_id.clone(),
        ticket_id: scrubbed
            .ticket_id
            .clone()
            .unwrap_or_else(|| UNBOUND_TICKET.to_string()),
        question: scrubbed.question.clone(),
        options: scrubbed.options.clone(),
        recommended_option: scrubbed.recommended_option.clone(),
        context: scrubbed.context.clone(),
    });
    if let Err(response) = enqueue_sanitized(&state, event) {
        state.decisions.forget(&ask_id);
        return *response;
    }

    let resolution = match tokio::time::timeout(state.human_ask_timeout, receiver).await {
        Ok(Ok(resolution)) => resolution,
        Ok(Err(_)) | Err(_) => {
            state.decisions.forget(&ask_id);
            unanswered_resolution(&scrubbed.session_id, Some(&ask_id), state.human_ask_timeout)
        }
    };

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
        || cwd.starts_with(crate::sanitizer::HOME_PLACEHOLDER);
    normalized.then(|| cwd.to_string())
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
        note: format!(
            "no Commander answer within {}s; the ask was superseded — stop and wait for a reply",
            budget.as_secs()
        ),
        resolved_by: WORKER_RESOLVER.to_string(),
        resolved_at_ms: now_unix_millis(),
    }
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

    let mut scrubbed = request.clone();
    violations.extend(scrub_artifact(&state.sanitizer, "", &mut scrubbed));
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

    let event = WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
        // `AgentHeartbeatEvent.cwd` is what the Fleet Monitor shows (`docs/adr/0008` §5), so it is
        // forwarded — but only once the sanitizer has actually rewritten it. See `forwarded_cwd`.
        cwd: forwarded_cwd(scrubbed.cwd.as_deref()),
        session_id: scrubbed.session_id.clone(),
        managed: false,
        state: scrubbed.state,
        active_tool: scrubbed.active_tool.clone(),
        reported_at_ms: scrubbed.reported_at_ms,
    });
    if let Err(response) = enqueue_sanitized(&state, event) {
        return *response;
    }

    ipc_response(LocalIpcResponse::HeartbeatAcknowledged(
        HeartbeatAcknowledged {
            session_id: scrubbed.session_id,
            acknowledged_seq_id: scrubbed.seq_id,
        },
    ))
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

    fn gate_check(tool_name: &str, target: &str, owned_paths: Vec<&str>) -> LocalIpcRequest {
        LocalIpcRequest::Tier2GateCheck(Tier2GateCheckRequest {
            brief_id: None,
            session_id: SESSION_ID.to_string(),
            ticket_id: Some("T1".to_string()),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
            owned_paths: owned_paths.into_iter().map(str::to_string).collect(),
        })
    }

    /// The gate check a resumed session sends: the same command, for the same ticket.
    fn gate_check_for(ticket_id: &str, tool_name: &str, target: &str) -> LocalIpcRequest {
        LocalIpcRequest::Tier2GateCheck(Tier2GateCheckRequest {
            brief_id: None,
            session_id: SESSION_ID.to_string(),
            ticket_id: Some(ticket_id.to_string()),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
            owned_paths: Vec::new(),
        })
    }

    /// A gate check whose session is scoped to `brief_id`, i.e. a real Stage 3 session.
    fn gate_check_in_brief(
        brief_id: Option<&str>,
        ticket_id: &str,
        tool_name: &str,
        target: &str,
    ) -> LocalIpcRequest {
        LocalIpcRequest::Tier2GateCheck(Tier2GateCheckRequest {
            brief_id: brief_id.map(str::to_string),
            session_id: SESSION_ID.to_string(),
            ticket_id: Some(ticket_id.to_string()),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
            owned_paths: Vec::new(),
        })
    }

    /// The operation a Tier 2 card's approval names, when the session is brief-scoped.
    fn approved_in_brief(
        brief_id: Option<&str>,
        ticket_id: &str,
        tool_name: &str,
        target: &str,
    ) -> Tier2ApprovalTarget {
        Tier2ApprovalTarget {
            brief_id: brief_id.map(str::to_string),
            ticket_id: ticket_id.to_string(),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
        }
    }

    /// The operation a Tier 2 card's approval names, as the Hub sends it back on the resolution.
    fn approved(ticket_id: &str, tool_name: &str, target: &str) -> Tier2ApprovalTarget {
        Tier2ApprovalTarget {
            brief_id: None,
            ticket_id: ticket_id.to_string(),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
        }
    }

    fn human_ask(question: &str, context: &str) -> LocalIpcRequest {
        LocalIpcRequest::HumanAsk(HumanAskRequest {
            session_id: SESSION_ID.to_string(),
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
            cwd: cwd.map(ToString::to_string),
            state: AgentRunState::Running,
            active_tool: Some("edit".to_string()),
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
        /// How long an *unanswered* Tier 2 gate waits in these tests. Production holds the call for
        /// `600s`; a test that fails closed wants the refusal, not the wait.
        const GATE_WINDOW: Duration = Duration::from_millis(120);

        async fn start() -> Self {
            Self::start_with(|config| config.with_tier2_gate_timeout(Self::GATE_WINDOW)).await
        }

        async fn start_with(tune: impl FnOnce(LocalIpcConfig) -> LocalIpcConfig) -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let repo_root = dir.path().join("repo");
            let home_dir = dir.path().join("home");
            std::fs::create_dir_all(&repo_root).expect("repo dir");
            std::fs::create_dir_all(&home_dir).expect("home dir");

            let token_path = dir.path().join("panel").join(IPC_TOKEN_FILE);
            let config = tune(LocalIpcConfig::new(
                token_path,
                repo_root.clone(),
                home_dir.clone(),
            ));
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
        let request = gate_check(
            "edit",
            "crates/panel-worker/src/local_ipc.rs",
            vec!["crates/panel-worker/src/**"],
        );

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
            AcceptedStage2Artifact::Explore(accepted) => {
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
        assert!(joined.contains("assumption"), "missing assumption violation: {joined}");
        assert!(joined.contains("verdict"), "missing verdict violation: {joined}");
        assert!(joined.contains("ticket_id"), "missing ticket_id violation: {joined}");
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

    #[tokio::test]
    async fn tier2_gate_check_enforces_the_owned_paths_boundary() {
        let ipc = TestIpc::start().await;

        let (status, body) = ipc
            .post(&gate_check(
                "edit",
                "crates/panel-worker/src/local_ipc.rs",
                vec!["crates/panel-worker/src/local_ipc.rs"],
            ))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "allow");

        let (status, body) = ipc
            .post(&gate_check(
                "write",
                "crates/panel-hub/src/worker_gateway.rs",
                vec!["crates/panel-worker/src/**"],
            ))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "block");
        assert!(
            body["data"]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("owned_paths"),
            "the reason names the boundary: {body}"
        );

        let (status, body) = ipc
            .post(&gate_check(
                "edit",
                "crates/panel-worker/src/lib.rs",
                vec![],
            ))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "a session with no owned_paths may not write"
        );

        assert!(
            ipc.sink.events().is_empty(),
            "only an approval request is forwarded to the Hub"
        );
    }

    /// A gated command is *held open*, not refused: the request blocks on the Commander's decision
    /// and, with nobody answering inside the window, fails closed with a `block` (`docs/adr/0013-…`).
    #[tokio::test]
    async fn tier2_gate_check_escalates_high_risk_commands_and_buffers_an_event() {
        let ipc = TestIpc::start().await;

        let (status, body) = ipc
            .post(&gate_check("bash", "git push origin main", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "no answer inside the window is a refusal, never an approval: {body}"
        );
        assert!(
            body["data"]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("fail-closed"),
            "the reason says why nothing ran: {body}"
        );

        let events = ipc.sink.events();
        assert_eq!(
            events.len(),
            1,
            "the approval request is buffered: {events:?}"
        );
        match &events[0] {
            WorkerEvent::Tier2ApprovalRequested(approval) => {
                assert_eq!(approval.session_id, SESSION_ID);
                assert_eq!(approval.ticket_id, "T1");
                assert_eq!(approval.tool_name, "bash");
                assert_eq!(approval.target, "git push origin main");
                assert!(approval.reason.contains("Tier 2"));
                assert!(
                    approval
                        .gate_id
                        .as_deref()
                        .is_some_and(|gate_id| gate_id.starts_with("gate-")),
                    "the card has to name the waiter that is holding the call: {approval:?}"
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(
            ipc.server.pending_tier2_gates(),
            0,
            "the timed-out waiter is forgotten, not leaked"
        );

        let (status, body) = ipc
            .post(&gate_check("bash", "rm -rf / --no-preserve-root", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "block");
        assert_eq!(
            ipc.sink.events().len(),
            1,
            "a forbidden command never becomes a Hub event"
        );
    }

    /// The Commander's approval is executable exactly once, for exactly the operation that was
    /// approved. Without the grant the resumed session's identical command was graded
    /// `await_human_approval` again and opened a second card, so a Tier 2 approval ran on no path
    /// (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`, m6 US8).
    #[tokio::test]
    async fn an_approved_tier2_command_runs_once_and_every_other_still_gates() {
        let ipc = TestIpc::start().await;

        // The turn that asked: gated, and one card is on its way to the Hub. Nobody answers, so the
        // call is refused when the window expires and the approval has to arrive later.
        let (status, body) = ipc
            .post(&gate_check("bash", "git push origin main", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "block");
        assert_eq!(ipc.sink.events().len(), 1, "the first gate opens a card");

        // The Commander allows it, and the approval arrives with the resolution that resumes the
        // ticket (`panel_worker::daemon::Daemon::grant_tier2_approval`).
        assert!(
            ipc.server
                .approve_tier2_command(&approved("T1", "bash", "git push origin main")),
            "a first approval of that operation is a new grant"
        );
        assert_eq!(ipc.server.pending_tier2_approvals(), 1);

        // The resumed session re-issues the same command, typed with different whitespace: the
        // grant is spent on it and no second card is opened.
        let (status, body) = ipc
            .post(&gate_check_for("T1", "bash", "git  push   origin main"))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "allow",
            "the approved command runs in the resumed session: {body}"
        );
        assert!(
            body["data"]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("Commander allowed"),
            "the reason says which approval was spent: {body}"
        );
        assert_eq!(
            ipc.sink.events().len(),
            1,
            "an approved command opens no second card"
        );
        assert_eq!(
            ipc.server.pending_tier2_approvals(),
            0,
            "the approval is one-shot"
        );

        // The same command a second time is a second operation: it gates again.
        let (status, body) = ipc
            .post(&gate_check("bash", "git push origin main", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "block");
        assert_eq!(
            ipc.sink.events().len(),
            2,
            "a second attempt needs its own approval"
        );

        // A different command was never approved, and neither was the same command on another
        // ticket: the grant is keyed by `(ticket_id, command signature)`.
        ipc.server
            .approve_tier2_command(&approved("T1", "bash", "git push origin main"));
        let (status, body) = ipc
            .post(&gate_check_for("T1", "bash", "git checkout main"))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "only the approved command runs: {body}"
        );
        let (status, body) = ipc
            .post(&gate_check_for("T2", "bash", "git push origin main"))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "an approval belongs to its ticket: {body}"
        );
        assert_eq!(
            ipc.server.pending_tier2_approvals(),
            1,
            "neither near miss spent the grant"
        );
    }

    /// A refused command is not an approved one: with no grant the identical command keeps gating and
    /// keeps opening cards, which is the fail-closed half of the same rule.
    #[tokio::test]
    async fn a_refused_tier2_command_keeps_gating() {
        let ipc = TestIpc::start().await;

        for _ in 0..2 {
            let (status, body) = ipc
                .post(&gate_check("bash", "git push origin main", vec![]))
                .await;
            assert_eq!(status, 200);
            assert_eq!(body["data"]["decision"], "block");
        }
        assert_eq!(
            ipc.sink.events().len(),
            2,
            "a refusal grants nothing, so each attempt still asks"
        );
        assert_eq!(ipc.server.pending_tier2_approvals(), 0);
    }

    /// The gate reads commands in one normal form, so one operation has one spelling for the pattern
    /// match and for the grant key alike (`normalize_command`). Every entry is a form an agent can
    /// type for the same command; the bridge's `normalizeCommand` test asserts this same table.
    #[test]
    fn the_tier2_normal_form_covers_every_spelling_of_one_command() {
        let cases = [
            ("git push", "git push"),
            ("git  push", "git push"),
            ("git\tpush", "git push"),
            ("git\npush", "git push"),
            ("git\u{a0}push", "git push"),
            ("  git   push   origin main ", "git push origin main"),
            ("git\\ push", "git push"),
            ("git \\ push", "git push"),
            ("git \"push\"", "git push"),
            ("git 'push'", "git push"),
            ("rm  -rf   /", "rm -rf /"),
            ("\"rm -rf /\"", "rm -rf /"),
            ("cargo test -p panel-worker", "cargo test -p panel-worker"),
        ];
        for (typed, normalized) in cases {
            assert_eq!(normalize_command(typed), normalized, "{typed:?}");
        }
    }

    /// A high-risk command is gated whatever its whitespace or quoting: the bridge asks the gate
    /// about every one of these spellings, so the gate must answer `await_human_approval` and open
    /// the card, not `allow`. This is the Worker's half of `docs/adr/0009-…` §Consequences.
    #[tokio::test]
    async fn every_spelling_of_a_high_risk_command_gates_and_opens_a_card() {
        let ipc = TestIpc::start().await;

        let gated = [
            "git  push",
            "git\tpush",
            "git \\ push",
            "git \"push\" origin main",
        ];
        for spelling in gated {
            let (status, body) = ipc.post(&gate_check("bash", spelling, vec![])).await;
            assert_eq!(status, 200);
            assert_eq!(
                body["data"]["decision"], "block",
                "{spelling:?} must open a Tier 2 card and hold the call: {body}"
            );
        }
        assert_eq!(
            ipc.sink.events().len(),
            gated.len(),
            "each spelling of the gated command opens its own card"
        );

        // The forbidden list is normalised the same way, so a re-spelled `rm -rf /` stays a block
        // rather than becoming a command the approval patterns never saw.
        let (status, body) = ipc.post(&gate_check("bash", "rm  -rf  /", vec![])).await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "block");

        // A benign command is not gated by any of this: it still runs without a card.
        let (status, body) = ipc.post(&gate_check("bash", "cargo  test", vec![])).await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "allow");
        assert_eq!(ipc.sink.events().len(), gated.len());
    }

    #[tokio::test]
    async fn tier2_gate_check_scrubs_the_command_before_it_can_leak() {
        let ipc = TestIpc::start().await;

        let (status, body) = ipc
            .post(&gate_check("bash", "curl http://10.10.2.5/admin", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "a private-network fingerprint is blocked, not forwarded: {body}"
        );
        assert!(ipc.sink.events().is_empty());

        // A repository path is normalized in place rather than blocked.
        let (status, body) = ipc
            .post(&gate_check("bash", "git status --short", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "allow");
    }

    #[tokio::test]
    async fn tier2_gate_check_allows_an_absolute_in_repo_write_path() {
        let ipc = TestIpc::start().await;
        let owned = vec!["crates/panel-worker/src/**"];

        // The bridge reports what the tool sees: an absolute path inside the repository.
        let absolute = format!(
            "{}/crates/panel-worker/src/local_ipc.rs",
            ipc.repo_root.display()
        );
        let (status, body) = ipc
            .post(&gate_check("edit", &absolute, owned.clone()))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "allow",
            "an in-bounds absolute path must not be blocked: {body}"
        );
        assert!(ipc.sink.events().is_empty());

        // A path the sanitizer already normalized stays in bounds too.
        let (status, body) = ipc
            .post(&gate_check(
                "edit",
                "<REPO_ROOT>/crates/panel-worker/src/lib.rs",
                owned.clone(),
            ))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "allow", "{body}");

        // An absolute path outside the ticket's globs is still blocked.
        let outside = format!("{}/crates/panel-hub/src/lib.rs", ipc.repo_root.display());
        let (status, body) = ipc.post(&gate_check("edit", &outside, owned)).await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "an absolute path outside owned_paths is still out of bounds: {body}"
        );
    }

    // -- the blocking Tier 2 gate (ADR-0013) --------------------------------

    /// ADR-0013's primary path: the gate holds the live `tool_call` open, the Commander's approval
    /// arrives addressed to the exact `gate_id`, and the call proceeds in place.
    #[tokio::test]
    async fn a_tier2_gate_holds_the_tool_call_open_until_the_commander_approves() {
        let ipc =
            TestIpc::start_with(|config| config.with_tier2_gate_timeout(Duration::from_secs(10)))
                .await;
        let mut gates = ipc.server.subscribe_tier2_gates();

        let call = spawn_post(&ipc, &gate_check("bash", "git push origin main", vec![]));
        let gate_id = gates.recv().await.expect("the gate registers its waiter");
        assert!(gate_id.starts_with("gate-"), "gate id: {gate_id}");
        assert_eq!(
            ipc.server.pending_tier2_gates(),
            1,
            "the tool call is blocked, not refused"
        );

        let events = ipc.sink.events();
        match &events[0] {
            WorkerEvent::Tier2ApprovalRequested(approval) => {
                assert_eq!(
                    approval.gate_id.as_deref(),
                    Some(gate_id.as_str()),
                    "the card names the waiter that is holding the call"
                );
                assert_eq!(approval.tool_name, "bash");
            }
            other => panic!("expected Tier2ApprovalRequested, got {other:?}"),
        }
        assert!(
            !call.is_finished(),
            "the response is suspended while the Commander decides"
        );

        // The Commander picks `tier2_approve` on the card; the Hub echoes the gate id back.
        assert!(
            ipc.server.resolve_human_ask(commander_resolution(
                Some(ask_identity(SESSION_ID, &gate_id)),
                panel_protocol::CARD_OPTION_TIER2_APPROVE,
            )),
            "the resolution is delivered to the waiting gate"
        );

        let (status, body) = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the gate wakes up")
            .expect("the request completed");
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "allow",
            "an approval lets the live call proceed in place: {body}"
        );
        assert_eq!(
            ipc.server.pending_tier2_gates(),
            0,
            "the answered waiter is retired"
        );
        assert_eq!(
            ipc.sink.events().len(),
            1,
            "an in-place approval opens exactly one card"
        );
    }

    /// A refusal blocks the call immediately; nothing about it is remembered as an approval.
    #[tokio::test]
    async fn a_refused_tier2_gate_denies_the_live_call() {
        let ipc =
            TestIpc::start_with(|config| config.with_tier2_gate_timeout(Duration::from_secs(10)))
                .await;
        let mut gates = ipc.server.subscribe_tier2_gates();

        let call = spawn_post(&ipc, &gate_check("bash", "git reset --hard HEAD~1", vec![]));
        let gate_id = gates.recv().await.expect("the gate registers");

        assert!(ipc.server.resolve_human_ask(commander_resolution(
            Some(ask_identity(SESSION_ID, &gate_id)),
            panel_protocol::CARD_OPTION_TIER2_DENY,
        )));

        let (status, body) = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the gate wakes up")
            .expect("the request completed");
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "block", "{body}");
        assert!(
            body["data"]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("refused"),
            "the reason names the refusal: {body}"
        );

        // A refusal grants nothing: the identical command gates again (its card is what proves it,
        // so the test does not have to sit out a second window).
        let second = spawn_post(&ipc, &gate_check("bash", "git reset --hard HEAD~1", vec![]));
        let _second_gate = gates
            .recv()
            .await
            .expect("a refused operation leaves no grant behind");
        assert_eq!(ipc.server.pending_tier2_approvals(), 0);
        assert_eq!(ipc.sink.events().len(), 2, "the second attempt asks again");
        second.abort();
    }

    /// ADR-0013 §2: a timed-out gate fails closed, and a Commander who approves afterwards still gets
    /// the command run — once, by the resumed session, through the one-shot ledger.
    #[tokio::test]
    async fn a_timed_out_gate_fails_closed_and_the_late_approval_runs_once() {
        let ipc = TestIpc::start_with(|config| {
            config.with_tier2_gate_timeout(Duration::from_millis(120))
        })
        .await;

        let (status, body) = ipc
            .post(&gate_check("bash", "git push origin main", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "a gate nobody answered runs nothing: {body}"
        );
        assert_eq!(ipc.server.pending_tier2_gates(), 0);

        // The Commander approves the still-open card; the Hub resumes the ticket with the grant.
        assert!(ipc
            .server
            .approve_tier2_command(&approved("T1", "bash", "git push origin main")));
        let (status, body) = ipc
            .post(&gate_check("bash", "git push origin main", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "allow",
            "the late approval is executable exactly once: {body}"
        );
        assert_eq!(ipc.server.pending_tier2_approvals(), 0);

        let (status, body) = ipc
            .post(&gate_check("bash", "git push origin main", vec![]))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "the grant is spent, so the next attempt gates again: {body}"
        );
        assert_eq!(
            ipc.sink.events().len(),
            2,
            "two refusals, two cards: the approval produced none of its own"
        );
    }

    /// A resolution that names only its session is a legacy Stage 3 ask, never a Tier 2 gate: the gate
    /// must be answered by its own `gate_id`, or a session-scoped card would approve a command the
    /// Commander never saw (`docs/adr/0013-…`).
    #[tokio::test]
    async fn a_session_scoped_resolution_never_wakes_a_tier2_gate() {
        let ipc = TestIpc::start_with(|config| {
            config
                .with_tier2_gate_timeout(Duration::from_secs(10))
                .with_human_ask_timeout(Duration::from_secs(10))
        })
        .await;
        let mut gates = ipc.server.subscribe_tier2_gates();
        let mut asks = ipc.server.subscribe_human_asks();

        let gate_call = spawn_post(&ipc, &gate_check("bash", "git push origin main", vec![]));
        let gate_id = gates.recv().await.expect("the gate registers");
        let ask_call = spawn_post(
            &ipc,
            &human_ask("Reuse the glob helper?", "it normalises both"),
        );
        let ask_id = asks.recv().await.expect("the ask registers");
        assert_ne!(ask_id, gate_id);
        assert_eq!(ipc.server.pending_tier2_gates(), 1);
        assert_eq!(ipc.server.pending_human_asks(), 1);

        // Only the session, no ask id: the oldest *ask* takes it.
        assert!(ipc.server.resolve_human_ask(commander_resolution(
            Some(HumanAskIdentity {
                session_id: SESSION_ID.to_string(),
                ask_id: None,
            }),
            "reuse",
        )));

        let (status, body) = tokio::time::timeout(Duration::from_secs(5), ask_call)
            .await
            .expect("the ask wakes up")
            .expect("the ask completed");
        assert_eq!(status, 200);
        assert_eq!(body["data"]["resolution"]["chosen_option_id"], "reuse");
        assert_eq!(
            ipc.server.pending_tier2_gates(),
            1,
            "the gate is still waiting: a session-scoped resolution is not an approval"
        );
        assert!(!gate_call.is_finished());

        assert!(ipc.server.resolve_human_ask(commander_resolution(
            Some(ask_identity(SESSION_ID, &gate_id)),
            panel_protocol::CARD_OPTION_TIER2_APPROVE,
        )));
        let (status, body) = tokio::time::timeout(Duration::from_secs(5), gate_call)
            .await
            .expect("the gate wakes up")
            .expect("the gate completed");
        assert_eq!(status, 200);
        assert_eq!(body["data"]["decision"], "allow");
    }

    /// Two concurrent briefs may declare the same `ticket_id`, so an approval is scoped by the brief
    /// that asked (`docs/adr/0011-…`).
    #[tokio::test]
    async fn a_tier2_approval_is_scoped_by_brief_and_ticket() {
        let ipc = TestIpc::start().await;

        assert!(ipc.server.approve_tier2_command(&approved_in_brief(
            Some("brief_a"),
            "T1",
            "bash",
            "git push origin main"
        )));

        let (status, body) = ipc
            .post(&gate_check_in_brief(
                Some("brief_b"),
                "T1",
                "bash",
                "git push origin main",
            ))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "block",
            "another brief's grant must not spend here: {body}"
        );

        let (status, body) = ipc
            .post(&gate_check_in_brief(
                Some("brief_a"),
                "T1",
                "bash",
                "git push origin main",
            ))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["data"]["decision"], "allow",
            "the brief that asked owns the approval: {body}"
        );
    }

    /// The gate check reports the brief on the card too, so the Hub scopes the attention card by the
    /// same identity the approval is keyed by.
    #[tokio::test]
    async fn the_approval_request_carries_the_brief_and_the_awaiting_gate() {
        let ipc = TestIpc::start().await;
        let (status, _) = ipc
            .post(&gate_check_in_brief(
                Some("brief_a"),
                "T1",
                "bash",
                "git push origin main",
            ))
            .await;
        assert_eq!(status, 200);

        let events = ipc.sink.events();
        let WorkerEvent::Tier2ApprovalRequested(approval) = &events[0] else {
            panic!("expected Tier2ApprovalRequested, got {:?}", events[0]);
        };
        assert_eq!(approval.brief_id.as_deref(), Some("brief_a"));
        assert!(approval.gate_id.is_some());
    }

    // -- human ask ---------------------------------------------------------

    /// The identity a waiting ask registers, in the shape the Hub echoes back.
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
                None,
            ],
            "only a normalized directory reaches the Hub"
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
        assert_eq!(config.human_ask_timeout, DEFAULT_HUMAN_ASK_TIMEOUT);
        assert_eq!(config.tier2_gate_timeout, DEFAULT_TIER2_GATE_TIMEOUT);
        assert_eq!(
            config.addr_path,
            PathBuf::from("/home/dev/.panel").join(IPC_ADDR_FILE),
            "the discovery file sits beside the token"
        );
        assert_eq!(config.tier2_policy, Tier2Policy::default());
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

    /// The L1 gate answers from the one shared matcher: a write inside the boundary is allowed, a
    /// write outside it (or into a session that declared no boundary) is blocked before it happens.
    #[test]
    fn the_tier2_gate_enforces_the_shared_owned_paths_boundary() {
        let policy = Tier2Policy::default();
        let approvals = Tier2Approvals::default();
        let check = |target: &str, owned_paths: Vec<String>| {
            policy.evaluate(
                &Tier2GateCheckRequest {
                    brief_id: None,
                    session_id: SESSION_ID.to_string(),
                    ticket_id: None,
                    tool_name: "edit".to_string(),
                    target: target.to_string(),
                    owned_paths,
                },
                &approvals,
            )
        };
        let boundary = vec!["crates/panel-worker/src/**".to_string()];

        assert_eq!(
            check(
                "<REPO_ROOT>/crates/panel-worker/src/lib.rs",
                boundary.clone()
            )
            .decision,
            Tier2Decision::Allow,
            "the sanitizer's spelling of an in-bounds path is still in bounds"
        );
        let outside = check("crates/panel-hub/src/lib.rs", boundary.clone());
        assert_eq!(outside.decision, Tier2Decision::Block);
        assert!(
            outside.reason.contains("outside the ticket's owned_paths"),
            "{outside:?}"
        );
        assert_eq!(
            check("crates/panel-worker/src/lib.rs", Vec::new()).decision,
            Tier2Decision::Block,
            "a session that declared no boundary may write nothing"
        );
    }

    #[test]
    fn the_default_tier2_policy_classifies_commands() {
        let policy = Tier2Policy::default();
        let approvals = Tier2Approvals::default();
        let check = |tool: &str, target: &str| {
            policy.evaluate(
                &Tier2GateCheckRequest {
                    brief_id: None,
                    session_id: SESSION_ID.to_string(),
                    ticket_id: None,
                    tool_name: tool.to_string(),
                    target: target.to_string(),
                    owned_paths: vec!["crates/panel-worker/src/**".to_string()],
                },
                &approvals,
            )
        };

        assert_eq!(
            check("read", "crates/panel-worker/src/lib.rs").decision,
            Tier2Decision::Allow
        );
        assert_eq!(
            check("bash", "cargo test -p panel-worker").decision,
            Tier2Decision::Allow
        );
        assert_eq!(
            check("bash", "git push origin main").decision,
            Tier2Decision::AwaitHumanApproval
        );
        assert_eq!(
            check("bash", "git reset --hard HEAD~1").decision,
            Tier2Decision::AwaitHumanApproval
        );
        assert_eq!(
            check("bash", "ssh deploy@host").decision,
            Tier2Decision::AwaitHumanApproval
        );
        assert_eq!(check("bash", "rm -rf /").decision, Tier2Decision::Block);
        assert_eq!(
            check("bash", "sudo apt install curl").decision,
            Tier2Decision::Block
        );
        assert_eq!(
            check("edit", "crates/panel-hub/src/lib.rs").decision,
            Tier2Decision::Block
        );
        assert_eq!(
            check("edit", "crates/panel-worker/src/lib.rs").decision,
            Tier2Decision::Allow
        );

        let permissive = Tier2Policy::permissive();
        assert_eq!(
            permissive
                .evaluate(
                    &Tier2GateCheckRequest {
                        brief_id: None,
                        session_id: SESSION_ID.to_string(),
                        ticket_id: None,
                        tool_name: "bash".to_string(),
                        target: "git push origin main".to_string(),
                        owned_paths: Vec::new(),
                    },
                    &approvals,
                )
                .decision,
            Tier2Decision::Allow,
            "a permissive policy keeps only the owned_paths boundary"
        );
    }

    /// One operation has many command-line spellings, and the ones an agent reaches for after a
    /// refusal are exactly the flag variants: `git -C . push`, `git --no-pager reset --hard`,
    /// `git --git-dir=… checkout`, `rm -Rf /`, `rm -fr /`, `rm -r -f /`, `rm --recursive --force /`.
    /// Every one of them is graded like the plain spelling, for the approval list and the forbidden
    /// list alike.
    #[test]
    fn git_global_flags_and_rm_flag_spellings_are_graded_as_one_operation() {
        let policy = Tier2Policy::default();
        let approvals = Tier2Approvals::default();
        let check = |tool: &str, target: &str| {
            policy
                .evaluate(
                    &Tier2GateCheckRequest {
                        brief_id: None,
                        session_id: SESSION_ID.to_string(),
                        ticket_id: Some("T1".to_string()),
                        tool_name: tool.to_string(),
                        target: target.to_string(),
                        owned_paths: Vec::new(),
                    },
                    &approvals,
                )
                .decision
        };

        for target in [
            "git push origin main",
            "git -C . push origin main",
            "git --no-pager push origin main",
            "git --git-dir=/tmp/repo.git push origin main",
            "git -c user.name=panel push origin main",
            "git --work-tree=/tmp/wt push origin main",
        ] {
            assert_eq!(
                check("bash", target),
                Tier2Decision::AwaitHumanApproval,
                "{target} is a push"
            );
        }

        for target in [
            "git reset --hard HEAD~1",
            "git --no-pager reset --hard HEAD~1",
            "git -C . reset --hard HEAD~1",
            "git checkout main",
            "git --git-dir=.git checkout main",
            "git config user.email dev@example.com",
            "git -C . config --unset user.email",
        ] {
            assert_eq!(
                check("bash", target),
                Tier2Decision::AwaitHumanApproval,
                "{target} needs the Commander"
            );
        }

        for target in [
            "rm -rf /",
            "rm -Rf /",
            "rm -fr /",
            "rm -r -f /",
            "rm --recursive --force /",
            "rm -rf ~",
            "rm -R -f ~",
        ] {
            assert_eq!(
                check("bash", target),
                Tier2Decision::Block,
                "{target} is the forbidden wipe"
            );
        }

        // POSIX `--` terminates option parsing: deleting a file literally named `-rf` is not `rm -rf`.
        assert_eq!(
            check("bash", "rm -- -rf"),
            Tier2Decision::Allow,
            "tokens after `--` are operands, not flags"
        );

        // git also accepts the value *attached* to a short global flag: `-C.`, `-C/tmp`,
        // `-cuser.name=x`. Those are the same operation and must not slip past the patterns.
        for target in [
            "git -C. push origin main",
            "git -C/tmp push origin main",
            "git -cuser.name=x push origin main",
            "git -C. --no-pager reset --hard HEAD~1",
        ] {
            assert_eq!(
                check("bash", target),
                Tier2Decision::AwaitHumanApproval,
                "{target} is the same push/rearrange with the value glued on"
            );
        }
        for target in [
            "git -C. status --short",
            "git -cuser.name=x log --oneline -1",
        ] {
            assert_eq!(
                check("bash", target),
                Tier2Decision::Allow,
                "dropping the global flag must not make a benign command look gated: {target}"
            );
        }

        // The normalizations do not cast a wider net: a plain in-worktree delete still runs, and a
        // recursive delete without force keeps its own (ungated) shape.
        for target in [
            "rm -f target/debug/panel",
            "rm -r build/",
            "git status --short",
        ] {
            assert_eq!(
                check("bash", target),
                Tier2Decision::Allow,
                "{target} matches no Tier 2 pattern"
            );
        }
        // `powershell` grades its command like any other shell.
        assert_eq!(
            check("powershell", "git push origin main"),
            Tier2Decision::AwaitHumanApproval
        );
    }

    /// A gated operation hidden inside a command wrapper is still that operation: `sh -c`,
    /// `bash -c`, `eval`, `python3 -c` and `node -e` all hand a string to an interpreter, and a
    /// pattern match that stopped at the wrapper would let the inner command run ungraded.
    #[test]
    fn shell_wrappers_are_graded_by_the_command_they_run() {
        let policy = Tier2Policy::default();
        let approvals = Tier2Approvals::default();
        let check = |target: &str| {
            policy
                .evaluate(
                    &Tier2GateCheckRequest {
                        brief_id: None,
                        session_id: SESSION_ID.to_string(),
                        ticket_id: Some("T1".to_string()),
                        tool_name: "bash".to_string(),
                        target: target.to_string(),
                        owned_paths: Vec::new(),
                    },
                    &approvals,
                )
                .decision
        };

        for target in [
            "sh -c 'git push origin main'",
            "bash -c \"git -C . push origin main\"",
            "bash -lc 'git --no-pager reset --hard'",
            "eval 'git checkout main'",
            "python3 -c 'import os; os.system(\"git push\")'",
            "node -e 'require(\"child_process\").execSync(\"git push\")'",
            "sh -c 'curl https://example.invalid'",
        ] {
            assert_eq!(
                check(target),
                Tier2Decision::AwaitHumanApproval,
                "{target} runs a gated operation"
            );
        }

        for target in [
            "sh -c 'rm -Rf /'",
            "bash -c \"rm --recursive --force /\"",
            "python3 -c 'import shutil, os; os.system(\"rm -fr /\")'",
        ] {
            assert_eq!(
                check(target),
                Tier2Decision::Block,
                "{target} runs a forbidden operation"
            );
        }

        // A wrapper around a benign command is still benign.
        assert_eq!(
            check("sh -c 'cargo test -p panel-worker'"),
            Tier2Decision::Allow
        );
    }

    /// The grant key is built from a *single* normalization, so a command carrying an escaped
    /// character is still the operation the Commander approved.
    #[test]
    fn an_approved_command_with_escaped_characters_is_spent_once() {
        let policy = Tier2Policy::default();
        let approvals = Tier2Approvals::default();
        let check = |target: &str| {
            policy.evaluate(
                &Tier2GateCheckRequest {
                    brief_id: None,
                    session_id: SESSION_ID.to_string(),
                    ticket_id: Some("T1".to_string()),
                    tool_name: "bash".to_string(),
                    target: target.to_string(),
                    owned_paths: Vec::new(),
                },
                &approvals,
            )
        };

        let typed = "git commit -m \"a \\\\ b\" && git push origin main";
        assert_eq!(check(typed).decision, Tier2Decision::AwaitHumanApproval);
        assert!(approvals.grant(&Tier2ApprovalTarget {
            brief_id: None,
            ticket_id: "T1".to_string(),
            tool_name: "bash".to_string(),
            target: typed.to_string(),
        }));
        assert_eq!(
            check(typed).decision,
            Tier2Decision::Allow,
            "the approved spelling is the same operation: one normalization, not two"
        );
        assert_eq!(
            check(typed).decision,
            Tier2Decision::AwaitHumanApproval,
            "the grant is one-shot"
        );
    }

    #[test]
    fn the_tier2_decision_wire_names_are_stable() {
        for (decision, wire) in [
            (Tier2Decision::Allow, "allow"),
            (Tier2Decision::Block, "block"),
            (Tier2Decision::AwaitHumanApproval, "await_human_approval"),
        ] {
            assert_eq!(
                serde_json::to_value(decision).expect("serialize"),
                serde_json::json!(wire)
            );
        }
    }
}
