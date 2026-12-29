//! Session-mode Stage 3 `/skill:pi-matt-implement-flow` runner, isolated `IntegrationWorktree`
//! preparation (`ADR-0016`), incremental ledger projection, single-card `ask_human_decision` pause
//! catching (`ADR-0017`), and branch-aware Stage 4 acceptance / teardown.
//!
//! 1. **Isolated preparation (`prepare_branch`)**: syncs `.scratch/<brief_id>/issues/` via
//!    [`spec_materializer::sync_ticket_dag`], ensures `<worktrees_dir>/<project_id>/<brief_id>-integration`
//!    on `panel/<brief_id>/integration` cut from `refs/heads/<target_branch>` without running
//!    `git checkout` in `repo_root`, mirrors `.scratch/<brief_id>/` into it, and commits
//!    `command.domain_doc_draft` (`GLOSSARY.md` + `docs/adr/`) inside that isolated worktree.
//! 2. **Orchestrator session (`run_session`)**: spawns a managed `pi` process with
//!    `cwd = <brief_id>-integration`, `PANEL_PROFILE=implement_flow_orchestrator`, and
//!    unbounded timeout by default (`agent_turn_timeout: None`), tailing
//!    `.pi/matt-implement/<brief_id>/events.jsonl` and `ledger.md` into sanitized
//!    [`WorkerEvent::ImplementFlowLedgerUpdated`] events.
//! 3. **Single-card pause catching with settle keep-alive and poll-driven completion
//!    (`ADR-0017`, `ADR-0021`)**: L1 `ask_human_decision` via `local_ipc`, suppressing any
//!    duplicate turn-end fallback [`WorkerEvent::HumanDecisionRequested`] while an open L1 ask is
//!    already parked or when the session was cancelled/aborted. The main loop keys lifecycle
//!    decisions on [`AgentTelemetryEvent::SessionSettled`] instead of `agent_end`, but completion
//!    is **decoupled from settle**: the shared
//!    [`ImplementFlowRunner::poll_ledger_and_judge`] step runs on every trigger (`tick`,
//!    `TurnCompleted`, `SessionSettled`, and the exit paths) and the first observation of a sealed
//!    ledger with all ticket rows `done` enters the completion path — a lost or reordered settle
//!    can never hang the run. A settle without completion keeps the `ADR-0021` semantics: live
//!    detached subagent runs keep the session alive waiting for pi-subagents' native wake, no
//!    active runs emit the fallback card once per pause without killing the session, and only
//!    [`AgentTelemetryEvent::ProcessExited`] (or a closed channel / rejected command) reaches the
//!    dead-session pause path.
//! 4. **Session retention until sign-off**: the completion path only pushes
//!    [`WorkerEvent::ImplementFlowCompleted`] and the Stage 4 acceptance bundle — the
//!    `PiManagedSession` stays registered in the [`SessionRegistry`] for continued questioning
//!    and is dropped only by sign-off (`FinalizeAcceptance`), cancel, or abort.
//! 5. **Branch-aware Stage 4 acceptance, rework & teardown**: runs `global_acceptance_cmds` on a
//!    detached checkout, merges safely (`git merge` directly in `repo_root` when cleanly checked out
//!    on `target_branch`, failing with `AcceptanceFinalizeFailed` if dirty, or detached CAS merge
//!    when on another branch), archives `.pi/matt-implement/<brief_id>/`, marks `.scratch/<brief_id>/spec.md`,
//!    and surgically cleans up brief-owned worktrees.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use panel_protocol::{
    AcceptanceBundle, AcceptanceBundleReadyEvent, AcceptanceFinalizeFailedEvent,
    AcceptanceFinalizedEvent, AcceptanceGatePhase, AcceptanceGateStatus, AttentionResolution,
    ContractChange, ContractDiffSummary, FileDiffSummary, FinalizeAcceptanceCommand,
    FinalizeAcceptanceMode, HumanDecisionRequestedEvent, ImplementFlowCompletedEvent,
    ImplementFlowFailedEvent, ImplementFlowLedgerSnapshot, ImplementFlowLedgerUpdatedEvent,
    ImplementFlowRunState, ImplementFlowTicketRow, PreFlightDirtyTreeEvent,
    PrepareImplementFlowBranchCommand, ReconcileIntegrationCommand,
    ResolveConflictWithAgentCommand, VerifyCmdResult, VerifyPhase, VerifyReport, WorkerEvent,
    WorkerEventEnvelope, WorktreeCleanupFailedEvent, CARD_OPTION_CUSTOM_DECISION,
    CONFLICT_RESOLUTION_SESSION_PREFIX,
};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{broadcast, Mutex};

use crate::active_subagents::{ActiveSubagentProbe, FileActiveSubagentProbe};
use crate::daemon::{LiveSessionGuard, SessionRegistry};
use crate::drivers::process_group;
use crate::drivers::{
    AgentDriver, AgentSessionProfile, AgentTelemetryEvent, DriverError, ManagedAgentSession,
    SpawnConfig,
};
use crate::hub_link::{HubLinkError, OutboundEventSink};
use crate::local_ipc::RunningLocalIpc;
use crate::now_unix_millis;
use crate::sanitizer::{Sanitizer, SanitizerError, REPO_ROOT_PLACEHOLDER};
use crate::spec_materializer::{self, MaterializeError};
use crate::worktree_mgr::{WorktreeError, WorktreeManager};

/// Legacy default timeout constant retained for backwards compatibility.
pub const DEFAULT_IMPLEMENT_FLOW_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Default timeout for a single `global_acceptance_cmds` entry.
pub const DEFAULT_VERIFY_CMD_TIMEOUT: Duration = Duration::from_secs(300);

/// Default number of output lines kept per `VerifyCmdResult::log_tail`.
pub const DEFAULT_LOG_TAIL_LINES: usize = 80;

/// Maximum bytes kept in `VerifyCmdResult::log_tail`.
const MAX_LOG_TAIL_BYTES: usize = 16 * 1024;

/// Exit code reported for a `global_acceptance_cmds` entry that timed out.
pub const TIMED_OUT_EXIT_CODE: i32 = 124;

/// Default interval for incremental `.pi/matt-implement/<brief_id>/` tailing (also used as the
/// initial polling interval when `notify` initialization degrades).
pub const DEFAULT_LEDGER_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Default debounce window coalescing bursts of filesystem events inside `flow_dir`.
pub const DEFAULT_LEDGER_DEBOUNCE_WINDOW: Duration = Duration::from_millis(75);

/// Default dynamic backoff schedule for the low-overhead safety-net timer when `notify` is active.
pub const DEFAULT_LEDGER_BACKOFF_SCHEDULE: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// Marker written under `~/.panel/state/<project_id>/<brief_id>/stage4-offered`.
const STAGE4_OFFER_MARKER: &str = "stage4-offered";

/// Directory-name suffix of the requirement-dedicated integration worktree
/// (`<worktrees_dir>/<project_id>/<brief_id>-integration`).
const INTEGRATION_WORKTREE_SUFFIX: &str = "-integration";

const ACCEPTANCE_CHECKOUT_SUFFIX: &str = "acceptance";
const FINALIZE_CHECKOUT_SUFFIX: &str = "finalize";

/// Fixed Git identity used for daemon-authored pre-flight / finalize commits.
const DAEMON_GIT_IDENTITY: [&str; 6] = [
    "-c",
    "user.name=Panel Worker",
    "-c",
    "user.email=panel-worker@localhost",
    "-c",
    "commit.gpgsign=false",
];

/// Returns the deterministic `PANEL_SESSION_ID` for a brief's Stage 3 orchestrator.
pub fn implement_flow_session_id(brief_id: &str) -> String {
    format!("implement-flow-{brief_id}")
}

/// Returns the deterministic Git tag name for `TagArchive` sign-off.
pub fn acceptance_tag(brief_id: &str) -> String {
    format!("panel/{brief_id}/accepted")
}

/// Spawn settings for managed `implement_flow_orchestrator` sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSpawnDefaults {
    /// Loopback IPC base URL (`http://127.0.0.1:<port>`).
    pub ipc_url: String,
    /// `0600` IPC token.
    pub ipc_token: String,
    /// Path to the `pi` executable.
    pub pi_binary_path: PathBuf,
}

/// Mode in which [`ImplementFlowRunner::run_session`] launches `/skill:pi-matt-implement-flow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplementFlowMode {
    /// Fresh Stage 3 run on `panel/<brief_id>/integration`.
    Initial,
    /// Cold Resume with the Commander's `AttentionResolution`.
    ColdResume(Box<AttentionResolution>),
    /// Stage 4 Reject & Rework with the Commander's Git-review feedback.
    Stage4Rework {
        /// Commander feedback explaining what must be fixed.
        feedback: String,
    },
}

/// Result of [`ImplementFlowRunner::prepare_branch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreFlightOutcome {
    /// Unrelated dirty files were found in `repo_root`; `PreFlightDirtyTree` was emitted.
    DirtyTreePaused(PreFlightDirtyTreeEvent),
    /// Working tree is clean (and domain docs were committed onto `integration_branch`).
    ReadyToRun {
        /// Branch name (`panel/<brief_id>/integration`).
        integration_branch: String,
        /// Whether `GLOSSARY.md` / `docs/adr/` were committed during pre-flight.
        committed_docs: bool,
    },
}

/// Outcome of the [`ImplementFlowRunner::drive_and_tail`] keep-alive loop.
enum DriveOutcome {
    /// The shared completion judgment (run on every trigger: FS event, safety-net tick,
    /// `TurnCompleted`, `SessionSettled`, and the exit paths) saw a sealed ledger with every
    /// ticket row `done`.
    Complete(ImplementFlowLedgerSnapshot),
    /// The session process really ended (or the event channel closed) with the run incomplete;
    /// carries the fallback card emitted (or suppressed and marked) during the run, if any.
    Exited(Option<HumanDecisionRequestedEvent>),
}

/// Result of a single [`ImplementFlowRunner::poll_ledger_and_judge`] pass.
struct PollOutcome {
    complete_candidate: Option<ImplementFlowLedgerSnapshot>,
    changed: bool,
}

/// Shared context and incremental tail cursor for polling a brief's ledger during a session.
struct LedgerTailState<'a> {
    project_id: &'a str,
    brief_id: &'a str,
    integration_branch: &'a str,
    flow_dir: &'a Path,
    sanitizer: &'a Sanitizer,
    followup_start_head: Option<&'a str>,
    events_offset: u64,
    active_summary: String,
    last_emitted: Option<ImplementFlowLedgerSnapshot>,
}

impl<'a> LedgerTailState<'a> {
    fn new(
        project_id: &'a str,
        brief_id: &'a str,
        integration_branch: &'a str,
        flow_dir: &'a Path,
        sanitizer: &'a Sanitizer,
        followup_start_head: Option<&'a str>,
    ) -> Self {
        Self {
            project_id,
            brief_id,
            integration_branch,
            flow_dir,
            sanitizer,
            followup_start_head,
            events_offset: 0,
            active_summary: String::new(),
            last_emitted: None,
        }
    }

    async fn poll_and_maybe_complete(
        &mut self,
        runner: &ImplementFlowRunner,
        settled: bool,
    ) -> Result<Option<ImplementFlowLedgerSnapshot>, ImplementFlowError> {
        let outcome = runner.poll_ledger_and_judge(self);
        runner
            .completion_if_ready(self, outcome.complete_candidate, settled)
            .await
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SafetyTick {
    changed: bool,
    next_delay: Duration,
}

/// Dynamic backoff schedule state for the safety-net timer.
#[derive(Debug, Clone)]
struct DynamicBackoff {
    schedule: Vec<Duration>,
    index: usize,
}

impl DynamicBackoff {
    fn new(schedule: Vec<Duration>) -> Self {
        let schedule = if schedule.is_empty() {
            DEFAULT_LEDGER_BACKOFF_SCHEDULE.to_vec()
        } else {
            schedule
        };
        Self { schedule, index: 0 }
    }

    fn current(&self) -> Duration {
        self.schedule[self.index.min(self.schedule.len() - 1)]
    }

    fn escalate(&mut self) -> Duration {
        if self.index + 1 < self.schedule.len() {
            self.index += 1;
        }
        self.current()
    }

    fn reset(&mut self) -> Duration {
        self.index = 0;
        self.current()
    }
}

fn reset_safety_timer(
    backoff: &mut DynamicBackoff,
    safety_sleep: std::pin::Pin<&mut tokio::time::Sleep>,
) {
    let delay = backoff.reset();
    safety_sleep.reset(tokio::time::Instant::now() + delay);
}

/// Builds a controlled exponential backoff schedule when `notify` fails to initialize.
fn degraded_backoff_schedule(initial: Duration, target_schedule: &[Duration]) -> Vec<Duration> {
    let cap = target_schedule
        .last()
        .copied()
        .unwrap_or(Duration::from_secs(60))
        .max(initial);
    let mut schedule = Vec::new();
    let mut cur = initial.max(Duration::from_millis(1));
    while cur < cap {
        schedule.push(cur);
        cur = cur.saturating_mul(2).min(cap);
    }
    schedule.push(cap);
    schedule
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cursor = path;
    loop {
        if cursor.is_dir() {
            return Some(cursor.to_path_buf());
        }
        cursor = cursor.parent()?;
    }
}

fn next_path_component(flow_dir: &Path, watched: &Path) -> Option<OsString> {
    let rel = flow_dir.strip_prefix(watched).ok()?;
    rel.components()
        .next()
        .map(|c| c.as_os_str().to_os_string())
}

fn is_relevant_flow_event(kind: &EventKind) -> bool {
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any | EventKind::Other => true,
        EventKind::Modify(ModifyKind::Metadata(_)) | EventKind::Access(_) => false,
        EventKind::Modify(_) => true,
    }
}

fn is_relevant_ancestor_event(event: &Event, next_component: Option<&OsString>) -> bool {
    let relevant_kind = matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Modify(ModifyKind::Name(_))
            | EventKind::Remove(_)
            | EventKind::Any
            | EventKind::Other
    );
    if !relevant_kind {
        return false;
    }
    if event.paths.is_empty() {
        return true;
    }
    match next_component {
        Some(expected) => event
            .paths
            .iter()
            .any(|path| path.file_name() == Some(expected.as_os_str())),
        None => true,
    }
}

struct WatchTargetState {
    watching_flow_dir: bool,
    next_component: Option<OsString>,
}

/// Directory-level `notify` watcher for `.pi/matt-implement/<brief_id>/` with deferred directory
/// creation upgrade and trailing-edge debounce coalescing (bounded by `max_debounce_wait`).
struct FlowDirWatcher {
    flow_dir: PathBuf,
    debounce_window: Duration,
    max_debounce_wait: Duration,
    watcher: RecommendedWatcher,
    watched_path: Option<PathBuf>,
    state: Arc<StdMutex<WatchTargetState>>,
    pending_event: Arc<AtomicBool>,
    signal: Arc<tokio::sync::Notify>,
    debounce_deadline: Option<tokio::time::Instant>,
    debounce_max_deadline: Option<tokio::time::Instant>,
}

impl FlowDirWatcher {
    fn new(flow_dir: &Path, debounce_window: Duration) -> notify::Result<Self> {
        let initial_target = nearest_existing_ancestor(flow_dir)
            .ok_or_else(|| notify::Error::path_not_found().add_path(flow_dir.to_path_buf()))?;
        let watching_flow_dir = initial_target == flow_dir;
        let next_component = if watching_flow_dir {
            None
        } else {
            next_path_component(flow_dir, &initial_target)
        };
        let state = Arc::new(StdMutex::new(WatchTargetState {
            watching_flow_dir,
            next_component,
        }));
        let pending_event = Arc::new(AtomicBool::new(false));
        let signal = Arc::new(tokio::sync::Notify::new());

        let cb_state = Arc::clone(&state);
        let cb_pending = Arc::clone(&pending_event);
        let cb_signal = Arc::clone(&signal);
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                let should_wake = match res {
                    Err(_) => true,
                    Ok(event) => {
                        if event.need_rescan() {
                            true
                        } else {
                            let guard = cb_state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if guard.watching_flow_dir {
                                is_relevant_flow_event(&event.kind)
                            } else {
                                is_relevant_ancestor_event(&event, guard.next_component.as_ref())
                            }
                        }
                    }
                };
                if should_wake {
                    cb_pending.store(true, Ordering::Release);
                    cb_signal.notify_one();
                }
            },
            notify::Config::default(),
        )?;
        watcher.watch(&initial_target, RecursiveMode::NonRecursive)?;

        let mut this = Self {
            flow_dir: flow_dir.to_path_buf(),
            debounce_window,
            max_debounce_wait: debounce_window.saturating_mul(4),
            watcher,
            watched_path: Some(initial_target),
            state,
            pending_event,
            signal,
            debounce_deadline: None,
            debounce_max_deadline: None,
        };
        // Re-check immediately in case child directories appeared concurrently with `watch()`.
        this.sync_watch_target();
        Ok(this)
    }

    #[cfg(test)]
    fn watched_path(&self) -> Option<&Path> {
        self.watched_path.as_deref()
    }

    fn sync_watch_target(&mut self) {
        for _ in 0..16 {
            let Some(target) = nearest_existing_ancestor(&self.flow_dir) else {
                break;
            };
            if self.watched_path.as_deref() == Some(target.as_path()) {
                break;
            }
            if self
                .watcher
                .watch(&target, RecursiveMode::NonRecursive)
                .is_err()
            {
                break;
            }
            let old = self.watched_path.replace(target.clone());
            {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.watching_flow_dir = target == self.flow_dir;
                guard.next_component = if guard.watching_flow_dir {
                    None
                } else {
                    next_path_component(&self.flow_dir, &target)
                };
            }
            if let Some(old_path) = old {
                if old_path != target {
                    let _ = self.watcher.unwatch(&old_path);
                }
            }
        }
    }

    /// Waits for the next debounced filesystem event. Cancellation-safe for `tokio::select!`.
    async fn next_event(&mut self) {
        loop {
            match self.debounce_deadline {
                None => {
                    if !self.pending_event.swap(false, Ordering::AcqRel) {
                        self.signal.notified().await;
                        if !self.pending_event.swap(false, Ordering::AcqRel) {
                            continue;
                        }
                    }
                    self.sync_watch_target();
                    if self.debounce_window.is_zero() {
                        return;
                    }
                    let now = tokio::time::Instant::now();
                    self.debounce_deadline = Some(now + self.debounce_window);
                    self.debounce_max_deadline = Some(now + self.max_debounce_wait);
                }
                Some(dl) => {
                    let effective_dl = self
                        .debounce_max_deadline
                        .map_or(dl, |max_dl| dl.min(max_dl));
                    tokio::select! {
                        biased;
                        () = self.signal.notified() => {
                            if self.pending_event.swap(false, Ordering::AcqRel) {
                                self.sync_watch_target();
                                self.debounce_deadline =
                                    Some(tokio::time::Instant::now() + self.debounce_window);
                            }
                        }
                        () = tokio::time::sleep_until(effective_dl) => {
                            self.debounce_deadline = None;
                            self.debounce_max_deadline = None;
                            self.sync_watch_target();
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// Result of [`ImplementFlowRunner::run_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplementFlowRunOutcome {
    /// `/skill:pi-matt-implement-flow` reached `state: complete` (`final: ready`) and Stage 4 bundled.
    Completed {
        /// Head commit SHA on `panel/<brief_id>/integration`.
        head_commit_sha: String,
        /// Final sanitized ledger snapshot.
        snapshot: ImplementFlowLedgerSnapshot,
        /// Sanitized Stage 4 acceptance bundle. `None` when the durable `stage4-offered` marker
        /// already recorded this head, so the completion never produces a second
        /// `AcceptanceBundleReady` (ticket 02 idempotence).
        bundle: Option<AcceptanceBundle>,
    },
    /// Orchestrator paused/exited with `state != complete`; `HumanDecisionRequested` was emitted.
    PausedForHuman {
        /// Emitted question event.
        question: HumanDecisionRequestedEvent,
        /// Latest sanitized ledger snapshot, if any.
        snapshot: Option<ImplementFlowLedgerSnapshot>,
    },
}

/// Result of [`ImplementFlowRunner::complete_sealed_run`] (the restart reconcile of one brief
/// whose orchestrator session is gone but whose on-disk ledger reads sealed).
#[derive(Debug, Clone, PartialEq)]
pub struct RestartReconcileOutcome {
    /// Head commit SHA on `panel/<brief_id>/integration`.
    pub head_commit_sha: String,
    /// Sanitized ledger snapshot re-read from disk.
    pub snapshot: ImplementFlowLedgerSnapshot,
    /// The Stage 4 bundle uploaded by this pass. `None` when the durable `stage4-offered`
    /// marker already recorded the offer, so a repeated reconcile never produces a second
    /// `AcceptanceBundleReady` (ticket 03 idempotence).
    pub bundle: Option<AcceptanceBundle>,
}

/// Input to [`ImplementFlowRunner::stage4_accept`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage4Request {
    /// Owning project identifier.
    pub project_id: String,
    /// Accepted requirement brief identifier.
    pub brief_id: String,
    /// Target branch used to compute `file_diffs` and `contract_diffs`.
    pub target_branch: String,
    /// Commands run on a detached checkout of `panel/<brief_id>/integration`.
    pub global_acceptance_cmds: Vec<String>,
}

/// Return value of [`ImplementFlowRunner::stage4_accept`].
#[derive(Debug, Clone, PartialEq)]
pub struct Stage4Acceptance {
    /// Sanitized sign-off package.
    pub bundle: AcceptanceBundle,
    /// Enqueued `AcceptanceBundleReady` event envelope.
    pub envelope: WorkerEventEnvelope,
}

/// Return value of [`ImplementFlowRunner::reconcile_integration`] (ticket 02 re-sign-off).
#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileOutcome {
    /// Head commit SHA on `panel/<brief_id>/integration` after the reconcile.
    pub integration_head_sha: String,
    /// Whether merging `target_branch` created a new commit on the integration branch.
    pub merged: bool,
    /// The Stage 4 bundle re-offered by this reconcile. `None` when the head did not change,
    /// so the `stage4-offered` marker keeps the existing idempotence.
    pub bundle: Option<AcceptanceBundle>,
}

/// Return value of [`ImplementFlowRunner::finalize_acceptance`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeOutcome {
    /// Whether the integration branch was merged locally or archived as a tag.
    pub mode: FinalizeAcceptanceMode,
    /// Resulting commit SHA.
    pub commit_sha: String,
    /// Target branch updated by `LocalMerge`.
    pub target_branch: Option<String>,
    /// Tag created by `TagArchive`.
    pub tag: Option<String>,
}

/// Errors produced by [`ImplementFlowRunner`].
#[derive(Debug, thiserror::Error)]
pub enum ImplementFlowError {
    /// Worktree or branch validation failed.
    #[error("worktree error: {0}")]
    Worktree(#[from] WorktreeError),
    /// Materializing `.scratch/<brief_id>/issues/` failed.
    #[error("materializer error: {0}")]
    Materialize(#[from] MaterializeError),
    /// Managed `pi` driver failed.
    #[error("agent driver error: {0}")]
    Driver(#[from] DriverError),
    /// Queuing an event to `HubLink` failed.
    #[error("outbound event queue error: {0}")]
    Outbound(#[from] HubLinkError),
    /// A `git` command failed.
    #[error("`{command}` failed{}: {stderr}", .status.map(|code| format!(" with exit code {code}")).unwrap_or_default())]
    Git {
        /// Full command string.
        command: String,
        /// Process exit code, if any.
        status: Option<i32>,
        /// Captured stderr.
        stderr: String,
    },
    /// Filesystem I/O failed.
    #[error("{path} could not be used: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// Invalid request arguments.
    #[error("invalid implement-flow request: {0}")]
    InvalidRequest(String),
    /// `pi` rejected the RPC prompt.
    #[error("session {session_id} rejected prompt: {error}")]
    AgentCommandRejected {
        /// Managed session id.
        session_id: String,
        /// Error string from `pi`.
        error: String,
    },
    /// Orchestrator exceeded `agent_turn_timeout`.
    #[error("session {session_id} timed out after {after:?}")]
    AgentTurnTimedOut {
        /// Managed session id.
        session_id: String,
        /// Configured timeout.
        after: Duration,
    },
    /// Sanitizer rejected a payload.
    #[error("sanitizer rejected payload: {0}")]
    Sanitizer(#[from] SanitizerError),
    /// `FinalizeAcceptance` named a commit that `integration_branch` no longer points at.
    #[error("finalize was requested for {signed_off} but {integration_branch} is at {actual}")]
    SignedOffCommitMismatch {
        /// `panel/<brief_id>/integration`.
        integration_branch: String,
        /// Signed-off commit SHA.
        signed_off: String,
        /// Actual commit SHA.
        actual: String,
    },
    /// `target_branch` already contains `integration_commit_sha`.
    #[error("{target_branch} at {target_head} cannot fast-forward to {integration_commit_sha}")]
    NotFastForward {
        /// Target branch name.
        target_branch: String,
        /// Current head of `target_branch`.
        target_head: String,
        /// Signed-off integration commit SHA.
        integration_commit_sha: String,
    },
    /// Merging into `target_branch` hit a Git merge conflict.
    #[error(
        "merging {integration_commit_sha} into {target_branch} at {target_head} conflicted: {reason}"
    )]
    MergeConflict {
        /// Target branch left untouched.
        target_branch: String,
        /// Unchanged head commit of `target_branch`.
        target_head: String,
        /// Signed-off integration commit.
        integration_commit_sha: String,
        /// Conflicted files.
        files: Vec<String>,
        /// Sanitized conflict diagnostic.
        reason: String,
    },
    /// `ReconcileIntegration` hit a conflict merging `target_branch` into the integration branch.
    /// The integration branch was reset to its pre-merge head, so nothing was forced onto disk.
    #[error("merging {target_branch} into {integration_branch} conflicted: {reason}")]
    ReconcileMergeConflict {
        /// Integration branch left untouched.
        integration_branch: String,
        /// Target branch that could not be merged in.
        target_branch: String,
        /// Conflicted files.
        files: Vec<String>,
        /// Sanitized conflict diagnostic, including the unchanged integration head.
        reason: String,
    },
    /// `TagArchive` would overwrite an existing tag.
    #[error("tag {tag} already exists; refusing to move it")]
    TagExists {
        /// Tag name.
        tag: String,
    },
    /// `LocalMerge` refused to advance `target_branch` because `repo_root` has it checked out
    /// with uncommitted developer modifications or conflicts.
    #[error(
        "cannot local-merge into checked-out `{target_branch}` with uncommitted changes: {reason}"
    )]
    DirtyTargetCheckout {
        /// Checked-out target branch name.
        target_branch: String,
        /// Sanitized diagnostic explaining what files blocked the merge.
        reason: String,
    },
    /// Ticket 01: the Stage 4 pre-offer preflight (`git merge-tree`) found that
    /// `target_branch` cannot merge cleanly into the integration branch; no bundle was
    /// generated and the integration branch is untouched.
    #[error("merging {target_branch} into {integration_branch} would conflict: {reason}")]
    Stage4PreflightConflict {
        /// Integration branch, untouched.
        integration_branch: String,
        /// Target branch that cannot be merged in cleanly.
        target_branch: String,
        /// Conflicted files.
        files: Vec<String>,
        /// Sanitized conflict diagnostic, naming both heads.
        reason: String,
    },
    /// Ticket 01: the Stage 4 pre-offer sync (merging the preflight-clean `target_branch` into
    /// the integration branch) failed in the integration worktree; no bundle was generated.
    #[error(
        "syncing {target_branch} into {integration_branch} before the Stage 4 offer failed: {reason}"
    )]
    Stage4PreflightSyncFailed {
        /// Integration branch the merge into failed in.
        integration_branch: String,
        /// Target branch that was being merged in.
        target_branch: String,
        /// Sanitized diagnostic.
        reason: String,
    },
    /// Ticket 03: a conflict-resolution path (agent or manual retry) landed a resolution commit,
    /// but the re-run `global_acceptance_cmds` failed, so no new bundle was offered (the old
    /// offer stays in force and the failure is reported to the Hub).
    #[error(
        "acceptance failed on the resolved {integration_branch} head; no bundle was offered: {reason}"
    )]
    Stage4AcceptanceFailed {
        /// Integration branch the acceptance ran on.
        integration_branch: String,
        /// Sanitized acceptance failure summary (failing commands + output tails).
        reason: String,
    },
    /// Ticket 03: the `conflict_resolved_retry` reconcile was dispatched with a signed-off head,
    /// but the integration branch still points at it — nothing was resolved, so no bundle is
    /// re-offered and the Hub gets a failure it can reopen a conflict card from.
    #[error(
        "{integration_branch} is still at {head}; resolve the conflict on the integration branch and commit before retrying"
    )]
    ReconcileHeadUnchanged {
        /// Integration branch that has not moved.
        integration_branch: String,
        /// The head it still points at (the signed-off head the dispatch named).
        head: String,
    },
    /// Ticket 03: the conflict contains files outside the `docs/merge-conflict-policy.md`
    /// whitelist, so nothing was auto-resolved; a Commander question was opened instead.
    #[error(
        "conflict in {integration_branch} needs a Commander decision (non-whitelist files): {reason}"
    )]
    ConflictResolutionBlocked {
        /// Integration branch left untouched.
        integration_branch: String,
        /// Target branch that conflicts with it.
        target_branch: String,
        /// Conflicted files (whitelist + non-whitelist).
        files: Vec<String>,
        /// Sanitized diagnostic naming both heads and the non-whitelist files.
        reason: String,
    },
    /// Ticket 03: the conflict-resolution agent could not complete the whitelisted merge (it
    /// gave up, left unmerged paths, or never committed); the merge was aborted and the
    /// conflict reported honestly instead of being faked into success.
    #[error(
        "the conflict-resolution agent did not complete the merge on {integration_branch}: {reason}"
    )]
    ConflictResolutionAgentFailed {
        /// Integration branch, reset to its pre-merge head.
        integration_branch: String,
        /// Sanitized diagnostic describing what the agent left behind.
        reason: String,
    },
}

impl ImplementFlowError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Whether [`ImplementFlowRunner::finalize_acceptance`],
    /// [`ImplementFlowRunner::reconcile_integration`], [`ImplementFlowRunner::
    /// resolve_conflict_with_agent`], or the ticket-01 Stage 4 preflight has already emitted a
    /// [`WorkerEvent::AcceptanceFinalizeFailed`] for this error.
    pub fn already_emitted_finalize_failed(&self) -> bool {
        matches!(
            self,
            Self::MergeConflict { .. }
                | Self::ReconcileMergeConflict { .. }
                | Self::DirtyTargetCheckout { .. }
                | Self::Stage4PreflightConflict { .. }
                | Self::Stage4PreflightSyncFailed { .. }
                | Self::Stage4AcceptanceFailed { .. }
                | Self::ReconcileHeadUnchanged { .. }
                | Self::ConflictResolutionBlocked { .. }
                | Self::ConflictResolutionAgentFailed { .. }
        )
    }
}

/// Default bounded wait grace period for detached subagents during `FinalizeAcceptance` (`ADR-0024`).
pub const DEFAULT_SUBAGENT_DRAIN_GRACE: Duration = Duration::from_secs(15);
/// Default SIGTERM -> SIGKILL grace period when force-draining detached subagents (`ADR-0024`).
pub const DEFAULT_FORCE_KILL_GRACE: Duration = Duration::from_secs(5);

/// Session-mode Stage 3 `/pi-matt-implement-flow` runner and Stage 4 acceptance handler.
pub struct ImplementFlowRunner {
    worktrees: WorktreeManager,
    state_dir: PathBuf,
    driver: Arc<dyn AgentDriver>,
    outbound: Arc<dyn OutboundEventSink>,
    sanitizer: Sanitizer,
    agent: AgentSpawnDefaults,
    extension_paths: Vec<PathBuf>,
    sessions: Option<Arc<SessionRegistry>>,
    ipc: Option<Arc<RunningLocalIpc>>,
    active_subagents: Arc<dyn ActiveSubagentProbe>,
    agent_turn_timeout: Option<Duration>,
    verify_cmd_timeout: Duration,
    log_tail_lines: usize,
    ledger_poll_interval: Duration,
    ledger_debounce_window: Duration,
    ledger_backoff_schedule: Vec<Duration>,
    sandbox_mode: crate::sandbox::SandboxMode,
    sandbox_writable_paths: Vec<PathBuf>,
    max_acceptance_fix_attempts: u32,
    subagent_drain_grace: Duration,
    force_kill_grace: Duration,
    #[cfg(test)]
    safety_tick_tx: Option<tokio::sync::mpsc::UnboundedSender<SafetyTick>>,
}

impl std::fmt::Debug for ImplementFlowRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImplementFlowRunner")
            .field("repo_root", &self.worktrees.repo_root())
            .field("worktrees_dir", &self.worktrees.worktrees_dir())
            .field("agent_turn_timeout", &self.agent_turn_timeout)
            .field("verify_cmd_timeout", &self.verify_cmd_timeout)
            .finish_non_exhaustive()
    }
}

/// How a prompt is written into an existing managed session.
///
/// Fresh sessions take a plain `send_prompt`; acceptance-repair prompts are delivered as
/// steered feedback (`streamingBehavior: "steer"`) because a poll tick can observe a sealed
/// ledger while the agent is still processing its current turn — a plain prompt would be
/// rejected with "Agent is already processing", failing the whole Stage 3 run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptDelivery {
    Fresh,
    Steer,
}

impl ImplementFlowRunner {
    /// Creates a new [`ImplementFlowRunner`] for one project's repository.
    pub fn new(
        worktrees: WorktreeManager,
        driver: Arc<dyn AgentDriver>,
        outbound: Arc<dyn OutboundEventSink>,
        sanitizer: Sanitizer,
        agent: AgentSpawnDefaults,
    ) -> Self {
        let state_dir = worktrees
            .worktrees_dir()
            .parent()
            .unwrap_or_else(|| worktrees.worktrees_dir())
            .join("state");
        Self {
            worktrees,
            state_dir,
            driver,
            outbound,
            sanitizer,
            agent,
            extension_paths: Vec::new(),
            sessions: None,
            ipc: None,
            active_subagents: Arc::new(FileActiveSubagentProbe::from_env()),
            agent_turn_timeout: None,
            verify_cmd_timeout: DEFAULT_VERIFY_CMD_TIMEOUT,
            log_tail_lines: DEFAULT_LOG_TAIL_LINES,
            ledger_poll_interval: DEFAULT_LEDGER_POLL_INTERVAL,
            ledger_debounce_window: DEFAULT_LEDGER_DEBOUNCE_WINDOW,
            ledger_backoff_schedule: DEFAULT_LEDGER_BACKOFF_SCHEDULE.to_vec(),
            sandbox_mode: crate::sandbox::SandboxMode::Off,
            sandbox_writable_paths: Vec::new(),
            max_acceptance_fix_attempts: 2,
            subagent_drain_grace: DEFAULT_SUBAGENT_DRAIN_GRACE,
            force_kill_grace: DEFAULT_FORCE_KILL_GRACE,
            #[cfg(test)]
            safety_tick_tx: None,
        }
    }

    /// Overrides the bounded wait grace period for detached subagents during `FinalizeAcceptance`.
    pub fn with_subagent_drain_grace(mut self, grace: Duration) -> Self {
        self.subagent_drain_grace = grace;
        self
    }

    /// Overrides the `SIGTERM -> SIGKILL` grace period when force-killing detached subagents.
    pub fn with_force_kill_grace(mut self, grace: Duration) -> Self {
        self.force_kill_grace = grace;
        self
    }

    /// Configures Landlock sandbox mode for managed Stage 3/4 sessions and acceptance commands.
    pub fn with_sandbox_mode(mut self, mode: crate::sandbox::SandboxMode) -> Self {
        self.sandbox_mode = mode;
        self
    }

    /// Configures extra writable paths for the Landlock sandbox.
    pub fn with_sandbox_writable_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.sandbox_writable_paths = paths;
        self
    }

    /// Configures the bounded Stage 3 global acceptance self-repair retry limit (default `2`).
    pub fn with_max_acceptance_fix_attempts(mut self, max_attempts: u32) -> Self {
        self.max_acceptance_fix_attempts = max_attempts;
        self
    }

    fn sandbox_spec(
        &self,
        project_id: &str,
        brief_id: &str,
        worktree_path: &Path,
    ) -> crate::sandbox::ManagedSandboxSpec {
        let mut spec = crate::sandbox::ManagedSandboxSpec::new(
            self.sandbox_mode,
            self.worktrees.repo_root().to_path_buf(),
            self.worktrees.worktrees_dir().to_path_buf(),
            project_id,
            Some(brief_id.to_string()),
        )
        .with_worktree_path(worktree_path);
        spec.extra_writable_paths = self.sandbox_writable_paths.clone();
        spec
    }

    /// Overrides the durable state directory (`~/.panel/state`) for `stage4-offered` markers.
    pub fn with_state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.state_dir = state_dir.into();
        self
    }

    /// Attaches L1 extension paths passed via `--extension`.
    pub fn with_extension_paths(mut self, extension_paths: Vec<PathBuf>) -> Self {
        self.extension_paths = extension_paths;
        self
    }

    /// Attaches the daemon's [`SessionRegistry`] for `InjectFeedback` / `AbortSession`.
    pub fn with_session_registry(mut self, sessions: Arc<SessionRegistry>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// Attaches [`RunningLocalIpc`] so L1 `ask_human_decision` calls know their `brief_id`.
    pub fn with_local_ipc(mut self, ipc: Arc<RunningLocalIpc>) -> Self {
        self.ipc = Some(ipc);
        self
    }

    /// Overrides the active-subagent probe (default: [`FileActiveSubagentProbe::from_env`]).
    pub fn with_active_subagent_probe(mut self, probe: Arc<dyn ActiveSubagentProbe>) -> Self {
        self.active_subagents = probe;
        self
    }

    /// Overrides the orchestrator turn timeout (`Some(duration)`).
    pub fn with_agent_turn_timeout(mut self, timeout: Duration) -> Self {
        self.agent_turn_timeout = Some(timeout);
        self
    }

    /// Configures an optional orchestrator turn timeout (`None` = unbounded wait).
    pub fn with_optional_agent_turn_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.agent_turn_timeout = timeout;
        self
    }

    /// Returns the configured Stage 3 orchestrator turn timeout, if any.
    pub fn agent_turn_timeout(&self) -> Option<Duration> {
        self.agent_turn_timeout
    }

    /// Overrides the per-command `global_acceptance_cmds` timeout.
    pub fn with_verify_cmd_timeout(mut self, timeout: Duration) -> Self {
        self.verify_cmd_timeout = timeout;
        self
    }

    /// Overrides the incremental ledger polling interval (used as the initial interval when
    /// `notify` watcher initialization fails and falls back to controlled backoff polling).
    pub fn with_ledger_poll_interval(mut self, interval: Duration) -> Self {
        self.ledger_poll_interval = interval;
        self
    }

    /// Overrides the debounce window used by [`FlowDirWatcher`] to coalesce rapid FS events.
    pub fn with_ledger_debounce_window(mut self, window: Duration) -> Self {
        self.ledger_debounce_window = window;
        self
    }

    /// Overrides the dynamic backoff schedule used by the safety-net timer.
    pub fn with_ledger_backoff_schedule(mut self, schedule: Vec<Duration>) -> Self {
        if !schedule.is_empty() {
            self.ledger_backoff_schedule = schedule;
        }
        self
    }

    #[cfg(test)]
    fn with_safety_tick_observer(
        mut self,
        tx: tokio::sync::mpsc::UnboundedSender<SafetyTick>,
    ) -> Self {
        self.safety_tick_tx = Some(tx);
        self
    }

    /// Returns the runner's sanitizer.
    pub fn sanitizer(&self) -> &Sanitizer {
        &self.sanitizer
    }

    fn git(&self) -> Git {
        Git {
            repo_root: self.worktrees.repo_root().to_path_buf(),
            program: self.worktrees.git_program().to_path_buf(),
        }
    }

    fn emit(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, ImplementFlowError> {
        Ok(self.outbound.enqueue_event(event)?)
    }

    fn scrubbed_text(&self, raw: &str) -> String {
        self.sanitizer.scrub_str(raw)
    }

    /// Builds a per-session sanitizer mapping `active_worktree` and `repo_root` -> `<REPO_ROOT>`,
    /// `worktrees_dir` -> `<WORKTREES_DIR>`, and `home_dir` -> `<HOME>`.
    pub fn session_sanitizer(&self, active_worktree: &Path) -> Sanitizer {
        let mut cfg = self.sanitizer.config().clone();
        cfg.worktrees_dir = Some(self.worktrees.worktrees_dir().to_path_buf());
        cfg.active_worktree = Some(active_worktree.to_path_buf());
        Sanitizer::new(cfg)
    }

    /// Path to the durable Stage 4 offer marker (`~/.panel/state/<project>/<brief>/stage4-offered`).
    pub fn stage4_offer_path(&self, project_id: &str, brief_id: &str) -> PathBuf {
        self.state_dir
            .join(project_id)
            .join(brief_id)
            .join(STAGE4_OFFER_MARKER)
    }

    /// Records that Stage 4 acceptance has been offered for `(project_id, brief_id)`.
    pub fn record_stage4_offer(
        &self,
        project_id: &str,
        brief_id: &str,
        commit_sha: &str,
    ) -> std::io::Result<()> {
        let path = self.stage4_offer_path(project_id, brief_id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, format!("{commit_sha}\n"))
    }

    /// True if Stage 4 acceptance has already been offered for `(project_id, brief_id)`.
    pub fn stage4_offered(&self, project_id: &str, brief_id: &str) -> bool {
        self.stage4_offered_head(project_id, brief_id).is_some()
    }

    /// The integration head recorded in the durable `stage4-offered` marker, if any.
    ///
    /// Ticket 02: the marker records the head the offered bundle described, so the same head
    /// keeps the existing idempotence while a changed head is allowed to re-offer.
    pub fn stage4_offered_head(&self, project_id: &str, brief_id: &str) -> Option<String> {
        let raw = fs::read_to_string(self.stage4_offer_path(project_id, brief_id)).ok()?;
        let head = raw.trim();
        (!head.is_empty()).then(|| head.to_string())
    }

    /// Clears the Stage 4 offer marker (used by `HubCommand::ReworkStage4`).
    pub fn clear_stage4_offer(&self, project_id: &str, brief_id: &str) -> std::io::Result<()> {
        let path = self.stage4_offer_path(project_id, brief_id);
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Stage 2->3 pre-flight (`ADR-0016`):
    ///
    /// 1. Sync `command.execution_plan` into `repo_root/.scratch/<brief_id>/issues/`.
    /// 2. Ensure `<worktrees_dir>/<project_id>/<brief_id>-integration` on `panel/<brief_id>/integration`
    ///    cut from `refs/heads/<target_branch>` without running `git checkout` in `repo_root`.
    /// 3. Mirror `repo_root/.scratch/<brief_id>/` into the integration worktree.
    /// 4. Apply and commit `command.domain_doc_draft` (`GLOSSARY.md` + `docs/adr/`) inside the
    ///    integration worktree so `repo_root` stays untouched on the developer's current checkout.
    pub async fn prepare_branch(
        &self,
        command: &PrepareImplementFlowBranchCommand,
    ) -> Result<PreFlightOutcome, ImplementFlowError> {
        spec_materializer::validate_brief_id(&command.brief_id)?;
        let expected_branch = self.worktrees.integration_branch(&command.brief_id)?;
        let integration_branch = if command.integration_branch.trim().is_empty() {
            expected_branch
        } else {
            command.integration_branch.clone()
        };

        let repo_root = self.worktrees.repo_root();
        spec_materializer::sync_ticket_dag(repo_root, &command.execution_plan)?;

        let integration_worktree = self
            .worktrees
            .ensure_integration_worktree(
                &command.project_id,
                &command.brief_id,
                &command.target_branch,
                command.base_commit_sha.as_deref(),
            )
            .await?;

        sync_scratch_to_worktree(repo_root, &integration_worktree, &command.brief_id)?;

        if let Some(ref draft) = command.domain_doc_draft {
            spec_materializer::apply_domain_doc_draft(&integration_worktree, draft)?;
        }

        let git = self.git();
        let docs_status = inspect_git_status_in(&git, &integration_worktree).await?;
        let mut committed_docs = false;
        if !docs_status.domain_docs.is_empty() {
            let mut add_args: Vec<&str> = vec!["add", "--"];
            for doc in &docs_status.domain_docs {
                add_args.push(doc.as_str());
            }
            git.run_in(&integration_worktree, &add_args).await?;
            let has_staged = !git
                .execute(&integration_worktree, &["diff", "--cached", "--quiet"])
                .await?
                .status
                .success();
            if has_staged {
                let msg = format!(
                    "docs(panel): materialize Stage 2 glossary & ADRs for {}",
                    command.brief_id
                );
                git.run_in(&integration_worktree, &["commit", "-m", &msg])
                    .await?;
                committed_docs = true;
            }
        }

        Ok(PreFlightOutcome::ReadyToRun {
            integration_branch,
            committed_docs,
        })
    }

    /// Emits a sanitized `WorkerEvent::ImplementFlowFailed` event (`ADR-0017`).
    pub fn emit_implement_flow_failed(
        &self,
        project_id: &str,
        brief_id: &str,
        integration_branch: &str,
        error: &str,
    ) {
        let mut event = ImplementFlowFailedEvent {
            project_id: project_id.to_string(),
            brief_id: brief_id.to_string(),
            integration_branch: integration_branch.to_string(),
            error: error.to_string(),
        };
        if self.sanitizer.scrub_and_validate(&mut event).is_ok() {
            let _ = self.emit(WorkerEvent::ImplementFlowFailed(event));
        }
    }

    /// Runs session-mode `/skill:pi-matt-implement-flow` inside `<worktrees_dir>/<project_id>/<brief_id>-integration`.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_session(
        &self,
        project_id: &str,
        brief_id: &str,
        spec_path: &str,
        integration_branch: &str,
        target_branch: &str,
        global_acceptance_cmds: &[String],
        mode: ImplementFlowMode,
    ) -> Result<ImplementFlowRunOutcome, ImplementFlowError> {
        spec_materializer::validate_brief_id(brief_id)?;
        let repo_root = self.worktrees.repo_root();

        if matches!(mode, ImplementFlowMode::Stage4Rework { .. }) {
            if let Err(err) = self.clear_stage4_offer(project_id, brief_id) {
                eprintln!("panel-worker: could not clear stage4-offered for {brief_id}: {err}");
            }
        }

        let integration_worktree = self
            .worktrees
            .ensure_integration_worktree(project_id, brief_id, target_branch, None)
            .await?;
        sync_scratch_to_worktree(repo_root, &integration_worktree, brief_id)?;
        let session_sanitizer = self.session_sanitizer(&integration_worktree);

        let session_id = implement_flow_session_id(brief_id);
        let _ipc_guard = if let Some(ref ipc) = self.ipc {
            ipc.register_session_brief(session_id.clone(), brief_id.to_string());
            ipc.register_session_sanitizer(session_id.clone(), session_sanitizer.clone());
            Some(SessionIpcGuard {
                ipc: Arc::clone(ipc),
                session_id: session_id.clone(),
            })
        } else {
            None
        };

        let boxed_session = self
            .driver
            .spawn(SpawnConfig {
                session_id: session_id.clone(),
                cwd: integration_worktree.clone(),
                profile: AgentSessionProfile::ImplementFlowOrchestrator,
                ipc_url: self.agent.ipc_url.clone(),
                ipc_token: self.agent.ipc_token.clone(),
                pi_binary_path: self.agent.pi_binary_path.clone(),
                extension_paths: self.extension_paths.clone(),
                brief_id: Some(brief_id.to_string()),
                sandbox: Some(self.sandbox_spec(project_id, brief_id, &integration_worktree)),
            })
            .await?;

        let session = Arc::new(Mutex::new(boxed_session));
        let live_guard: Option<LiveSessionGuard> = self.sessions.as_ref().map(|registry| {
            registry.attach_live_session(&session_id, Arc::clone(&session));
            LiveSessionGuard::new(Arc::clone(registry), session_id.clone())
        });

        let prompt = build_implement_flow_prompt(brief_id, spec_path, integration_branch, &mode);
        let flow_dir = integration_worktree
            .join(".pi")
            .join("matt-implement")
            .join(brief_id);
        if matches!(mode, ImplementFlowMode::Stage4Rework { .. }) {
            let _ = save_acceptance_repair_state(&flow_dir, &AcceptanceRepairState::default());
            unseal_flow_ledger(&flow_dir, UnsealLevel::RequiresFinalReview)?;
        }
        // A follow-up prompt on an already-sealed ledger (Stage 4 Reject & Rework, or any resume
        // of a sealed run) must not treat that stale `state: complete` as completion of this
        // prompt: require a fresh commit on the integration branch plus a settled turn.
        let ledger_sealed_at_start = read_ledger_snapshot(
            &flow_dir,
            brief_id,
            integration_branch,
            "",
            &session_sanitizer,
        )
        .ok()
        .flatten()
        .is_some_and(|snapshot| is_run_complete(&snapshot));
        let followup_start_head =
            if matches!(mode, ImplementFlowMode::Stage4Rework { .. }) || ledger_sealed_at_start {
                Some(self.integration_head(integration_branch).await?)
            } else {
                None
            };
        let mut drive = self
            .drive_and_tail(
                project_id,
                brief_id,
                integration_branch,
                &flow_dir,
                &session_sanitizer,
                &session,
                &session_id,
                &prompt,
                followup_start_head,
                PromptDelivery::Fresh,
            )
            .await?;

        loop {
            match drive {
                DriveOutcome::Complete(mut final_snapshot) => {
                    let stage4_req = Stage4Request {
                        project_id: project_id.to_string(),
                        brief_id: brief_id.to_string(),
                        target_branch: target_branch.to_string(),
                        global_acceptance_cmds: global_acceptance_cmds.to_vec(),
                    };
                    match self
                        .evaluate_acceptance_gate(
                            &stage4_req,
                            &flow_dir,
                            &mut final_snapshot,
                            &session_sanitizer,
                        )
                        .await?
                    {
                        AcceptanceGateStep::Completed {
                            head_commit_sha,
                            bundle,
                        } => {
                            if let Some(guard) = live_guard {
                                guard.retain_in_registry();
                            }
                            return Ok(ImplementFlowRunOutcome::Completed {
                                head_commit_sha,
                                snapshot: final_snapshot,
                                bundle: bundle.map(|b| *b),
                            });
                        }
                        AcceptanceGateStep::Repair {
                            repair_prompt,
                            requires_new_commit,
                        } => {
                            let followup_start_head = if requires_new_commit {
                                Some(self.integration_head(integration_branch).await?)
                            } else {
                                None
                            };
                            drive = self
                                .drive_and_tail(
                                    project_id,
                                    brief_id,
                                    integration_branch,
                                    &flow_dir,
                                    &session_sanitizer,
                                    &session,
                                    &session_id,
                                    &repair_prompt,
                                    followup_start_head,
                                    PromptDelivery::Steer,
                                )
                                .await?;
                            continue;
                        }
                    }
                }
                DriveOutcome::Exited(emitted_card) => {
                    // Dead-session / crash path: the process is gone (`ProcessExited` or closed
                    // channel) with an incomplete ledger — the drive loop already judged the latest
                    // ledger before exiting, so this path never completes. If the keep-alive loop
                    // already emitted (or suppressed and marked) a fallback card this run, do not
                    // emit a duplicate; otherwise follow the old rules (`ADR-0017`): notes-based
                    // context, suppressed while an L1 ask is open or the session was
                    // cancelled/aborted.
                    let snapshot = read_ledger_snapshot(
                        &flow_dir,
                        brief_id,
                        integration_branch,
                        "",
                        &session_sanitizer,
                    )?;
                    let has_open_ask = self
                        .ipc
                        .as_ref()
                        .is_some_and(|ipc| ipc.has_open_human_ask(&session_id));
                    let was_cancelled = self
                        .sessions
                        .as_ref()
                        .is_some_and(|registry| registry.was_cancelled(&session_id));
                    let (question_event, already_handled) = match emitted_card {
                        Some(card) => (card, true),
                        None => {
                            let notes_blocker = snapshot
                                .as_ref()
                                .map(|s| s.notes_excerpt.trim().to_string())
                                .filter(|s| !s.is_empty());
                            let mut card = self.build_pause_card(
                                &session_id,
                                project_id,
                                brief_id,
                                integration_branch,
                                None,
                                notes_blocker,
                                &session_sanitizer,
                            );
                            session_sanitizer.scrub_and_validate(&mut card)?;
                            (card, false)
                        }
                    };
                    if !already_handled && !has_open_ask && !was_cancelled {
                        self.emit(WorkerEvent::HumanDecisionRequested(question_event.clone()))?;
                    }

                    return Ok(ImplementFlowRunOutcome::PausedForHuman {
                        question: question_event,
                        snapshot,
                    });
                }
            }
        }
    }

    /// Drives the managed orchestrator session, keeping it alive across settles (`ADR-0021`).
    ///
    /// "The main run stopped" is never "the session ended": [`AgentTelemetryEvent::SessionEnded`]
    /// only records the round's last assistant message, and
    /// [`AgentTelemetryEvent::SessionSettled`] decides what happens next:
    ///
    /// * ledger `state: complete` (`final: ready`) → return so `run_session` enters the
    ///   completion / Stage 4 acceptance path;
    /// * still-active detached subagent runs → keep looping (no card, no teardown), waiting for
    ///   pi-subagents' native wake;
    /// * no active runs and an incomplete ledger → emit the fallback `HumanDecisionRequested`
    ///   card **once per pause** (suppressed while an L1 ask is open or the session was
    ///   cancelled, but still marked handled) and keep looping.
    ///
    /// Completion is decided by the shared [`Self::poll_ledger_and_judge`] step on **every**
    /// trigger — `tick`, `TurnCompleted`, `SessionStarted`, `SessionEnded`, `SessionSettled`,
    /// and the exit paths — so a lost or reordered settle can never hang the run: the first
    /// poll that sees a sealed ledger with all tickets `done` returns
    /// [`DriveOutcome::Complete`].
    ///
    /// On a settle without completion the `ADR-0021` semantics are unchanged: still-active
    /// detached subagent runs keep the loop going with no card; no active runs emit the fallback
    /// card **once per pause** (suppressed while an L1 ask is open or the session was
    /// cancelled, but still marked handled) and keep looping.
    ///
    /// Only [`AgentTelemetryEvent::ProcessExited`] (or a closed event channel / timeout /
    /// rejected command) leaves the loop with the session still incomplete.
    #[allow(clippy::too_many_arguments)]
    async fn drive_and_tail(
        &self,
        project_id: &str,
        brief_id: &str,
        integration_branch: &str,
        flow_dir: &Path,
        sanitizer: &Sanitizer,
        session: &Arc<Mutex<Box<dyn ManagedAgentSession>>>,
        session_id: &str,
        prompt: &str,
        followup_start_head: Option<String>,
        prompt_delivery: PromptDelivery,
    ) -> Result<DriveOutcome, ImplementFlowError> {
        let watcher = match FlowDirWatcher::new(flow_dir, self.ledger_debounce_window) {
            Ok(w) => Some(w),
            Err(err) => {
                eprintln!(
                    "panel-worker: notify watcher unavailable for {}: {err}; falling back to backoff polling",
                    flow_dir.display()
                );
                None
            }
        };
        let tail = LedgerTailState::new(
            project_id,
            brief_id,
            integration_branch,
            flow_dir,
            sanitizer,
            followup_start_head.as_deref(),
        );
        self.drive_and_tail_with_watcher(
            tail,
            session,
            session_id,
            prompt,
            prompt_delivery,
            watcher,
        )
        .await
    }

    async fn drive_and_tail_with_watcher(
        &self,
        mut tail: LedgerTailState<'_>,
        session: &Arc<Mutex<Box<dyn ManagedAgentSession>>>,
        session_id: &str,
        prompt: &str,
        prompt_delivery: PromptDelivery,
        mut watcher: Option<FlowDirWatcher>,
    ) -> Result<DriveOutcome, ImplementFlowError> {
        let mut last_assistant_message: Option<String> = None;
        let mut pause_card_emitted = false;
        let mut emitted_card: Option<HumanDecisionRequestedEvent> = None;

        let mut events = {
            let mut guard = session.lock().await;
            let events = guard.subscribe_events();
            match prompt_delivery {
                PromptDelivery::Fresh => guard.send_prompt(prompt).await?,
                PromptDelivery::Steer => guard.inject_feedback(prompt).await?,
            }
            events
        };

        let deadline = self
            .agent_turn_timeout
            .map(|budget| tokio::time::Instant::now() + budget);
        let backoff_schedule = if watcher.is_some() {
            self.ledger_backoff_schedule.clone()
        } else {
            degraded_backoff_schedule(self.ledger_poll_interval, &self.ledger_backoff_schedule)
        };
        let mut backoff = DynamicBackoff::new(backoff_schedule);

        // Perform one immediate read at startup (matching legacy interval's immediate first tick)
        // so an already-present ledger is projected without waiting for the first safety-net tick.
        if let Some(snapshot) = tail.poll_and_maybe_complete(self, false).await? {
            return Ok(DriveOutcome::Complete(snapshot));
        }

        let safety_sleep = tokio::time::sleep(backoff.current());
        tokio::pin!(safety_sleep);

        loop {
            let sleep_until_deadline = async {
                match deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let wait_fs_event = async {
                match watcher.as_mut() {
                    Some(w) => w.next_event().await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                () = wait_fs_event => {
                    reset_safety_timer(&mut backoff, safety_sleep.as_mut());
                    if let Some(snapshot) = tail.poll_and_maybe_complete(self, false).await? {
                        return Ok(DriveOutcome::Complete(snapshot));
                    }
                }
                () = &mut safety_sleep => {
                    if let Some(w) = watcher.as_mut() {
                        w.sync_watch_target();
                    }
                    let outcome = self.poll_ledger_and_judge(&mut tail);
                    let next_delay = if outcome.changed {
                        backoff.reset()
                    } else {
                        backoff.escalate()
                    };
                    safety_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + next_delay);
                    #[cfg(test)]
                    if let Some(tx) = &self.safety_tick_tx {
                        let _ = tx.send(SafetyTick {
                            changed: outcome.changed,
                            next_delay,
                        });
                    }
                    if let Some(snapshot) = self
                        .completion_if_ready(&tail, outcome.complete_candidate, false)
                        .await?
                    {
                        return Ok(DriveOutcome::Complete(snapshot));
                    }
                }
                _ = sleep_until_deadline => {
                    return Err(ImplementFlowError::AgentTurnTimedOut {
                        session_id: session_id.to_string(),
                        after: self.agent_turn_timeout.unwrap_or_default(),
                    });
                }
                recv = events.recv() => {
                    match recv {
                        Ok(AgentTelemetryEvent::TurnCompleted { session_id: turned, .. })
                            if turned == session_id =>
                        {
                            reset_safety_timer(&mut backoff, safety_sleep.as_mut());
                            if let Some(snapshot) = tail.poll_and_maybe_complete(self, false).await? {
                                return Ok(DriveOutcome::Complete(snapshot));
                            }
                        }
                        Ok(AgentTelemetryEvent::SessionStarted {
                            session_id: started,
                        }) if started == session_id => {
                            // A new run re-opens the session: this pause's card marker resets and
                            // the previous round's last assistant message is stale.
                            pause_card_emitted = false;
                            last_assistant_message = None;
                            reset_safety_timer(&mut backoff, safety_sleep.as_mut());
                            if let Some(snapshot) = tail.poll_and_maybe_complete(self, false).await? {
                                return Ok(DriveOutcome::Complete(snapshot));
                            }
                        }
                        Ok(AgentTelemetryEvent::SessionEnded {
                            session_id: ended,
                            will_retry,
                            last_assistant_message: message,
                        }) if ended == session_id && !will_retry => {
                            // `agent_end` only closes the current run; the process stays alive and
                            // a native wake can start the next round at any time.
                            last_assistant_message = message;
                            reset_safety_timer(&mut backoff, safety_sleep.as_mut());
                            if let Some(snapshot) = tail.poll_and_maybe_complete(self, false).await? {
                                return Ok(DriveOutcome::Complete(snapshot));
                            }
                        }
                        Ok(AgentTelemetryEvent::SessionSettled {
                            session_id: settled,
                            ..
                        }) if settled == session_id => {
                            reset_safety_timer(&mut backoff, safety_sleep.as_mut());
                            let outcome = self.poll_ledger_and_judge(&mut tail);
                            let candidate = outcome.complete_candidate;
                            if tail.followup_start_head.is_none() {
                                if let Some(snapshot) = candidate {
                                    return Ok(DriveOutcome::Complete(snapshot));
                                }
                            } else {
                                let identities = {
                                    let mut guard = session.lock().await;
                                    guard
                                        .session_identity()
                                        .await
                                        .unwrap_or_default()
                                        .map(|identity| identity.candidates())
                                        .unwrap_or_default()
                                };
                                let has_open_ask = self
                                    .ipc
                                    .as_ref()
                                    .is_some_and(|ipc| ipc.has_open_human_ask(session_id));
                                if !self.active_subagents.has_active_runs(&identities) && !has_open_ask
                                {
                                    if let Some(snapshot) = self
                                        .completion_if_ready(&tail, candidate, true)
                                        .await?
                                    {
                                        return Ok(DriveOutcome::Complete(snapshot));
                                    }
                                }
                            }
                            if !pause_card_emitted {
                                let identities = {
                                    let mut guard = session.lock().await;
                                    guard
                                        .session_identity()
                                        .await
                                        .unwrap_or_default()
                                        .map(|identity| identity.candidates())
                                        .unwrap_or_default()
                                };
                                if !self.active_subagents.has_active_runs(&identities) {
                                    let notes_excerpt = tail
                                        .last_emitted
                                        .as_ref()
                                        .map(|snapshot| snapshot.notes_excerpt.clone());
                                    let mut card = self.build_pause_card(
                                        session_id,
                                        tail.project_id,
                                        tail.brief_id,
                                        tail.integration_branch,
                                        last_assistant_message.clone(),
                                        notes_excerpt,
                                        tail.sanitizer,
                                    );
                                    tail.sanitizer.scrub_and_validate(&mut card)?;
                                    // An open L1 `/ipc/v1/human/ask` card or an explicit
                                    // cancel/abort suppresses the duplicate fallback card, but the
                                    // pause is still marked handled (`ADR-0017`).
                                    let suppressed = self
                                        .ipc
                                        .as_ref()
                                        .is_some_and(|ipc| ipc.has_open_human_ask(session_id))
                                        || self
                                            .sessions
                                            .as_ref()
                                            .is_some_and(|registry| {
                                                registry.was_cancelled(session_id)
                                            });
                                    if !suppressed {
                                        self.emit(WorkerEvent::HumanDecisionRequested(
                                            card.clone(),
                                        ))?;
                                    }
                                    pause_card_emitted = true;
                                    emitted_card = Some(card);
                                }
                            }
                            // Keep the session alive: wait for the native wake or a real exit.
                        }
                        Ok(AgentTelemetryEvent::ProcessExited {
                            session_id: exited,
                        }) if exited == session_id => {
                            let outcome = self.poll_ledger_and_judge(&mut tail);
                            if tail.followup_start_head.is_none() {
                                if let Some(snapshot) = outcome.complete_candidate {
                                    return Ok(DriveOutcome::Complete(snapshot));
                                }
                            }
                            return Ok(DriveOutcome::Exited(emitted_card));
                        }
                        Ok(AgentTelemetryEvent::CommandRejected {
                            session_id: rejected,
                            error,
                            ..
                        }) if rejected == session_id => {
                            return Err(ImplementFlowError::AgentCommandRejected {
                                session_id: session_id.to_string(),
                                error,
                            });
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            let outcome = self.poll_ledger_and_judge(&mut tail);
                            if tail.followup_start_head.is_none() {
                                if let Some(snapshot) = outcome.complete_candidate {
                                    return Ok(DriveOutcome::Complete(snapshot));
                                }
                            }
                            return Ok(DriveOutcome::Exited(emitted_card));
                        }
                    }
                }
            }
        }
    }

    /// Builds the fallback `HumanDecisionRequested` pause card.
    ///
    /// Without a recorded last assistant message (the dead-session path) this keeps the old
    /// `ADR-0017` rules: `context` is the `notes.md` excerpt, or the default blocker text when
    /// notes are empty. With one (the keep-alive settle path) the sanitized assistant message and
    /// the `notes.md` excerpt are joined, omitting empty sections.
    #[allow(clippy::too_many_arguments)]
    fn build_pause_card(
        &self,
        session_id: &str,
        project_id: &str,
        brief_id: &str,
        integration_branch: &str,
        last_assistant_message: Option<String>,
        notes_excerpt: Option<String>,
        sanitizer: &Sanitizer,
    ) -> HumanDecisionRequestedEvent {
        const DEFAULT_BLOCKER: &str =
            "Orchestrator paused before ledger.md reached state: complete (final: ready).";
        let notes = notes_excerpt
            .map(|notes| notes.trim().to_string())
            .filter(|notes| !notes.is_empty());
        let assistant = last_assistant_message
            .map(|message| sanitizer.redact_last_assistant_message(&message))
            .map(|message| message.trim().to_string())
            .filter(|message| !message.is_empty());
        let context = match (assistant, notes) {
            (Some(message), Some(notes)) => {
                format!("Last assistant message:\n{message}\n\nnotes.md:\n{notes}")
            }
            (Some(message), None) => format!("Last assistant message:\n{message}"),
            (None, Some(notes)) => notes,
            (None, None) => DEFAULT_BLOCKER.to_string(),
        };
        HumanDecisionRequestedEvent {
            session_id: session_id.to_string(),
            ask_id: String::new(),
            project_id: Some(project_id.to_string()),
            brief_id: Some(brief_id.to_string()),
            ticket_id: String::new(),
            agent_kind: None,
            session_cwd: None,
            session_label: None,
            question: format!(
                "/skill:pi-matt-implement-flow paused on `{integration_branch}` before completion. How should the orchestrator proceed?"
            ),
            options: vec!["Acknowledge & Resume".to_string()],
            recommended_option: "Acknowledge & Resume".to_string(),
            context,
        }
    }

    /// The single "read ledger → judge completion → emit" step shared by every completion
    /// trigger: tails `events.jsonl`, re-reads `ledger.md`, emits
    /// [`WorkerEvent::ImplementFlowLedgerUpdated`] on change, then judges the shared completion
    /// criterion ([`is_run_complete`]: ledger sealed **and** every ticket row `done`).
    ///
    /// Returns [`PollOutcome`] containing `complete_candidate` (`Some(snapshot)` when the run is
    /// complete) and `changed` (whether a new snapshot was emitted).
    fn poll_ledger_and_judge(&self, tail: &mut LedgerTailState<'_>) -> PollOutcome {
        if let Some(summary) =
            tail_events_jsonl(&tail.flow_dir.join("events.jsonl"), &mut tail.events_offset)
        {
            tail.active_summary = summary;
        }
        let Ok(Some(mut snapshot)) = read_ledger_snapshot(
            tail.flow_dir,
            tail.brief_id,
            tail.integration_branch,
            &tail.active_summary,
            tail.sanitizer,
        ) else {
            return PollOutcome {
                complete_candidate: None,
                changed: false,
            };
        };
        let changed = match &tail.last_emitted {
            Some(prev) => !snapshots_equivalent(prev, &snapshot),
            None => true,
        };
        if changed {
            if scrub_ledger_snapshot_preserving_guide(tail.sanitizer, &mut snapshot).is_err() {
                return PollOutcome {
                    complete_candidate: None,
                    changed: false,
                };
            }
            let _ = self.emit(WorkerEvent::ImplementFlowLedgerUpdated(
                ImplementFlowLedgerUpdatedEvent {
                    project_id: tail.project_id.to_string(),
                    snapshot: snapshot.clone(),
                },
            ));
            tail.last_emitted = Some(snapshot);
        }
        PollOutcome {
            complete_candidate: tail
                .last_emitted
                .as_ref()
                .filter(|snapshot| is_run_complete(snapshot))
                .cloned(),
            changed,
        }
    }

    /// Decides whether a judged-complete ledger snapshot actually represents the completion of
    /// the **current** prompt.
    ///
    /// A Stage 4 rework or an acceptance self-repair runs on a run whose ledger is already sealed
    /// (`state: complete`, every ticket `done`): the stale sealed ledger is not completion of the
    /// new work, or the Worker would immediately re-offer the unchanged head before the session's
    /// turn even starts. For those follow-up prompts completion requires both:
    /// - a new commit on the integration branch (head differs from the head when the prompt was
    ///   issued), and
    /// - the turn to have settled with no active detached subagent runs.
    async fn completion_if_ready(
        &self,
        tail: &LedgerTailState<'_>,
        candidate: Option<ImplementFlowLedgerSnapshot>,
        settled: bool,
    ) -> Result<Option<ImplementFlowLedgerSnapshot>, ImplementFlowError> {
        let Some(snapshot) = candidate else {
            return Ok(None);
        };
        let Some(start_head) = tail.followup_start_head else {
            return Ok(Some(snapshot));
        };
        if !settled {
            return Ok(None);
        }
        let head = self.integration_head(tail.integration_branch).await?;
        if head == start_head {
            return Ok(None);
        }
        Ok(Some(snapshot))
    }

    /// Resolves the current head SHA of the integration branch (git truth, not the ledger).
    async fn integration_head(
        &self,
        integration_branch: &str,
    ) -> Result<String, ImplementFlowError> {
        self.git()
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await
    }

    /// Pushes the sanitized `ImplementFlowCompleted` event for a judged-complete run and returns
    /// the integration branch head SHA. Shared by the live-session completion path
    /// ([`Self::run_session`]) and the restart reconcile ([`Self::complete_sealed_run`]).
    async fn emit_implement_flow_completed(
        &self,
        project_id: &str,
        brief_id: &str,
        integration_branch: &str,
        final_snapshot: &ImplementFlowLedgerSnapshot,
        sanitizer: &Sanitizer,
    ) -> Result<String, ImplementFlowError> {
        let head_commit_sha = self
            .git()
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let mut completed_event = ImplementFlowCompletedEvent {
            project_id: project_id.to_string(),
            brief_id: brief_id.to_string(),
            integration_branch: integration_branch.to_string(),
            head_commit_sha: head_commit_sha.clone(),
            snapshot: final_snapshot.clone(),
        };
        scrub_implement_flow_completed_preserving_guide(sanitizer, &mut completed_event)?;
        self.emit(WorkerEvent::ImplementFlowCompleted(completed_event))?;
        Ok(head_commit_sha)
    }

    /// Every brief of `project_id` whose on-disk Stage 3 ledger reads **sealed**
    /// ([`is_run_complete`]: `state: complete` + every ticket row `done`), discovered by scanning
    /// `<worktrees_dir>/<project_id>/*-integration` (the deterministic `ADR-0016` layout). This
    /// is the restart-reconcile auto-completion set the daemon reports in its
    /// [`ReconcileSnapshot`](panel_protocol::wire::ReconcileSnapshot) so the Hub suppresses the
    /// `Stage 3 需要故障恢复` recovery card for these briefs (`ticket 03`).
    pub fn sealed_ledger_briefs(&self, project_id: &str) -> Vec<String> {
        let project_dir = self.worktrees.worktrees_dir().join(project_id);
        let Ok(entries) = fs::read_dir(&project_dir) else {
            return Vec::new();
        };
        let mut sealed = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(brief_id) = name.strip_suffix(INTEGRATION_WORKTREE_SUFFIX) else {
                continue;
            };
            if brief_id.is_empty() {
                continue;
            }
            let Ok(integration_branch) = self.worktrees.integration_branch(brief_id) else {
                continue;
            };
            let flow_dir = entry
                .path()
                .join(".pi")
                .join("matt-implement")
                .join(brief_id);
            let Ok(Some(snapshot)) = read_ledger_snapshot(
                &flow_dir,
                brief_id,
                &integration_branch,
                "",
                &self.sanitizer,
            ) else {
                continue;
            };
            if is_run_complete(&snapshot) {
                sealed.push(brief_id.to_string());
            }
        }
        sealed
    }

    /// Restart reconcile for one brief (`ticket 03`): the orchestrator session is gone but the
    /// on-disk ledger reads sealed — re-emit [`WorkerEvent::ImplementFlowCompleted`] and, unless
    /// the durable `stage4-offered` marker already records the offer, upload the Stage 4
    /// acceptance bundle — all **without spawning any session**. Returns `Ok(None)` when the
    /// ledger no longer judges complete (it changed under us, or it was never sealed).
    ///
    /// This is the completion half of the reconcile/startup path check: brief in `Implement` +
    /// sealed ledger (`final: ready`) + no live session → auto-complete instead of opening a
    /// recovery card. An unsealed or missing ledger keeps the existing Hub recovery-card path.
    pub async fn complete_sealed_run(
        &self,
        project_id: &str,
        brief_id: &str,
        target_branch: &str,
        global_acceptance_cmds: &[String],
    ) -> Result<Option<RestartReconcileOutcome>, ImplementFlowError> {
        spec_materializer::validate_brief_id(brief_id)?;
        let integration_branch = self.worktrees.integration_branch(brief_id)?;
        let integration_worktree = self
            .worktrees
            .integration_worktree_path(project_id, brief_id)?;
        let flow_dir = integration_worktree
            .join(".pi")
            .join("matt-implement")
            .join(brief_id);
        let sanitizer = self.session_sanitizer(&integration_worktree);
        let mut snapshot =
            match read_ledger_snapshot(&flow_dir, brief_id, &integration_branch, "", &sanitizer)? {
                Some(snapshot) => snapshot,
                None => return Ok(None),
            };
        if !is_run_complete(&snapshot) {
            return Ok(None);
        }

        // Idempotence (`ticket 03`): `stage4-offered` already recorded the offer before the
        // restart, so re-offering would produce a second `AcceptanceBundleReady`; re-emit only
        // the completion event.
        if self.stage4_offered(project_id, brief_id) {
            let head_commit_sha = self
                .emit_implement_flow_completed(
                    project_id,
                    brief_id,
                    &integration_branch,
                    &snapshot,
                    &sanitizer,
                )
                .await?;
            return Ok(Some(RestartReconcileOutcome {
                head_commit_sha,
                snapshot,
                bundle: None,
            }));
        }

        let stage4_req = Stage4Request {
            project_id: project_id.to_string(),
            brief_id: brief_id.to_string(),
            target_branch: target_branch.to_string(),
            global_acceptance_cmds: global_acceptance_cmds.to_vec(),
        };

        loop {
            match self
                .evaluate_acceptance_gate(&stage4_req, &flow_dir, &mut snapshot, &sanitizer)
                .await?
            {
                AcceptanceGateStep::Completed {
                    head_commit_sha,
                    bundle,
                } => {
                    return Ok(Some(RestartReconcileOutcome {
                        head_commit_sha,
                        snapshot,
                        bundle: bundle.map(|b| *b),
                    }));
                }
                AcceptanceGateStep::Repair {
                    repair_prompt,
                    requires_new_commit,
                } => {
                    let followup_start_head = if requires_new_commit {
                        Some(self.integration_head(&integration_branch).await?)
                    } else {
                        None
                    };
                    let session_id = implement_flow_session_id(brief_id);
                    let boxed_session = self
                        .driver
                        .spawn(SpawnConfig {
                            session_id: session_id.clone(),
                            cwd: integration_worktree.clone(),
                            profile: AgentSessionProfile::ImplementFlowOrchestrator,
                            ipc_url: self.agent.ipc_url.clone(),
                            ipc_token: self.agent.ipc_token.clone(),
                            pi_binary_path: self.agent.pi_binary_path.clone(),
                            extension_paths: self.extension_paths.clone(),
                            brief_id: Some(brief_id.to_string()),
                            sandbox: Some(self.sandbox_spec(
                                project_id,
                                brief_id,
                                &integration_worktree,
                            )),
                        })
                        .await?;
                    let session = Arc::new(Mutex::new(boxed_session));
                    let live_guard = self.sessions.as_ref().map(|registry| {
                        registry.attach_live_session(&session_id, Arc::clone(&session));
                        LiveSessionGuard::new(Arc::clone(registry), session_id.clone())
                    });
                    let drive = self
                        .drive_and_tail(
                            project_id,
                            brief_id,
                            &integration_branch,
                            &flow_dir,
                            &sanitizer,
                            &session,
                            &session_id,
                            &repair_prompt,
                            followup_start_head,
                            PromptDelivery::Steer,
                        )
                        .await?;
                    match drive {
                        DriveOutcome::Complete(next_snapshot) => {
                            if let Some(guard) = live_guard {
                                guard.retain_in_registry();
                            }
                            snapshot = next_snapshot;
                            continue;
                        }
                        DriveOutcome::Exited(emitted_card) => {
                            if let Some(card) = emitted_card {
                                let _ = self.emit(WorkerEvent::HumanDecisionRequested(card));
                            }
                            return Ok(None);
                        }
                    }
                }
            }
        }
    }

    /// Runs `global_acceptance_cmds` on a detached checkout of `panel/<brief_id>/integration`,
    /// builds a sanitized [`AcceptanceBundle`], and emits [`WorkerEvent::AcceptanceBundleReady`].
    ///
    /// Stage 4 acceptance offer (Stage 3 completion, restart reconcile): build the bundle at the
    /// current head and re-offer it when the head moved, keeping the existing behaviour of
    /// offering the bundle even when the acceptance verdict is red (the Hub shows the report).
    ///
    /// Ticket 02: the durable `stage4-offered` marker records the offered head, so the same head
    /// returns `None` (existing idempotence) while a changed head re-offers a bundle naming the
    /// superseded head and what changed between the two heads.
    ///
    /// Ticket 03: conflict-resolution commits take the stricter [`Self::gated_stage4_accept`]
    /// path instead; this method's red-verdict behaviour is unchanged for every pre-existing
    /// caller (`docs/merge-conflict-policy.md` §"解决后的必做步骤").
    pub async fn stage4_accept(
        &self,
        request: Stage4Request,
    ) -> Result<Option<Stage4Acceptance>, ImplementFlowError> {
        self.stage4_accept_inner(request, true).await
    }

    /// Ticket 03: the same offer with the conflict-resolution gate — a red acceptance verdict
    /// never produces a bundle (`docs/merge-conflict-policy.md` §"解决后的必做步骤"): the
    /// failure is reported to the Hub and the error stops the re-offer. Only the conflict
    /// resolution paths ([`Self::resolve_conflict_with_agent`],
    /// [`Self::continue_conflict_resolution`], and a `conflict_resolved_retry` reconcile naming
    /// `expected_previous_head`) use this; Stage 3 completion and the ticket-02 restart reconcile
    /// keep [`Self::stage4_accept`].
    async fn gated_stage4_accept(
        &self,
        request: Stage4Request,
    ) -> Result<Option<Stage4Acceptance>, ImplementFlowError> {
        self.stage4_accept_inner(request, false).await
    }

    async fn stage4_accept_inner(
        &self,
        request: Stage4Request,
        offer_on_failed_acceptance: bool,
    ) -> Result<Option<Stage4Acceptance>, ImplementFlowError> {
        if request.project_id.trim().is_empty() || request.brief_id.trim().is_empty() {
            return Err(ImplementFlowError::InvalidRequest(
                "stage4_accept needs a project_id and a brief_id".to_string(),
            ));
        }
        let integration_branch = self.worktrees.integration_branch(&request.brief_id)?;
        let git = self.git();
        // Ticket 01: preflight `target_branch` before any bundle is generated — when it can
        // merge cleanly and it advanced past the integration head, sync it in first so the
        // acceptance run and the bundle below describe the merged head.
        self.sync_target_before_offer(
            &git,
            &request.project_id,
            &request.brief_id,
            &integration_branch,
            &request.target_branch,
        )
        .await?;
        let integration_head_sha = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let previous_head = self.stage4_offered_head(&request.project_id, &request.brief_id);
        if previous_head.as_deref() == Some(integration_head_sha.as_str()) {
            return Ok(None);
        }
        let head_change_files = match &previous_head {
            Some(previous_head) => {
                self.head_change_file_summaries(&git, previous_head, &integration_head_sha)
                    .await?
            }
            None => Vec::new(),
        };
        let global_verify_report = self
            .run_global_acceptance(
                &request.project_id,
                &request.brief_id,
                &integration_head_sha,
                &request.global_acceptance_cmds,
            )
            .await?;
        if !offer_on_failed_acceptance && !global_verify_report.passed {
            let reason = self.scrubbed_text(&acceptance_failure_reason(&global_verify_report));
            let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                AcceptanceFinalizeFailedEvent {
                    brief_id: request.brief_id.clone(),
                    target_branch: request.target_branch.clone(),
                    head_commit_sha: integration_head_sha.clone(),
                    reason: reason.clone(),
                    conflict_files: Vec::new(),
                },
            ));
            return Err(ImplementFlowError::Stage4AcceptanceFailed {
                integration_branch,
                reason,
            });
        }

        let base = self
            .merge_base_with(&git, &request.target_branch, &integration_head_sha)
            .await?;
        let file_diffs = self
            .file_diff_summaries(&git, &base, &integration_head_sha)
            .await?;
        let contract_diffs = self
            .contract_diff_summaries(&git, &base, &integration_head_sha)
            .await?;

        let mut bundle = AcceptanceBundle {
            project_id: request.project_id.clone(),
            brief_id: request.brief_id.clone(),
            head_commit_sha: integration_head_sha,
            integration_branch,
            file_diffs,
            contract_diffs,
            ticket_reports: Vec::new(),
            global_verify_report,
            previous_head_commit_sha: previous_head,
            head_change_files,
            generated_at_ms: now_unix_millis(),
        };
        self.sanitizer.scrub_and_validate(&mut bundle)?;
        let envelope = self.emit(WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: bundle.clone(),
            },
        ))?;
        if let Err(error) = self.record_stage4_offer(
            &request.project_id,
            &request.brief_id,
            &bundle.head_commit_sha,
        ) {
            eprintln!(
                "panel-worker: could not record the Stage 4 offer for {}: {error}",
                request.brief_id
            );
        }
        Ok(Some(Stage4Acceptance { bundle, envelope }))
    }

    async fn evaluate_acceptance_gate(
        &self,
        request: &Stage4Request,
        flow_dir: &Path,
        snapshot: &mut ImplementFlowLedgerSnapshot,
        sanitizer: &Sanitizer,
    ) -> Result<AcceptanceGateStep, ImplementFlowError> {
        let mut repair_state = load_acceptance_repair_state(flow_dir);
        snapshot.acceptance_gate = Some(AcceptanceGateStatus {
            phase: AcceptanceGatePhase::Checking,
            repair_attempt: repair_state.repair_attempt,
            max_repair_attempts: self.max_acceptance_fix_attempts,
        });
        let mut checking_event = ImplementFlowLedgerUpdatedEvent {
            project_id: request.project_id.clone(),
            snapshot: snapshot.clone(),
        };
        scrub_ledger_updated_preserving_guide(sanitizer, &mut checking_event)?;
        self.emit(WorkerEvent::ImplementFlowLedgerUpdated(checking_event))?;

        let integration_branch = self.worktrees.integration_branch(&request.brief_id)?;
        let git = self.git();
        self.sync_target_before_offer(
            &git,
            &request.project_id,
            &request.brief_id,
            &integration_branch,
            &request.target_branch,
        )
        .await?;
        let integration_head_sha = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let previous_head = self.stage4_offered_head(&request.project_id, &request.brief_id);
        if previous_head.as_deref() == Some(integration_head_sha.as_str()) {
            snapshot.acceptance_gate = None;
            let head_commit_sha = self
                .emit_implement_flow_completed(
                    &request.project_id,
                    &request.brief_id,
                    &integration_branch,
                    snapshot,
                    sanitizer,
                )
                .await?;
            return Ok(AcceptanceGateStep::Completed {
                head_commit_sha,
                bundle: None,
            });
        }

        let global_verify_report = if request.global_acceptance_cmds.is_empty()
            || repair_state.last_passed_head_sha.as_deref() == Some(integration_head_sha.as_str())
        {
            VerifyReport {
                ticket_id: None,
                phase: VerifyPhase::GlobalAcceptance,
                passed: true,
                results: Vec::new(),
                ran_at_ms: now_unix_millis(),
            }
        } else {
            let report = self
                .run_global_acceptance(
                    &request.project_id,
                    &request.brief_id,
                    &integration_head_sha,
                    &request.global_acceptance_cmds,
                )
                .await?;
            if report.passed {
                repair_state.last_passed_head_sha = Some(integration_head_sha.clone());
                let _ = save_acceptance_repair_state(flow_dir, &repair_state);
            }
            report
        };

        let no_new_commit =
            repair_state.last_failed_head_sha.as_deref() == Some(integration_head_sha.as_str());
        let budget_exhausted = repair_state.repair_attempt >= self.max_acceptance_fix_attempts;

        if !global_verify_report.passed && !budget_exhausted && !no_new_commit {
            let missing_guide = snapshot.acceptance_guide_excerpt.trim().is_empty();
            repair_state.repair_attempt += 1;
            repair_state.last_failed_head_sha = Some(integration_head_sha.clone());
            if missing_guide {
                repair_state.guide_nudge_attempted = true;
            }
            let _ = save_acceptance_repair_state(flow_dir, &repair_state);
            unseal_flow_ledger(flow_dir, UnsealLevel::RequiresFinalReview)?;

            snapshot.acceptance_gate = Some(AcceptanceGateStatus {
                phase: AcceptanceGatePhase::Repairing,
                repair_attempt: repair_state.repair_attempt,
                max_repair_attempts: self.max_acceptance_fix_attempts,
            });
            let mut repairing_event = ImplementFlowLedgerUpdatedEvent {
                project_id: request.project_id.clone(),
                snapshot: snapshot.clone(),
            };
            scrub_ledger_updated_preserving_guide(sanitizer, &mut repairing_event)?;
            self.emit(WorkerEvent::ImplementFlowLedgerUpdated(repairing_event))?;

            let repair_prompt = build_acceptance_repair_prompt(
                &request.brief_id,
                &integration_branch,
                &global_verify_report,
                repair_state.repair_attempt,
                self.max_acceptance_fix_attempts,
                sanitizer,
            );
            return Ok(AcceptanceGateStep::Repair {
                repair_prompt,
                requires_new_commit: true,
            });
        }

        if snapshot.acceptance_guide_excerpt.trim().is_empty()
            && !repair_state.guide_nudge_attempted
        {
            repair_state.guide_nudge_attempted = true;
            let _ = save_acceptance_repair_state(flow_dir, &repair_state);
            unseal_flow_ledger(flow_dir, UnsealLevel::GuideOnly)?;

            snapshot.acceptance_gate = Some(AcceptanceGateStatus {
                phase: AcceptanceGatePhase::Repairing,
                repair_attempt: repair_state.repair_attempt,
                max_repair_attempts: self.max_acceptance_fix_attempts,
            });
            let mut repairing_event = ImplementFlowLedgerUpdatedEvent {
                project_id: request.project_id.clone(),
                snapshot: snapshot.clone(),
            };
            scrub_ledger_updated_preserving_guide(sanitizer, &mut repairing_event)?;
            self.emit(WorkerEvent::ImplementFlowLedgerUpdated(repairing_event))?;

            let repair_prompt =
                build_acceptance_guide_nudge_prompt(&request.brief_id, &integration_branch);
            return Ok(AcceptanceGateStep::Repair {
                repair_prompt,
                requires_new_commit: false,
            });
        }

        snapshot.acceptance_gate = None;
        let head_commit_sha = self
            .emit_implement_flow_completed(
                &request.project_id,
                &request.brief_id,
                &integration_branch,
                snapshot,
                sanitizer,
            )
            .await?;

        let head_change_files = match &previous_head {
            Some(previous_head) => {
                self.head_change_file_summaries(&git, previous_head, &integration_head_sha)
                    .await?
            }
            None => Vec::new(),
        };
        let acceptance = self
            .build_and_emit_acceptance_bundle(
                request,
                &git,
                integration_branch,
                integration_head_sha,
                previous_head,
                head_change_files,
                global_verify_report,
            )
            .await?;

        Ok(AcceptanceGateStep::Completed {
            head_commit_sha,
            bundle: Some(Box::new(acceptance.bundle)),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_and_emit_acceptance_bundle(
        &self,
        request: &Stage4Request,
        git: &Git,
        integration_branch: String,
        integration_head_sha: String,
        previous_head: Option<String>,
        head_change_files: Vec<FileDiffSummary>,
        global_verify_report: VerifyReport,
    ) -> Result<Stage4Acceptance, ImplementFlowError> {
        let base = self
            .merge_base_with(git, &request.target_branch, &integration_head_sha)
            .await?;
        let file_diffs = self
            .file_diff_summaries(git, &base, &integration_head_sha)
            .await?;
        let contract_diffs = self
            .contract_diff_summaries(git, &base, &integration_head_sha)
            .await?;

        let mut bundle = AcceptanceBundle {
            project_id: request.project_id.clone(),
            brief_id: request.brief_id.clone(),
            head_commit_sha: integration_head_sha,
            integration_branch,
            file_diffs,
            contract_diffs,
            ticket_reports: Vec::new(),
            global_verify_report,
            previous_head_commit_sha: previous_head,
            head_change_files,
            generated_at_ms: now_unix_millis(),
        };
        self.sanitizer.scrub_and_validate(&mut bundle)?;
        let envelope = self.emit(WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: bundle.clone(),
            },
        ))?;
        if let Err(error) = self.record_stage4_offer(
            &request.project_id,
            &request.brief_id,
            &bundle.head_commit_sha,
        ) {
            eprintln!(
                "panel-worker: could not record the Stage 4 offer for {}: {error}",
                request.brief_id
            );
        }
        Ok(Stage4Acceptance { bundle, envelope })
    }

    /// Ticket 01: the Stage 4 pre-offer target preflight. A **side-effect-free** `git
    /// merge-tree` decides whether the current `target_branch` can merge cleanly into the
    /// integration branch:
    ///
    /// - clean **and** the target advanced → the target is merged in (inside the integration
    ///   worktree) so the offered bundle, and the acceptance run behind it, describe the
    ///   synced head. A target that is already an ancestor of the integration head (or the
    ///   same head) is left alone: no extra merge commit.
    /// - conflicts → nothing is generated or touched; the conflict (files + both heads) is
    ///   reported to the Hub through [`WorkerEvent::AcceptanceFinalizeFailed`] (the Stage 4
    ///   conflict path ticket 03 reworks) and the error stops the offer.
    /// - any other failure → reported the same way; never faked into success.
    async fn sync_target_before_offer(
        &self,
        git: &Git,
        project_id: &str,
        brief_id: &str,
        integration_branch: &str,
        target_branch: &str,
    ) -> Result<(), ImplementFlowError> {
        let integration_worktree = self
            .worktrees
            .integration_worktree_path(project_id, brief_id)?;
        if !integration_worktree.is_dir() {
            // A missing integration worktree has no checkout to preflight or merge into; skip
            // the sync rather than merging from an arbitrary checkout. (Stage 3 completion,
            // restart reconcile, and `ReconcileIntegration` normally guarantee it exists.)
            return Ok(());
        }
        let integration_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let target_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{target_branch}"),
            ])
            .await?;
        if integration_head == target_head
            || is_ancestor(git, &git.repo_root, &target_head, &integration_head).await?
        {
            return Ok(());
        }
        let target_ref = format!("refs/heads/{target_branch}");

        // Pure in-memory merge simulation: exit 0 clean, exit 1 conflicts, anything else is a
        // preflight failure. Nothing on disk changes either way.
        let preflight = git
            .execute(
                &integration_worktree,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    &integration_head,
                    &target_head,
                ],
            )
            .await?;
        match preflight.status.code() {
            Some(0) => {}
            Some(1) => {
                return Err(self
                    .report_preflight_conflict(
                        brief_id,
                        integration_branch,
                        target_branch,
                        &integration_head,
                        &target_head,
                        &preflight,
                    )
                    .await);
            }
            _ => {
                let raw_reason = format!(
                    "Stage 4 target preflight ({} → {}) failed: {}",
                    target_branch,
                    integration_branch,
                    String::from_utf8_lossy(&preflight.stderr).trim(),
                );
                let reason = self.scrubbed_text(&raw_reason);
                let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                    AcceptanceFinalizeFailedEvent {
                        brief_id: brief_id.to_string(),
                        target_branch: target_branch.to_string(),
                        head_commit_sha: integration_head,
                        reason: reason.clone(),
                        conflict_files: Vec::new(),
                    },
                ));
                return Err(ImplementFlowError::Stage4PreflightSyncFailed {
                    integration_branch: integration_branch.to_string(),
                    target_branch: target_branch.to_string(),
                    reason,
                });
            }
        }

        // The preflight was clean: sync for real, in the integration worktree.
        let merge_message = format!("merge {target_branch} into {integration_branch}");
        let merge_output = git
            .execute(
                &integration_worktree,
                &["merge", "--no-edit", "-m", &merge_message, &target_ref],
            )
            .await?;
        if !merge_output.status.success() {
            // A failed real merge can leave the integration worktree mid-merge (MERGE_HEAD set);
            // abort it before reporting so the branch really stays at `integration_head`.
            self.abort_conflict_merge(git, &integration_worktree).await;
            let stderr = String::from_utf8_lossy(&merge_output.stderr)
                .trim()
                .to_string();
            let stdout = String::from_utf8_lossy(&merge_output.stdout)
                .trim()
                .to_string();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            let raw_reason = format!(
                "syncing `{target_branch}` into `{integration_branch}` at {integration_head} failed after a clean preflight: {detail}",
            );
            let reason = self.scrubbed_text(&raw_reason);
            let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                AcceptanceFinalizeFailedEvent {
                    brief_id: brief_id.to_string(),
                    target_branch: target_branch.to_string(),
                    head_commit_sha: integration_head,
                    reason: reason.clone(),
                    conflict_files: Vec::new(),
                },
            ));
            return Err(ImplementFlowError::Stage4PreflightSyncFailed {
                integration_branch: integration_branch.to_string(),
                target_branch: target_branch.to_string(),
                reason,
            });
        }
        Ok(())
    }

    /// Emits the Stage 4 conflict event for a failed preflight and builds its error. The
    /// conflicted-file list comes from `git merge-tree --name-only` (first line: the partial
    /// tree, then the conflicted paths); both heads are named so the conflict card (ticket 03)
    /// can show both sides.
    #[allow(clippy::too_many_arguments)]
    async fn report_preflight_conflict(
        &self,
        brief_id: &str,
        integration_branch: &str,
        target_branch: &str,
        integration_head: &str,
        target_head: &str,
        preflight: &std::process::Output,
    ) -> ImplementFlowError {
        let files = parse_merge_tree_files(preflight);
        let rendered_files: Vec<String> = files
            .iter()
            .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
            .collect();
        let detail = String::from_utf8_lossy(&preflight.stderr)
            .trim()
            .to_string();
        let raw_reason = format!(
            "Stage 4 target preflight: merging `{target_branch}` (head {target_head}) into `{integration_branch}` (head {integration_head}) would conflict in {}: {detail}",
            if rendered_files.is_empty() {
                "unknown files".to_string()
            } else {
                rendered_files.join(", ")
            },
        );
        let reason = self.scrubbed_text(&raw_reason);
        let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: brief_id.to_string(),
                target_branch: target_branch.to_string(),
                head_commit_sha: integration_head.to_string(),
                reason: reason.clone(),
                conflict_files: files.clone(),
            },
        ));
        ImplementFlowError::Stage4PreflightConflict {
            integration_branch: integration_branch.to_string(),
            target_branch: target_branch.to_string(),
            files,
            reason,
        }
    }

    /// Per-file summaries of everything that changed between two integration heads, for the
    /// re-sign-off card's `old head → new head` change summary (ticket 02).
    async fn head_change_file_summaries(
        &self,
        git: &Git,
        previous_head: &str,
        head_sha: &str,
    ) -> Result<Vec<FileDiffSummary>, ImplementFlowError> {
        let numstat = git
            .run(&["diff", "--numstat", previous_head, head_sha])
            .await?;
        Ok(numstat
            .lines()
            .filter_map(|line| {
                let mut columns = line.split('\t');
                let additions = columns.next()?;
                let deletions = columns.next()?;
                let path = columns.next()?;
                Some(FileDiffSummary {
                    path: format!("{REPO_ROOT_PLACEHOLDER}/{path}"),
                    additions: additions.parse().unwrap_or(0),
                    deletions: deletions.parse().unwrap_or(0),
                })
            })
            .collect())
    }

    /// Ticket 02 re-reconcile: merge the current `target_branch` into
    /// `panel/<brief_id>/integration`, re-run acceptance on the merged head, and re-offer the
    /// bundle through the [`Self::stage4_accept`] head comparison.
    ///
    /// The acceptance re-run keeps the ticket-02 semantics — the bundle is offered with its
    /// (possibly red) report attached, because a restart reconcile of a sealed ledger is not a
    /// conflict resolution. The red-verdict gate applies only when the dispatch names the
    /// signed-off head (`expected_previous_head`, the ticket-03 `conflict_resolved_retry` path)
    /// or when a conflict-resolution caller forces it — see
    /// [`Self::reconcile_integration_inner`]. A conflict never forces anything onto disk: the
    /// merge is aborted, the integration branch stays at its pre-merge head, the
    /// `stage4-offered` marker keeps the old head, and the conflict is reported to the Hub
    /// through [`WorkerEvent::AcceptanceFinalizeFailed`].
    pub async fn reconcile_integration(
        &self,
        command: ReconcileIntegrationCommand,
    ) -> Result<ReconcileOutcome, ImplementFlowError> {
        self.reconcile_integration_inner(command, false).await
    }

    async fn reconcile_integration_inner(
        &self,
        command: ReconcileIntegrationCommand,
        conflict_resolution_gate: bool,
    ) -> Result<ReconcileOutcome, ImplementFlowError> {
        if command.project_id.trim().is_empty() || command.brief_id.trim().is_empty() {
            return Err(ImplementFlowError::InvalidRequest(
                "reconcile_integration needs a project_id and a brief_id".to_string(),
            ));
        }
        spec_materializer::validate_brief_id(&command.brief_id)?;
        let integration_worktree = self
            .worktrees
            .integration_worktree_path(&command.project_id, &command.brief_id)?;
        if !integration_worktree.is_dir() {
            return Err(ImplementFlowError::InvalidRequest(format!(
                "integration worktree for {} does not exist at {}; Stage 3 must have run first",
                command.brief_id, REPO_ROOT_PLACEHOLDER
            )));
        }
        let git = self.git();
        let before_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{}", command.integration_branch),
            ])
            .await?;
        let target_ref = format!("refs/heads/{}", command.target_branch);
        let merge_message = format!(
            "merge {} into {}",
            command.target_branch, command.integration_branch
        );
        let merge_output = git
            .execute(
                &integration_worktree,
                &["merge", "--no-edit", "-m", &merge_message, &target_ref],
            )
            .await?;
        if !merge_output.status.success() {
            let stderr = String::from_utf8_lossy(&merge_output.stderr)
                .trim()
                .to_string();
            let stdout = String::from_utf8_lossy(&merge_output.stdout)
                .trim()
                .to_string();
            let files: Vec<String> = git
                .run_in(
                    &integration_worktree,
                    &["diff", "--name-only", "--diff-filter=U"],
                )
                .await
                .unwrap_or_default()
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect();
            self.abort_conflict_merge(&git, &integration_worktree).await;

            let conflict_detail = if !stderr.is_empty() { stderr } else { stdout };
            let raw_reason = if files.is_empty() {
                format!(
                    "merging `{}` into `{}` at {} failed: {}",
                    command.target_branch, command.integration_branch, before_head, conflict_detail
                )
            } else {
                let rendered_files: Vec<String> = files
                    .iter()
                    .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
                    .collect();
                format!(
                    "merging `{}` into `{}` at {} conflicted in {}: {}",
                    command.target_branch,
                    command.integration_branch,
                    before_head,
                    rendered_files.join(", "),
                    conflict_detail
                )
            };
            let reason = self.scrubbed_text(&raw_reason);
            let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                AcceptanceFinalizeFailedEvent {
                    brief_id: command.brief_id.clone(),
                    target_branch: command.target_branch.clone(),
                    head_commit_sha: before_head.clone(),
                    reason: reason.clone(),
                    conflict_files: files.clone(),
                },
            ));
            return Err(ImplementFlowError::ReconcileMergeConflict {
                integration_branch: command.integration_branch.clone(),
                target_branch: command.target_branch.clone(),
                files,
                reason,
            });
        }

        let after_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{}", command.integration_branch),
            ])
            .await?;
        // Ticket 03 manual-resolution path: when the Hub dispatches the reconcile from the
        // `conflict_resolved_retry` option it names the signed-off head. A head that has not
        // moved past it means nothing was resolved — report that honestly instead of
        // silently offering nothing and leaving the Commander without a card.
        if let Some(expected) = &command.expected_previous_head {
            if &after_head == expected {
                let raw_reason = format!(
                    "conflict_resolved_retry: `{}` is still at {after_head}; resolve the conflict \
                     on the integration branch and commit before retrying",
                    command.integration_branch,
                );
                let reason = self.scrubbed_text(&raw_reason);
                let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                    AcceptanceFinalizeFailedEvent {
                        brief_id: command.brief_id.clone(),
                        target_branch: command.target_branch.clone(),
                        head_commit_sha: after_head.clone(),
                        reason: reason.clone(),
                        conflict_files: Vec::new(),
                    },
                ));
                return Err(ImplementFlowError::ReconcileHeadUnchanged {
                    integration_branch: command.integration_branch.clone(),
                    head: after_head,
                });
            }
        }
        let merged = after_head != before_head;
        // Red-verdict gate scope: only conflict-resolution re-offers (the ticket-03
        // `conflict_resolved_retry` dispatch, or a conflict-resolution caller) must pass the
        // acceptance re-run before a bundle is offered. The plain ticket-02 reconcile (restart
        // reconcile of a sealed ledger) keeps `stage4_accept`'s original semantics — the bundle
        // is offered with its report attached even when red.
        let gate = conflict_resolution_gate || command.expected_previous_head.is_some();
        let acceptance = if gate {
            self.gated_stage4_accept(Stage4Request {
                project_id: command.project_id,
                brief_id: command.brief_id,
                target_branch: command.target_branch,
                global_acceptance_cmds: command.global_acceptance_cmds,
            })
            .await?
        } else {
            self.stage4_accept(Stage4Request {
                project_id: command.project_id,
                brief_id: command.brief_id,
                target_branch: command.target_branch,
                global_acceptance_cmds: command.global_acceptance_cmds,
            })
            .await?
        };
        Ok(ReconcileOutcome {
            integration_head_sha: after_head,
            merged,
            bundle: acceptance.map(|acceptance| acceptance.bundle),
        })
    }

    /// Ticket 03, option (a): run the conflict-resolution agent inside the integration worktree.
    ///
    /// The agent follows `docs/merge-conflict-policy.md`:
    ///
    /// 1. a conflict made only of whitelist documents (`.gitignore`, `GLOSSARY.md`,
    ///    `docs/STATUS.md`) is unioned by the agent and committed, completing the in-progress
    ///    merge;
    /// 2. any other conflicted file is **never** auto-resolved: the merge is aborted and a
    ///    `Stage3BlockedQuestion` card (via [`WorkerEvent::HumanDecisionRequested`]) is opened
    ///    with both provenances (heads, commit subjects, conflict hunks, both sides' documents)
    ///    and trade-off options. The Commander's answer continues through
    ///    [`Self::continue_conflict_resolution`] (`DecisionReply` for the
    ///    `conflict-resolution-` session), and the conflict is reported to the Hub so the
    ///    conflict card stays actionable in the meantime;
    /// 3. after a resolution the `global_acceptance_cmds` are re-run on the new head — a red
    ///    verdict offers no bundle (`docs/merge-conflict-policy.md` §"解决后的必做步骤");
    /// 4. an agent that gives up (unmerged paths left behind, no resolution commit) is reported
    ///    honestly: the merge is aborted, the branch stays where it was, and the failure is
    ///    emitted.
    pub async fn resolve_conflict_with_agent(
        &self,
        command: ResolveConflictWithAgentCommand,
    ) -> Result<ReconcileOutcome, ImplementFlowError> {
        let ResolveConflictWithAgentCommand {
            project_id,
            brief_id,
            integration_branch,
            target_branch,
            global_acceptance_cmds,
        } = command;
        if project_id.trim().is_empty() || brief_id.trim().is_empty() {
            return Err(ImplementFlowError::InvalidRequest(
                "resolve_conflict_with_agent needs a project_id and a brief_id".to_string(),
            ));
        }
        spec_materializer::validate_brief_id(&brief_id)?;
        let integration_worktree = self
            .worktrees
            .integration_worktree_path(&project_id, &brief_id)?;
        if !integration_worktree.is_dir() {
            return Err(ImplementFlowError::InvalidRequest(format!(
                "integration worktree for {brief_id} does not exist at {}; Stage 3 must have run first",
                REPO_ROOT_PLACEHOLDER
            )));
        }
        let git = self.git();
        let integration_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let target_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{target_branch}"),
            ])
            .await?;
        if integration_head == target_head
            || is_ancestor(&git, &git.repo_root, &target_head, &integration_head).await?
        {
            // Nothing to resolve: fall through to the reconcile (clean merge is a no-op, the
            // gated acceptance re-offers when the head moved). Still a conflict-resolution
            // dispatch, so the red-verdict gate stays in force.
            return self
                .reconcile_integration_inner(
                    ReconcileIntegrationCommand {
                        project_id,
                        brief_id,
                        integration_branch,
                        target_branch,
                        global_acceptance_cmds,
                        expected_previous_head: None,
                    },
                    true,
                )
                .await;
        }
        let preflight = git
            .execute(
                &integration_worktree,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    &integration_head,
                    &target_head,
                ],
            )
            .await?;
        if preflight.status.code() == Some(0) {
            // The target now merges cleanly (the conflict moved elsewhere): reconcile instead,
            // still under the conflict-resolution red-verdict gate.
            return self
                .reconcile_integration_inner(
                    ReconcileIntegrationCommand {
                        project_id,
                        brief_id,
                        integration_branch,
                        target_branch,
                        global_acceptance_cmds,
                        expected_previous_head: None,
                    },
                    true,
                )
                .await;
        }
        let files = parse_merge_tree_files(&preflight);
        let non_whitelist: Vec<String> = files
            .iter()
            .filter(|file| !is_policy_whitelist_path(file))
            .cloned()
            .collect();

        // Start the real merge in the integration worktree: the in-progress conflict is what the
        // agent resolves (whitelist path) and where the hunk summaries come from (both paths).
        let merge = self
            .start_conflict_merge(
                &git,
                &integration_worktree,
                &integration_branch,
                &target_branch,
            )
            .await;
        let merge = match merge {
            Ok(merge) => merge,
            Err(error) => return Err(error),
        };
        if !non_whitelist.is_empty() {
            // Capture the hunks while the merge is still in progress, then abort before asking:
            // the tree must not sit mid-merge while the Commander decides.
            let provenance = self
                .conflict_provenance(
                    &git,
                    &integration_worktree,
                    &integration_head,
                    &target_head,
                    &merge.unmerged_paths,
                )
                .await?;
            self.abort_conflict_merge(&git, &integration_worktree).await;
            return Err(self
                .report_conflict_resolution_blocked(
                    &project_id,
                    &brief_id,
                    &integration_branch,
                    &target_branch,
                    &integration_head,
                    &target_head,
                    &files,
                    &non_whitelist,
                    &provenance,
                )
                .await);
        }

        // Whitelist-only conflict: hand the in-progress merge to the agent.
        let unmerged = merge.unmerged_paths;
        if unmerged.is_empty() {
            // The merge failed for a non-conflict reason: abort (no-op when clean) and report.
            self.abort_conflict_merge(&git, &integration_worktree).await;
            return Err(self
                .report_agent_failure(
                    &brief_id,
                    &integration_branch,
                    &target_branch,
                    &integration_head,
                    &format!(
                        "the merge itself failed before the agent could run: {}",
                        merge.failure_detail
                    ),
                )
                .await);
        }

        // Run the agent session in the integration worktree: one prompt carrying the policy, the
        // conflict inventory, both provenances, and the conflict hunks.
        let session_id = conflict_resolution_session_id(&brief_id);
        let session_sanitizer = self.session_sanitizer(&integration_worktree);
        let mut boxed_session = self
            .driver
            .spawn(SpawnConfig {
                session_id: session_id.clone(),
                cwd: integration_worktree.clone(),
                profile: AgentSessionProfile::ImplementFlowOrchestrator,
                ipc_url: self.agent.ipc_url.clone(),
                ipc_token: self.agent.ipc_token.clone(),
                pi_binary_path: self.agent.pi_binary_path.clone(),
                extension_paths: self.extension_paths.clone(),
                brief_id: Some(brief_id.clone()),
                sandbox: Some(self.sandbox_spec(&project_id, &brief_id, &integration_worktree)),
            })
            .await?;
        let provenance = self
            .conflict_provenance(
                &git,
                &integration_worktree,
                &integration_head,
                &target_head,
                &unmerged,
            )
            .await?;
        let prompt = build_conflict_resolution_prompt(
            &brief_id,
            &integration_branch,
            &target_branch,
            &integration_head,
            &target_head,
            &unmerged,
            &provenance,
            &session_sanitizer,
        );
        let mut events = boxed_session.subscribe_events();
        let prompt_result = boxed_session.send_prompt(&prompt).await;
        let agent_completed = match prompt_result {
            Ok(()) => self.wait_for_conflict_agent(&mut events, &session_id).await,
            Err(_) => false,
        };
        if let Err(error) = boxed_session.abort().await {
            eprintln!(
                "panel-worker: aborting the conflict-resolution agent session `{session_id}` \
                 failed: {error}"
            );
        }

        // The worktree is the source of truth: the agent finished only if the merge was
        // concluded by a resolution commit (no unmerged paths, head advanced).
        let after_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let leftover = self.unmerged_paths(&git, &integration_worktree).await?;
        if !agent_completed || !leftover.is_empty() || after_head == integration_head {
            self.abort_conflict_merge(&git, &integration_worktree).await;
            let reason = if !leftover.is_empty() {
                format!("the agent left unmerged paths: {}", leftover.join(", "))
            } else if after_head == integration_head {
                "the agent never committed a resolution".to_string()
            } else {
                "the agent session ended abnormally".to_string()
            };
            return Err(self
                .report_agent_failure(
                    &brief_id,
                    &integration_branch,
                    &target_branch,
                    &integration_head,
                    &reason,
                )
                .await);
        }
        self.finish_conflict_resolution(
            &project_id,
            &brief_id,
            &target_branch,
            &global_acceptance_cmds,
            &after_head,
        )
        .await
    }

    /// Ticket 03: the Commander answered the code-conflict question card. Applies the chosen
    /// side to every conflicted file, concludes the merge, re-runs the acceptance commands
    /// under the red-verdict gate, and re-offers the bundle on a pass — the continuation of
    /// [`Self::resolve_conflict_with_agent`]'s blocked path, driven by the Worker's
    /// `DecisionReply` handling for a `conflict-resolution-` session. A
    /// `resolve_manually_and_retry` answer never reaches here: its continuation is the manual
    /// conflict-card path (`conflict_resolved_retry`).
    pub async fn continue_conflict_resolution(
        &self,
        project_id: &str,
        brief_id: &str,
        target_branch: &str,
        global_acceptance_cmds: &[String],
        decision: ConflictSideDecision,
    ) -> Result<ReconcileOutcome, ImplementFlowError> {
        spec_materializer::validate_brief_id(brief_id)?;
        let integration_branch = self.worktrees.integration_branch(brief_id)?;
        let integration_worktree = self
            .worktrees
            .integration_worktree_path(project_id, brief_id)?;
        if !integration_worktree.is_dir() {
            return Err(ImplementFlowError::InvalidRequest(format!(
                "integration worktree for {brief_id} does not exist at {}; Stage 3 must have run first",
                REPO_ROOT_PLACEHOLDER
            )));
        }
        let git = self.git();
        let integration_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let target_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{target_branch}"),
            ])
            .await?;
        if integration_head == target_head
            || is_ancestor(&git, &git.repo_root, &target_head, &integration_head).await?
        {
            return self
                .reconcile_integration_inner(
                    ReconcileIntegrationCommand {
                        project_id: project_id.to_string(),
                        brief_id: brief_id.to_string(),
                        integration_branch,
                        target_branch: target_branch.to_string(),
                        global_acceptance_cmds: global_acceptance_cmds.to_vec(),
                        expected_previous_head: None,
                    },
                    true,
                )
                .await;
        }
        let preflight = git
            .execute(
                &integration_worktree,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    &integration_head,
                    &target_head,
                ],
            )
            .await?;
        if preflight.status.code() == Some(0) {
            return self
                .reconcile_integration_inner(
                    ReconcileIntegrationCommand {
                        project_id: project_id.to_string(),
                        brief_id: brief_id.to_string(),
                        integration_branch,
                        target_branch: target_branch.to_string(),
                        global_acceptance_cmds: global_acceptance_cmds.to_vec(),
                        expected_previous_head: None,
                    },
                    true,
                )
                .await;
        }

        // Start the real merge and take the Commander's chosen side for every conflicted file.
        let merge = self
            .start_conflict_merge(
                &git,
                &integration_worktree,
                &integration_branch,
                target_branch,
            )
            .await?;
        let unmerged = merge.unmerged_paths;
        if unmerged.is_empty() {
            self.abort_conflict_merge(&git, &integration_worktree).await;
            return Err(self
                .report_agent_failure(
                    brief_id,
                    &integration_branch,
                    target_branch,
                    &integration_head,
                    &format!(
                        "the merge itself failed before the decision could be applied: {}",
                        merge.failure_detail
                    ),
                )
                .await);
        }
        let side_flag = match decision {
            ConflictSideDecision::Integration => "--ours",
            ConflictSideDecision::Target => "--theirs",
        };
        let mut unresolved: Vec<String> = Vec::new();
        for path in &unmerged {
            let applied = git
                .execute(&integration_worktree, &["checkout", side_flag, "--", path])
                .await
                .is_ok_and(|output| output.status.success());
            if !applied {
                unresolved.push(path.clone());
            }
        }
        if !unresolved.is_empty() {
            self.abort_conflict_merge(&git, &integration_worktree).await;
            let reason = format!(
                "the chosen side ({}) could not be applied to: {}",
                decision.label(),
                unresolved.join(", ")
            );
            return Err(self
                .report_agent_failure(
                    brief_id,
                    &integration_branch,
                    target_branch,
                    &integration_head,
                    &reason,
                )
                .await);
        }
        // Conclude the merge with the resolution commit; the head only advances here.
        let staged = git
            .execute(&integration_worktree, &["add", "-A"])
            .await
            .is_ok_and(|output| output.status.success());
        let committed = staged
            && git
                .execute(&integration_worktree, &["commit", "--no-edit"])
                .await
                .is_ok_and(|output| output.status.success());
        if !committed {
            self.abort_conflict_merge(&git, &integration_worktree).await;
            let reason = if staged {
                "the resolution commit failed".to_string()
            } else {
                "staging the chosen side failed".to_string()
            };
            return Err(self
                .report_agent_failure(
                    brief_id,
                    &integration_branch,
                    target_branch,
                    &integration_head,
                    &reason,
                )
                .await);
        }
        let after_head = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let leftover = self.unmerged_paths(&git, &integration_worktree).await?;
        if !leftover.is_empty() || after_head == integration_head {
            self.abort_conflict_merge(&git, &integration_worktree).await;
            let reason = if !leftover.is_empty() {
                format!("unmerged paths remain: {}", leftover.join(", "))
            } else {
                "the resolution was never committed".to_string()
            };
            return Err(self
                .report_agent_failure(
                    brief_id,
                    &integration_branch,
                    target_branch,
                    &integration_head,
                    &reason,
                )
                .await);
        }
        self.finish_conflict_resolution(
            project_id,
            brief_id,
            target_branch,
            global_acceptance_cmds,
            &after_head,
        )
        .await
    }

    /// Starts the real `git merge` of `target_branch` into `integration_branch` inside
    /// `worktree` for the conflict-resolution paths. Returns the unmerged paths on a conflicted
    /// merge, or a failure detail when the merge failed for a non-conflict reason (the merge is
    /// aborted in that case; the caller reports it).
    async fn start_conflict_merge(
        &self,
        git: &Git,
        worktree: &Path,
        integration_branch: &str,
        target_branch: &str,
    ) -> Result<StartedConflictMerge, ImplementFlowError> {
        let merge_message = format!("merge {target_branch} into {integration_branch}");
        let merge_output = git
            .execute(
                worktree,
                &[
                    "merge",
                    "--no-edit",
                    "-m",
                    &merge_message,
                    &format!("refs/heads/{target_branch}"),
                ],
            )
            .await?;
        if merge_output.status.success() {
            // The merge landed cleanly (a race resolved the conflict before we started): the
            // caller proceeds straight to the gated re-offer.
            return Ok(StartedConflictMerge {
                unmerged_paths: Vec::new(),
                failure_detail: String::new(),
            });
        }
        let unmerged = self.unmerged_paths(git, worktree).await?;
        if !unmerged.is_empty() {
            return Ok(StartedConflictMerge {
                unmerged_paths: unmerged,
                failure_detail: String::new(),
            });
        }
        // A non-conflict failure: abort (a no-op when nothing is in progress) and hand the
        // diagnostic to the caller.
        self.abort_conflict_merge(git, worktree).await;
        let stderr = String::from_utf8_lossy(&merge_output.stderr)
            .trim()
            .to_string();
        let stdout = String::from_utf8_lossy(&merge_output.stdout)
            .trim()
            .to_string();
        Ok(StartedConflictMerge {
            unmerged_paths: Vec::new(),
            failure_detail: if stderr.is_empty() { stdout } else { stderr },
        })
    }

    /// Aborts an in-progress merge in `worktree` for the conflict-resolution paths. A failed
    /// abort is logged, never swallowed: a worktree left mid-merge would contradict the report's
    /// claim that the integration branch is still at its pre-merge head. Best-effort whenever
    /// nothing is in progress (git exits non-zero for that too, harmlessly).
    async fn abort_conflict_merge(&self, git: &Git, worktree: &Path) {
        match git.execute(worktree, &["merge", "--abort"]).await {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                if !detail.contains("MERGE_HEAD") {
                    eprintln!(
                        "panel-worker: `git merge --abort` failed in {}: {detail}",
                        worktree.display()
                    );
                }
            }
            Err(error) => eprintln!(
                "panel-worker: `git merge --abort` failed in {}: {error}",
                worktree.display()
            ),
        }
    }

    /// Both sides' provenance for the ticket-03 conflict prompt / question card: the commit
    /// subjects each side carries since the merge base, plus conflict-hunk summaries from the
    /// in-progress merge.
    async fn conflict_provenance(
        &self,
        git: &Git,
        worktree: &Path,
        integration_head: &str,
        target_head: &str,
        unmerged: &[String],
    ) -> Result<ConflictProvenance, ImplementFlowError> {
        let base = git
            .run(&["merge-base", integration_head, target_head])
            .await?;
        let integration_commits = commit_subjects_since(git, &base, integration_head).await?;
        let target_commits = commit_subjects_since(git, &base, target_head).await?;
        let worktree_note = "read both sides' documents in the worktree: `.scratch/*/spec.md` \
            (the committing briefs' specs), `GLOSSARY.md`, and `docs/adr/`"
            .to_string();
        Ok(ConflictProvenance {
            integration_commits,
            target_commits,
            hunk_summaries: conflict_hunk_summaries(worktree, unmerged),
            worktree_note,
        })
    }

    /// The tail of the ticket-03 resolution paths: the integration head moved, so the gated
    /// acceptance re-runs and the bundle is re-offered only on a passing verdict.
    async fn finish_conflict_resolution(
        &self,
        project_id: &str,
        brief_id: &str,
        target_branch: &str,
        global_acceptance_cmds: &[String],
        resolved_head: &str,
    ) -> Result<ReconcileOutcome, ImplementFlowError> {
        let acceptance = self
            .gated_stage4_accept(Stage4Request {
                project_id: project_id.to_string(),
                brief_id: brief_id.to_string(),
                target_branch: target_branch.to_string(),
                global_acceptance_cmds: global_acceptance_cmds.to_vec(),
            })
            .await?;
        Ok(ReconcileOutcome {
            integration_head_sha: resolved_head.to_string(),
            merged: true,
            bundle: acceptance.map(|acceptance| acceptance.bundle),
        })
    }

    /// Waits for the conflict-resolution agent's one-shot turn to end, mirroring the drive loop's
    /// exit triggers (`SessionEnded` / `Settled` / `ProcessExited`) and the
    /// configured turn timeout. Returns `false` when the session died abnormally.
    async fn wait_for_conflict_agent(
        &self,
        events: &mut broadcast::Receiver<AgentTelemetryEvent>,
        session_id: &str,
    ) -> bool {
        let deadline = self
            .agent_turn_timeout
            .map(|budget| tokio::time::Instant::now() + budget);
        loop {
            let recv = async {
                match deadline {
                    Some(dl) => tokio::time::timeout_at(dl, events.recv()).await,
                    None => Ok(events.recv().await),
                }
            };
            match recv.await {
                Err(_) | Ok(Err(_)) => return false,
                // `TurnCompleted` fires after every single LLM turn — the conflict agent needs
                // several (read/write/bash) — so only run-level events end the wait:
                // `SessionEnded`/`SessionSettled` close the whole prompt run (telemetry.rs),
                // and `ProcessExited` means the agent is gone for good.
                Ok(Ok(event)) => match event {
                    AgentTelemetryEvent::SessionSettled {
                        session_id: ended, ..
                    }
                    | AgentTelemetryEvent::SessionEnded {
                        session_id: ended, ..
                    } if ended == session_id => {
                        return true;
                    }
                    AgentTelemetryEvent::ProcessExited { session_id: ended }
                        if ended == session_id =>
                    {
                        return true;
                    }
                    _ => {}
                },
            }
        }
    }

    /// Unmerged paths in `worktree`, as repo-relative paths.
    async fn unmerged_paths(
        &self,
        git: &Git,
        worktree: &Path,
    ) -> Result<Vec<String>, ImplementFlowError> {
        let out = git
            .run_in(worktree, &["diff", "--name-only", "--diff-filter=U"])
            .await?;
        Ok(out
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect())
    }

    /// Emits the ticket-03 `HumanDecisionRequested` question card — both provenances (heads,
    /// commit subjects, conflict hunks, both sides' documents) with trade-off options — plus the
    /// honest [`WorkerEvent::AcceptanceFinalizeFailed`] that keeps the Stage 4 conflict card
    /// actionable while the Commander decides, and returns the error for
    /// [`Self::resolve_conflict_with_agent`].
    #[allow(clippy::too_many_arguments)]
    async fn report_conflict_resolution_blocked(
        &self,
        project_id: &str,
        brief_id: &str,
        integration_branch: &str,
        target_branch: &str,
        integration_head: &str,
        target_head: &str,
        files: &[String],
        non_whitelist: &[String],
        provenance: &ConflictProvenance,
    ) -> ImplementFlowError {
        let rendered_files: Vec<String> = files
            .iter()
            .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
            .collect();
        let rendered_non_whitelist: Vec<String> = non_whitelist
            .iter()
            .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
            .collect();
        let raw_question = format!(
            "Merging `{target_head}` into `{integration_branch}` (head {integration_head}) \
             conflicts in {}: the conflict-resolution agent does not auto-resolve files outside \
             the `docs/merge-conflict-policy.md` whitelist ({}). Choose a direction for the \
             non-documentation conflict:

- `keep_integration_side`: keep this brief's version for every non-whitelist conflict. The \
  target side's change is discarded — check that its intent is covered elsewhere; risk: \
  silently drops the other brief's behaviour change.
- `keep_target_side`: adopt the target side's version for every non-whitelist conflict. This \
  brief's change is discarded — rework may be needed; risk: loses this brief's implementation.
- `resolve_manually_and_retry`: nothing is changed automatically. Edit the conflict on the \
  integration branch, commit, then use \u{201c}I Resolved It Manually\u{201d} on the conflict card. \
  Safest for semantic entanglements.

The answer is applied by the Worker (first two options) or left to you (third).",
            rendered_files.join(", "),
            rendered_non_whitelist.join(", "),
            integration_branch = integration_branch,
        );
        let raw_context = format!(
            "Integration side: `{integration_branch}` at {integration_head}; its commits: {}. \
             Target side: `{target_branch}` at {target_head}; its commits: {}. \
             Conflict files: {}. Conflict hunks: {}. {}. Policy: docs/merge-conflict-policy.md — \
             code, protocol, and behavioural conflicts are never auto-resolved.",
            provenance.integration_commits.join("; "),
            provenance.target_commits.join("; "),
            rendered_files.join(", "),
            provenance.hunk_summaries.join(" | "),
            provenance.worktree_note,
            integration_branch = integration_branch,
            target_branch = target_branch,
        );
        let session_id = conflict_resolution_session_id(brief_id);
        let mut question = HumanDecisionRequestedEvent {
            session_id: session_id.clone(),
            ask_id: String::new(),
            project_id: Some(project_id.to_string()),
            brief_id: Some(brief_id.to_string()),
            ticket_id: String::new(),
            agent_kind: None,
            session_cwd: None,
            session_label: None,
            question: self.scrubbed_text(&raw_question),
            options: vec![
                CONFLICT_OPTION_KEEP_INTEGRATION.to_string(),
                CONFLICT_OPTION_KEEP_TARGET.to_string(),
                CONFLICT_OPTION_RESOLVE_MANUALLY.to_string(),
            ],
            recommended_option: CONFLICT_OPTION_RESOLVE_MANUALLY.to_string(),
            context: self.scrubbed_text(&raw_context),
        };
        if let Err(error) = self.sanitizer.scrub_and_validate(&mut question) {
            eprintln!("panel-worker: dropping the conflict question card for {brief_id}: {error}");
        } else {
            let _ = self.emit(WorkerEvent::HumanDecisionRequested(question));
        }
        let raw_reason = format!(
            "conflict resolution blocked: {} outside the documentation whitelist must be decided \
             by the Commander (conflict in {integration_branch} against `{target_branch}` at \
             {target_head}, head {integration_head})",
            rendered_non_whitelist.join(", "),
        );
        let reason = self.scrubbed_text(&raw_reason);
        let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: brief_id.to_string(),
                target_branch: target_branch.to_string(),
                head_commit_sha: integration_head.to_string(),
                reason: reason.clone(),
                conflict_files: files.to_vec(),
            },
        ));
        ImplementFlowError::ConflictResolutionBlocked {
            integration_branch: integration_branch.to_string(),
            target_branch: target_branch.to_string(),
            files: files.to_vec(),
            reason,
        }
    }

    /// Emits the honest [`WorkerEvent::AcceptanceFinalizeFailed`] for a conflict-resolution
    /// attempt that gave up (agent or chosen-side application) and returns the error.
    async fn report_agent_failure(
        &self,
        brief_id: &str,
        integration_branch: &str,
        target_branch: &str,
        integration_head: &str,
        detail: &str,
    ) -> ImplementFlowError {
        let raw_reason = format!(
            "conflict resolution failed on `{integration_branch}` against `{target_branch}`: \
             {detail}. The merge was aborted; the integration branch is still at \
             {integration_head}.",
        );
        let reason = self.scrubbed_text(&raw_reason);
        let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
            AcceptanceFinalizeFailedEvent {
                brief_id: brief_id.to_string(),
                target_branch: target_branch.to_string(),
                head_commit_sha: integration_head.to_string(),
                reason: reason.clone(),
                conflict_files: Vec::new(),
            },
        ));
        ImplementFlowError::ConflictResolutionAgentFailed {
            integration_branch: integration_branch.to_string(),
            reason,
        }
    }

    /// Finishes the accepted requirement locally (`LocalMerge` or `TagArchive`), then archives
    /// `.pi/matt-implement/<brief_id>/`, updates `.scratch/<brief_id>/spec.md`, tears down
    /// brief-owned worktrees, and clears `stage4-offered`.
    pub async fn finalize_acceptance(
        &self,
        command: FinalizeAcceptanceCommand,
    ) -> Result<FinalizeOutcome, ImplementFlowError> {
        let expected_branch = self.worktrees.integration_branch(&command.brief_id)?;
        if command.integration_branch != expected_branch {
            return Err(ImplementFlowError::InvalidRequest(format!(
                "finalize named {:?} but requirement {} owns {:?}",
                command.integration_branch, command.brief_id, expected_branch
            )));
        }
        let git = self.git();
        let repo_root = self.worktrees.repo_root();
        let actual = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{expected_branch}"),
            ])
            .await?;
        if actual != command.integration_commit_sha {
            return Err(ImplementFlowError::SignedOffCommitMismatch {
                integration_branch: expected_branch,
                signed_off: command.integration_commit_sha,
                actual,
            });
        }

        let outcome = match command.mode {
            FinalizeAcceptanceMode::LocalMerge => {
                let target_ref = format!("refs/heads/{}", command.target_branch);
                let target_head = git.run(&["rev-parse", "--verify", &target_ref]).await?;
                if is_ancestor(
                    &git,
                    repo_root,
                    &command.integration_commit_sha,
                    &target_head,
                )
                .await?
                {
                    return Err(ImplementFlowError::NotFastForward {
                        target_branch: command.target_branch,
                        target_head,
                        integration_commit_sha: command.integration_commit_sha,
                    });
                }
                let checked_out_branch = current_checked_out_branch(&git, repo_root).await?;

                if checked_out_branch.as_deref() == Some(command.target_branch.as_str()) {
                    // `repo_root` itself is checked out on `target_branch`: never run raw
                    // `update-ref` behind a live working tree; refuse dirty trees cleanly and
                    // perform `git merge` inside `repo_root` so HEAD, index, and files stay aligned.
                    let status = inspect_git_status_in(&git, repo_root).await?;
                    if !status.domain_docs.is_empty() || !status.unrelated.is_empty() {
                        let dirty: Vec<String> = status
                            .domain_docs
                            .iter()
                            .chain(status.unrelated.iter())
                            .map(|p| format!("{REPO_ROOT_PLACEHOLDER}/{p}"))
                            .collect();
                        let reason = self.scrubbed_text(&format!(
                            "repository root has `{}` checked out with uncommitted changes in: {}",
                            command.target_branch,
                            dirty.join(", ")
                        ));
                        let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                            AcceptanceFinalizeFailedEvent {
                                brief_id: command.brief_id.clone(),
                                target_branch: command.target_branch.clone(),
                                head_commit_sha: command.integration_commit_sha.clone(),
                                reason: reason.clone(),
                                conflict_files: Vec::new(),
                            },
                        ));
                        return Err(ImplementFlowError::DirtyTargetCheckout {
                            target_branch: command.target_branch,
                            reason,
                        });
                    }
                    let merged_sha = self
                        .run_git_merge_in(&git, repo_root, &command, &target_head)
                        .await?;
                    FinalizeOutcome {
                        mode: command.mode,
                        commit_sha: merged_sha,
                        target_branch: Some(command.target_branch.clone()),
                        tag: None,
                    }
                } else if is_ancestor(
                    &git,
                    repo_root,
                    &target_head,
                    &command.integration_commit_sha,
                )
                .await?
                {
                    git.run(&[
                        "update-ref",
                        &target_ref,
                        &command.integration_commit_sha,
                        &target_head,
                    ])
                    .await?;
                    FinalizeOutcome {
                        mode: command.mode,
                        commit_sha: command.integration_commit_sha.clone(),
                        target_branch: Some(command.target_branch.clone()),
                        tag: None,
                    }
                } else {
                    let merge_dir = self.worktrees.ticket_worktree_path(
                        &command.project_id,
                        &command.brief_id,
                        FINALIZE_CHECKOUT_SUFFIX,
                    )?;
                    if let Some(parent) = merge_dir.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|source| ImplementFlowError::io(parent, source))?;
                    }
                    if merge_dir.exists() {
                        Self::remove_checkout(&git, &merge_dir).await;
                    }
                    let merge_dir_str = utf8_path(&merge_dir)?;
                    git.run(&["worktree", "add", "--detach", merge_dir_str, &target_head])
                        .await?;

                    let merged_sha = match self
                        .run_git_merge_in(&git, &merge_dir, &command, &target_head)
                        .await
                    {
                        Ok(sha) => {
                            Self::remove_checkout(&git, &merge_dir).await;
                            sha
                        }
                        Err(err) => {
                            Self::remove_checkout(&git, &merge_dir).await;
                            return Err(err);
                        }
                    };
                    git.run(&["update-ref", &target_ref, &merged_sha, &target_head])
                        .await?;
                    FinalizeOutcome {
                        mode: command.mode,
                        commit_sha: merged_sha,
                        target_branch: Some(command.target_branch.clone()),
                        tag: None,
                    }
                }
            }
            FinalizeAcceptanceMode::TagArchive => {
                let tag = acceptance_tag(&command.brief_id);
                let tag_ref = format!("refs/tags/{tag}");
                let exists = git
                    .execute(repo_root, &["rev-parse", "--verify", "--quiet", &tag_ref])
                    .await?
                    .status
                    .success();
                if exists {
                    return Err(ImplementFlowError::TagExists { tag });
                }
                git.run(&["tag", &tag, &command.integration_commit_sha])
                    .await?;
                FinalizeOutcome {
                    mode: command.mode,
                    commit_sha: command.integration_commit_sha.clone(),
                    target_branch: None,
                    tag: Some(tag),
                }
            }
        };

        let merged = matches!(command.mode, FinalizeAcceptanceMode::LocalMerge);
        let spec_status = if merged {
            "Merged"
        } else {
            "Accepted (Tagged)"
        };
        let _cleanup_outcome = self
            .brief_teardown(
                &command.project_id,
                &command.brief_id,
                Some(spec_status),
                merged,
                self.subagent_drain_grace,
            )
            .await;

        let _ = self.emit(WorkerEvent::AcceptanceFinalized(AcceptanceFinalizedEvent {
            project_id: command.project_id,
            brief_id: command.brief_id,
            mode: outcome.mode,
            commit_sha: outcome.commit_sha.clone(),
            target_branch: outcome.target_branch.clone(),
            tag: outcome.tag.clone(),
        }));

        Ok(outcome)
    }

    async fn run_git_merge_in(
        &self,
        git: &Git,
        dir: &Path,
        command: &FinalizeAcceptanceCommand,
        target_head: &str,
    ) -> Result<String, ImplementFlowError> {
        let merge_message = format!(
            "merge {} into {}",
            command.integration_branch, command.target_branch
        );
        let merge_output = git
            .execute(
                dir,
                &[
                    "merge",
                    "--no-edit",
                    "-m",
                    &merge_message,
                    &command.integration_commit_sha,
                ],
            )
            .await?;

        if !merge_output.status.success() {
            let stderr = String::from_utf8_lossy(&merge_output.stderr)
                .trim()
                .to_string();
            let stdout = String::from_utf8_lossy(&merge_output.stdout)
                .trim()
                .to_string();
            let files: Vec<String> = git
                .run_in(dir, &["diff", "--name-only", "--diff-filter=U"])
                .await
                .unwrap_or_default()
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect();
            let _ = git.execute(dir, &["merge", "--abort"]).await;

            let conflict_detail = if !stderr.is_empty() { stderr } else { stdout };
            let raw_reason = if files.is_empty() {
                format!(
                    "merge into `{}` failed: {}",
                    command.target_branch, conflict_detail
                )
            } else {
                let rendered_files: Vec<String> = files
                    .iter()
                    .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
                    .collect();
                format!(
                    "merge conflict against `{}` in {}: {}",
                    command.target_branch,
                    rendered_files.join(", "),
                    conflict_detail
                )
            };
            let reason = self.scrubbed_text(&raw_reason);
            let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                AcceptanceFinalizeFailedEvent {
                    brief_id: command.brief_id.clone(),
                    target_branch: command.target_branch.clone(),
                    head_commit_sha: command.integration_commit_sha.clone(),
                    reason: reason.clone(),
                    conflict_files: files.clone(),
                },
            ));
            return Err(ImplementFlowError::MergeConflict {
                target_branch: command.target_branch.clone(),
                target_head: target_head.to_string(),
                integration_commit_sha: command.integration_commit_sha.clone(),
                files,
                reason,
            });
        }

        git.run_in(dir, &["rev-parse", "HEAD"]).await
    }

    async fn brief_teardown(
        &self,
        project_id: &str,
        brief_id: &str,
        spec_status: Option<&str>,
        delete_branch: bool,
        subagent_wait_grace: Duration,
    ) -> crate::worktree_mgr::WorktreeCleanupOutcome {
        let mut identities = Vec::new();
        // Sign-off (`FinalizeAcceptance`), archive, and cancellation end the kept-alive Stage 3
        // session: gracefully stop it and wait for process exit before deleting directories (`ADR-0024`).
        if let Some(registry) = &self.sessions {
            if let Some(ids) = registry
                .stop_live_session_and_wait(
                    &implement_flow_session_id(brief_id),
                    Duration::from_secs(2),
                )
                .await
            {
                identities = ids;
            }
        }

        let mut worktree_roots = Vec::new();
        if let Ok(wt) = self
            .worktrees
            .integration_worktree_path(project_id, brief_id)
        {
            worktree_roots.push(wt);
        }
        if let Ok(container) = self.worktrees.subagent_container_path(project_id, brief_id) {
            worktree_roots.push(container);
        }
        if let Ok(Some(symlink)) = self.worktrees.managed_subagent_symlink_path(brief_id) {
            worktree_roots.push(symlink);
        }

        // Wait (if grace > 0) for detached subagents to finish naturally, then SIGTERM -> grace -> SIGKILL.
        let _killed = crate::active_subagents::drain_subagent_pids(
            self.active_subagents.as_ref(),
            &identities,
            &worktree_roots,
            subagent_wait_grace,
            self.force_kill_grace,
        )
        .await;

        let repo_root = self.worktrees.repo_root();
        let extra_paths = self.archive_and_collect_subagent_worktrees(project_id, brief_id);
        if let Some(status) = spec_status {
            let write_res = if status == "Closed (Archived)" {
                spec_materializer::ensure_scratch_spec_status(repo_root, brief_id, status)
            } else {
                spec_materializer::mark_scratch_spec_status(repo_root, brief_id, status)
            };
            if let Err(err) = write_res {
                eprintln!(
                    "panel-worker: could not mark .scratch/{brief_id}/spec.md as {status}: {err}"
                );
            }
        }

        let mut outcome = crate::worktree_mgr::WorktreeCleanupOutcome::default();
        match self
            .worktrees
            .cleanup_brief_worktrees(project_id, brief_id, &extra_paths, true, delete_branch)
            .await
        {
            Ok(sub) => outcome.merge(sub),
            Err(err) => {
                outcome
                    .failed_paths
                    .push((repo_root.to_path_buf(), err.to_string()));
            }
        }

        if let Err(err) = self.clear_stage4_offer(project_id, brief_id) {
            eprintln!("panel-worker: could not clear stage4-offered for {brief_id}: {err}");
        }

        if !outcome.is_clean() {
            self.emit_cleanup_failed(project_id, Some(brief_id), &outcome);
        }
        outcome
    }

    fn emit_cleanup_failed(
        &self,
        project_id: &str,
        brief_id: Option<&str>,
        outcome: &crate::worktree_mgr::WorktreeCleanupOutcome,
    ) {
        let failed_paths: Vec<String> = outcome
            .failed_paths
            .iter()
            .map(|(p, _)| self.scrubbed_text(&p.display().to_string()))
            .collect();
        let failed_branches: Vec<String> = outcome
            .failed_branches
            .iter()
            .map(|(b, _)| b.clone())
            .collect();
        let reason = self.scrubbed_text(&outcome.summary_reason());
        let _ = self.emit(WorkerEvent::WorktreeCleanupFailed(
            WorktreeCleanupFailedEvent {
                project_id: project_id.to_string(),
                brief_id: brief_id.map(str::to_string),
                failed_paths,
                failed_branches,
                reason,
            },
        ));
    }

    /// Cleans up a requirement on explicit cancellation (`CancelBrief`): immediately stops live
    /// sessions and detached subagents, archives any `.pi/matt-implement/<brief_id>/` trace back to
    /// `repo_root`, removes `<brief_id>-*` worktrees and `panel/<brief_id>/integration`, clears
    /// `stage4-offered`, and marks `repo_root/.scratch/<brief_id>/spec.md` as `Closed (Archived)`.
    pub async fn cancel_brief(
        &self,
        project_id: &str,
        brief_id: &str,
    ) -> crate::worktree_mgr::WorktreeCleanupOutcome {
        self.brief_teardown(
            project_id,
            brief_id,
            Some("Closed (Archived)"),
            true,
            Duration::ZERO,
        )
        .await
    }

    /// Unified archive reclamation (`HubCommand::ArchiveBrief`, `ADR-0024`).
    ///
    /// When `already_accepted == false`, behaves like cancellation (immediate drain, delete
    /// unmerged integration branch, mark `spec.md` as `Closed (Archived)`).
    /// When `already_accepted == true`, idempotently reclaims residual worktrees/symlinks without
    /// overwriting an existing `Merged` / `Accepted (Tagged)` status or tag.
    pub async fn archive_brief(
        &self,
        project_id: &str,
        brief_id: &str,
        already_accepted: bool,
    ) -> crate::worktree_mgr::WorktreeCleanupOutcome {
        if already_accepted {
            self.brief_teardown(project_id, brief_id, None, false, Duration::ZERO)
                .await
        } else {
            self.brief_teardown(
                project_id,
                brief_id,
                Some("Closed (Archived)"),
                true,
                Duration::ZERO,
            )
            .await
        }
    }

    /// Removes transient subagent child `pi-worktree-*` checkouts on `AbortSession` while
    /// preserving `<brief_id>-integration` for Cold Resume (`ADR-0016`).
    pub async fn cleanup_aborted_session_worktrees(&self, project_id: &str, brief_id: &str) {
        let extra_paths = self.collect_flow_subagent_worktrees(project_id, brief_id);
        match self
            .worktrees
            .cleanup_brief_worktrees(project_id, brief_id, &extra_paths, false, false)
            .await
        {
            Ok(outcome) if !outcome.is_clean() => {
                self.emit_cleanup_failed(project_id, Some(brief_id), &outcome);
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "panel-worker: AbortSession child worktree cleanup for {brief_id} failed: {err}"
                );
            }
        }
    }

    fn collect_flow_subagent_worktrees(&self, project_id: &str, brief_id: &str) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(wt) = self
            .worktrees
            .integration_worktree_path(project_id, brief_id)
        {
            paths.extend(collect_recorded_worktree_paths(
                &wt.join(".pi").join("matt-implement").join(brief_id),
            ));
        }
        paths.extend(collect_recorded_worktree_paths(
            &self
                .worktrees
                .repo_root()
                .join(".pi")
                .join("matt-implement")
                .join(brief_id),
        ));
        paths
    }

    fn archive_and_collect_subagent_worktrees(
        &self,
        project_id: &str,
        brief_id: &str,
    ) -> Vec<PathBuf> {
        if let Ok(wt) = self
            .worktrees
            .integration_worktree_path(project_id, brief_id)
        {
            let src = wt.join(".pi").join("matt-implement").join(brief_id);
            if src.is_dir() {
                let dst = self
                    .worktrees
                    .repo_root()
                    .join(".pi")
                    .join("matt-implement")
                    .join(brief_id);
                if let Err(err) = crate::worktree_mgr::copy_dir_skip_symlinks(&src, &dst) {
                    eprintln!(
                        "panel-worker: could not archive .pi/matt-implement/{brief_id}: {err}"
                    );
                }
            }
        }
        self.collect_flow_subagent_worktrees(project_id, brief_id)
    }

    async fn run_global_acceptance(
        &self,
        project_id: &str,
        brief_id: &str,
        integration_head_sha: &str,
        cmds: &[String],
    ) -> Result<VerifyReport, ImplementFlowError> {
        let git = self.git();
        let path = self.worktrees.ticket_worktree_path(
            project_id,
            brief_id,
            ACCEPTANCE_CHECKOUT_SUFFIX,
        )?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ImplementFlowError::io(parent, source))?;
        }
        if path.exists() {
            Self::remove_checkout(&git, &path).await;
        }
        let path_str = utf8_path(&path)?;
        git.run(&[
            "worktree",
            "add",
            "--detach",
            path_str,
            integration_head_sha,
        ])
        .await?;
        let sandbox = self.sandbox_spec(project_id, brief_id, &path);
        let report = self.run_verify_cmds(&path, cmds, Some(&sandbox)).await;
        Self::remove_checkout(&git, &path).await;
        Ok(report)
    }

    async fn run_verify_cmds(
        &self,
        worktree: &Path,
        cmds: &[String],
        sandbox: Option<&crate::sandbox::ManagedSandboxSpec>,
    ) -> VerifyReport {
        let mut results = Vec::with_capacity(cmds.len());
        let mut all_passed = true;

        for cmd in cmds {
            let result = self.run_one_verify_cmd(worktree, cmd, sandbox).await;
            let passed = result.exit_code == 0;
            results.push(result);
            if !passed {
                all_passed = false;
                break;
            }
        }

        VerifyReport {
            ticket_id: None,
            phase: VerifyPhase::GlobalAcceptance,
            passed: all_passed,
            results,
            ran_at_ms: now_unix_millis(),
        }
    }

    async fn run_one_verify_cmd(
        &self,
        worktree: &Path,
        command_line: &str,
        sandbox: Option<&crate::sandbox::ManagedSandboxSpec>,
    ) -> VerifyCmdResult {
        let started = Instant::now();
        let raw_args = [
            std::ffi::OsString::from("-c"),
            std::ffi::OsString::from(command_line),
        ];
        let (program, args) =
            match crate::sandbox::wrap_command(sandbox, std::ffi::OsStr::new("/bin/sh"), &raw_args)
            {
                Ok(pair) => pair,
                Err(err) => {
                    return VerifyCmdResult {
                        command: self.scrubbed_text(command_line),
                        exit_code: -1,
                        duration_ms: started.elapsed().as_millis() as u64,
                        log_tail: self.scrubbed_text(&format!("sandbox setup failed: {err}")),
                    };
                }
            };
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(worktree)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return VerifyCmdResult {
                    command: self.scrubbed_text(command_line),
                    exit_code: -1,
                    duration_ms: started.elapsed().as_millis() as u64,
                    log_tail: self.scrubbed_text(&format!("failed to spawn command: {error}")),
                };
            }
        };
        let pid = child.id();

        match tokio::time::timeout(self.verify_cmd_timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => {
                let mut combined = String::new();
                combined.push_str(&String::from_utf8_lossy(&output.stdout));
                if !output.stderr.is_empty() {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(&String::from_utf8_lossy(&output.stderr));
                }
                let tail = tail_of(&combined, self.log_tail_lines, MAX_LOG_TAIL_BYTES);
                VerifyCmdResult {
                    command: self.scrubbed_text(command_line),
                    exit_code: output.status.code().unwrap_or(-1),
                    duration_ms: started.elapsed().as_millis() as u64,
                    log_tail: self.scrubbed_text(&tail),
                }
            }
            Ok(Err(error)) => VerifyCmdResult {
                command: self.scrubbed_text(command_line),
                exit_code: -1,
                duration_ms: started.elapsed().as_millis() as u64,
                log_tail: self.scrubbed_text(&format!("command I/O failed: {error}")),
            },
            Err(_) => {
                if let Some(pid) = pid {
                    process_group::terminate_process_group(pid);
                }
                VerifyCmdResult {
                    command: self.scrubbed_text(command_line),
                    exit_code: TIMED_OUT_EXIT_CODE,
                    duration_ms: started.elapsed().as_millis() as u64,
                    log_tail: format!("timed out after {}s", self.verify_cmd_timeout.as_secs()),
                }
            }
        }
    }

    async fn remove_checkout(git: &Git, path: &Path) {
        if let Err((failed_path, err)) =
            crate::worktree_mgr::force_remove_git_worktree(&git.repo_root, &git.program, path).await
        {
            eprintln!(
                "panel-worker: could not remove checkout `{}` (residual `{}`): {err}",
                path.display(),
                failed_path.display()
            );
        }
    }

    async fn file_diff_summaries(
        &self,
        git: &Git,
        base: &str,
        head_sha: &str,
    ) -> Result<Vec<FileDiffSummary>, ImplementFlowError> {
        let range = format!("{base}..{head_sha}");
        let numstat = git.run(&["diff", "--numstat", &range]).await?;
        Ok(numstat
            .lines()
            .filter_map(|line| {
                let mut columns = line.split('\t');
                let additions = columns.next()?;
                let deletions = columns.next()?;
                let path = columns.next()?;
                Some(FileDiffSummary {
                    path: format!("{REPO_ROOT_PLACEHOLDER}/{path}"),
                    additions: additions.parse().unwrap_or(0),
                    deletions: deletions.parse().unwrap_or(0),
                })
            })
            .collect())
    }

    async fn contract_diff_summaries(
        &self,
        git: &Git,
        base: &str,
        head_sha: &str,
    ) -> Result<Vec<ContractDiffSummary>, ImplementFlowError> {
        let range = format!("{base}..{head_sha}");
        let changed = git
            .run(&["diff", "--name-only", &range])
            .await?
            .lines()
            .filter(|path| path.ends_with(".rs"))
            .map(str::to_string)
            .collect::<Vec<_>>();

        let mut summaries = Vec::new();
        for path in changed {
            let diff = git.run(&["diff", "-U0", &range, "--", &path]).await?;
            let mut before: BTreeMap<String, String> = BTreeMap::new();
            let mut after: BTreeMap<String, String> = BTreeMap::new();
            for line in diff.lines() {
                let (bucket, body) = match line.as_bytes().first() {
                    Some(b'-') if !line.starts_with("---") => (&mut before, &line[1..]),
                    Some(b'+') if !line.starts_with("+++") => (&mut after, &line[1..]),
                    _ => continue,
                };
                let Some(signature) = contract_signature(body) else {
                    continue;
                };
                if let Some(name) = contract_item_name(&signature) {
                    bucket.insert(name, signature);
                }
            }
            let module = rust_module_path(&path);
            let sanitized_path = format!("{REPO_ROOT_PLACEHOLDER}/{path}");
            for (name, before_signature) in &before {
                let item_path = format!("{module}::{name}");
                match after.get(name) {
                    Some(after_signature) => summaries.push(ContractDiffSummary {
                        path: sanitized_path.clone(),
                        item_path,
                        change: ContractChange::SignatureChanged,
                        before_signature: Some(before_signature.clone()),
                        after_signature: Some(after_signature.clone()),
                    }),
                    None => summaries.push(ContractDiffSummary {
                        path: sanitized_path.clone(),
                        item_path,
                        change: ContractChange::Removed,
                        before_signature: Some(before_signature.clone()),
                        after_signature: None,
                    }),
                }
            }
            for (name, after_signature) in &after {
                if before.contains_key(name) {
                    continue;
                }
                summaries.push(ContractDiffSummary {
                    path: sanitized_path.clone(),
                    item_path: format!("{module}::{name}"),
                    change: ContractChange::Added,
                    before_signature: None,
                    after_signature: Some(after_signature.clone()),
                });
            }
        }
        summaries.sort_by(|left, right| {
            (left.path.as_str(), left.item_path.as_str())
                .cmp(&(right.path.as_str(), right.item_path.as_str()))
        });
        Ok(summaries)
    }

    async fn merge_base_with(
        &self,
        git: &Git,
        left: &str,
        right: &str,
    ) -> Result<String, ImplementFlowError> {
        git.run(&["merge-base", left, right]).await
    }
}

// ---------------------------------------------------------------------------
// Prompt builder & ledger / events.jsonl / notes.md parsers
// ---------------------------------------------------------------------------

/// The explicit pi skill command that loads the Stage 3 orchestration instructions.
///
/// pi's RPC input expansion (`_expandSkillCommand`) only recognises `/skill:<name>` at byte 0 and
/// splits the skill name from its arguments strictly on an ASCII space (`text.indexOf(" ")`), NOT
/// on newlines. Passing `"/skill:pi-matt-implement-flow\n\n..."` silently passes through unexpanded;
/// always separate the command from the following prompt with `" "`. Sending the bare
/// `/pi-matt-implement-flow` text also leaves the skill unloaded (it is additionally hidden from
/// model selection by `disable-model-invocation: true`), so the agent never reads SKILL.md.
const IMPLEMENT_FLOW_SKILL_COMMAND: &str = "/skill:pi-matt-implement-flow";

/// Shared Acceptance Guide format rule embedded across every Stage 3 / Rework / Self-Repair /
/// Guide-nudge prompt (`ADR-0023`).
fn acceptance_guide_rule(brief_id: &str) -> String {
    format!(
        "Acceptance Guide (REQUIRED before sealing the ledger):\n\
         Write or update `.scratch/{brief_id}/acceptance-guide.md` concisely (avoid verbose prose \
         or 'unit tests passed' logs). Organize it by feature module as a clear checklist of \
         feature items + concrete verification steps (commands/actions + expected observations, \
         with minimal startup prerequisites only if needed).\n\
         Fixed Markdown format (parsed into an interactive checklist by panel-web):\n\
         - Do NOT write a top-level `#` heading.\n\
         - Group modules with `## <模块名>`.\n\
         - Write each item as a GFM task list item: `- [ ] <功能点> —— <检验方法与预期结果>`.\n\
         - Put multi-line commands in an indented fenced code block under that list item.\n\
         Example:\n\
         ```markdown\n\
         ## 模块：Stage 4 签收页\n\
         - [ ] 验收指南默认展开 —— 打开 Accept 标签，应看到“验收指南”卡片\n\
         - [ ] 复制命令 —— 点击代码块复制按钮，粘贴结果与原文一致\n\
         ```"
    )
}

/// Builds the orchestrator prompt for `/skill:pi-matt-implement-flow`.
pub fn build_implement_flow_prompt(
    brief_id: &str,
    spec_path: &str,
    integration_branch: &str,
    mode: &ImplementFlowMode,
) -> String {
    let normalized_spec = spec_path.strip_prefix("<REPO_ROOT>/").unwrap_or(spec_path);
    let zh_rule = crate::stage2_grill_runner::MANDATORY_ZH_CN_PROMPT_RULE;
    let guide_rule = acceptance_guide_rule(brief_id);
    match mode {
        ImplementFlowMode::Initial => format!(
            "{IMPLEMENT_FLOW_SKILL_COMMAND} \
             {zh_rule}\n\n\
             Execute the implementation flow for brief `{brief_id}` on branch `{integration_branch}`.\n\
             Spec: `{normalized_spec}`\n\
             Issues: `.scratch/{brief_id}/issues/`\n\
             Ledger directory: `.pi/matt-implement/{brief_id}/`\n\n\
             {guide_rule}\n\n\
             If you need a human decision, call `ask_human_decision` (or record the blocker in \
             `.pi/matt-implement/{brief_id}/notes.md` and pause). When all tickets and the \
             final-reviewer pass, mark `.pi/matt-implement/{brief_id}/ledger.md` with \
             `state: complete` and `final: ready`."
        ),
        ImplementFlowMode::ColdResume(resolution) => {
            let note = resolution.note.trim();
            let decision_line = if resolution.chosen_option_id.as_deref()
                == Some(CARD_OPTION_CUSTOM_DECISION)
            {
                format!(
                    "Commander custom directive (card `{}`, instead of offered options): {note}",
                    resolution.card_id
                )
            } else {
                let chosen = resolution.chosen_option_id.as_deref().unwrap_or("continue");
                let note_section = if note.is_empty() {
                    String::new()
                } else {
                    format!("\nCommander note: {note}")
                };
                format!(
                    "Commander decision (card `{}`): `{chosen}`{note_section}",
                    resolution.card_id
                )
            };
            format!(
                "{IMPLEMENT_FLOW_SKILL_COMMAND} \
                 {zh_rule}\n\n\
                 Cold Resume for brief `{brief_id}` on branch `{integration_branch}`.\n\
                 Spec: `{normalized_spec}`\n\
                 Ledger directory: `.pi/matt-implement/{brief_id}/`\n\n\
                 {decision_line}\n\n\
                 {guide_rule}\n\n\
                 Resume `/skill:pi-matt-implement-flow` from `.pi/matt-implement/{brief_id}/ledger.md` \
                 and complete all remaining work until `state: complete` and `final: ready`."
            )
        }
        ImplementFlowMode::Stage4Rework { feedback } => format!(
            "{IMPLEMENT_FLOW_SKILL_COMMAND} \
             {zh_rule}\n\n\
             Stage 4 Reject & Rework for brief `{brief_id}` on branch `{integration_branch}`.\n\
             Spec: `{normalized_spec}`\n\
             Ledger directory: `.pi/matt-implement/{brief_id}/`\n\n\
             The ledger has been unsealed back to `state: running` (`final: none`).\n\n\
             Commander Git-review feedback:\n{feedback}\n\n\
             {guide_rule}\n\n\
             Resume `/skill:pi-matt-implement-flow` on `{integration_branch}`, address the feedback, \
             commit the changes on the branch (leave a clean tree), \
             update `.scratch/{brief_id}/acceptance-guide.md`, re-run verification and \
             final-reviewer, and re-seal `.pi/matt-implement/{brief_id}/ledger.md` to \
             `state: complete` and `final: ready`."
        ),
    }
}

/// Builds the in-place wake prompt injected into a kept-alive (idle) `/skill:pi-matt-implement-flow`
/// orchestrator session when a Commander decision arrives via `DecisionReply` while no IPC ask
/// waiter is registered (the Stage 3 fallback card path). The session keeps its full conversation
/// context, so unlike [`build_implement_flow_prompt`] this is not a cold start: it tells the
/// orchestrator to resume from its ledger until the run reaches the terminal state.
pub fn build_live_commander_prompt(brief_id: &str, resolution: &AttentionResolution) -> String {
    let zh_rule = crate::stage2_grill_runner::MANDATORY_ZH_CN_PROMPT_RULE;
    let guide_rule = acceptance_guide_rule(brief_id);
    let note = resolution.note.trim();
    let decision_line =
        if resolution.chosen_option_id.as_deref() == Some(CARD_OPTION_CUSTOM_DECISION) {
            format!(
                "Commander custom directive (card `{}`, instead of offered options): {note}",
                resolution.card_id
            )
        } else {
            let chosen = resolution.chosen_option_id.as_deref().unwrap_or("continue");
            let note_section = if note.is_empty() {
                String::new()
            } else {
                format!("\nCommander note: {note}")
            };
            format!(
            "Commander decision on your fallback pause card (card `{}`): `{chosen}`{note_section}",
            resolution.card_id
        )
        };
    format!(
        "{IMPLEMENT_FLOW_SKILL_COMMAND} \
         {zh_rule}\n\n\
         {decision_line}\n\n\
         Spec: `.scratch/{brief_id}/spec.md`\n\
         Ledger directory: `.pi/matt-implement/{brief_id}/`\n\n\
         {guide_rule}\n\n\
         Resume `/skill:pi-matt-implement-flow` from `.pi/matt-implement/{brief_id}/ledger.md` in this \
         session and complete all remaining work until the ledger reaches `state: complete` and \
         `final: ready`."
    )
}

fn is_ledger_complete(snapshot: &ImplementFlowLedgerSnapshot) -> bool {
    snapshot.state == ImplementFlowRunState::Complete
        && snapshot
            .final_review_status
            .as_deref()
            .is_some_and(|s| header_token(s).eq_ignore_ascii_case("ready"))
}

/// The machine fact inside a human-readable ledger header value.
///
/// The ledger's only writer (`pi-matt-implement-flow/scripts/ledger-core.js`) decorates header
/// facts with context a human reads — `state: complete（封账 2026-12-16 19:59:57）`,
/// `final: ready (d60fcea5)`, `outcome: unknown（旧记录未记录结果）` — so matching the whole
/// value reads a sealed run as `Running`. The token ends at the first character that cannot
/// belong to a fact or verdict: CJK text/punctuation, whitespace, parentheses. `_` and `-`
/// stay inside the token so the real verdicts `ready_with_fixes` / `not_ready` are not
/// truncated into `ready`.
fn header_token(val: &str) -> &str {
    val.trim_matches('`')
        .trim()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .find(|token| !token.is_empty())
        .unwrap_or("")
}

/// The shared completion criterion: the ledger is sealed ([`is_ledger_complete`]) **and** every
/// ticket row in the ledger table is `done`. A sealed ledger with unfinished ticket rows keeps
/// the run open (no completion, fallback card per `ADR-0021`); an empty ticket table is vacuously
/// done so minimal ledgers keep completing.
fn is_run_complete(snapshot: &ImplementFlowLedgerSnapshot) -> bool {
    is_ledger_complete(snapshot)
        && snapshot
            .tickets
            .iter()
            .all(|ticket| ticket.status.trim().eq_ignore_ascii_case("done"))
}

fn snapshots_equivalent(a: &ImplementFlowLedgerSnapshot, b: &ImplementFlowLedgerSnapshot) -> bool {
    a.brief_id == b.brief_id
        && a.state == b.state
        && a.integration_branch == b.integration_branch
        && a.final_review_status == b.final_review_status
        && a.tickets == b.tickets
        && a.active_summary == b.active_summary
        && a.notes_excerpt == b.notes_excerpt
        && a.acceptance_guide_excerpt == b.acceptance_guide_excerpt
}

/// Head-cap limit for `.scratch/<brief_id>/acceptance-guide.md` (`ADR-0023`).
pub const MAX_ACCEPTANCE_GUIDE_BYTES: usize = 16 * 1024;

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn head_cap_acceptance_guide(raw: &str, brief_id: &str) -> String {
    if raw.len() <= MAX_ACCEPTANCE_GUIDE_BYTES {
        return raw.to_string();
    }
    let notice = format!(
        "\n\n> [验收指南超出 16 KB 已截断，完整内容请查看 .scratch/{brief_id}/acceptance-guide.md]"
    );
    let budget = MAX_ACCEPTANCE_GUIDE_BYTES.saturating_sub(notice.len());
    let mut cut = floor_char_boundary(raw, budget);
    if let Some(nl) = raw[..cut].rfind('\n') {
        if nl > 0 {
            cut = nl;
        }
    }
    format!("{}{}", &raw[..cut], notice)
}

/// Reads `.scratch/<brief_id>/acceptance-guide.md` verbatim (no `Sanitizer` path scrubbing),
/// allowing `<worktree>/.scratch` to be an `ADR-0020` symlink to `<repo_root>/.scratch` while
/// rejecting symlink escapes on the guide file itself.
fn read_acceptance_guide_excerpt(flow_dir: &Path, brief_id: &str) -> String {
    if spec_materializer::validate_brief_id(brief_id).is_err() {
        return String::new();
    }
    let Some(worktree_root) = flow_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
    else {
        return String::new();
    };
    let scratch_dir = worktree_root.join(".scratch");
    let Ok(canonical_scratch) = fs::canonicalize(&scratch_dir) else {
        return String::new();
    };
    let guide_path = scratch_dir.join(brief_id).join("acceptance-guide.md");
    let Ok(meta) = fs::symlink_metadata(&guide_path) else {
        return String::new();
    };
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return String::new();
    }
    let Ok(canonical_guide) = fs::canonicalize(&guide_path) else {
        return String::new();
    };
    if !canonical_guide.starts_with(&canonical_scratch) {
        return String::new();
    }
    let Ok(raw) = fs::read_to_string(&canonical_guide) else {
        return String::new();
    };
    if raw.trim().is_empty() {
        return String::new();
    }
    head_cap_acceptance_guide(&raw, brief_id)
}

fn scrub_ledger_snapshot_preserving_guide(
    sanitizer: &Sanitizer,
    snapshot: &mut ImplementFlowLedgerSnapshot,
) -> Result<(), crate::sanitizer::SanitizerError> {
    let guide = std::mem::take(&mut snapshot.acceptance_guide_excerpt);
    let result = sanitizer.scrub_and_validate(snapshot);
    snapshot.acceptance_guide_excerpt = guide;
    result
}

fn scrub_ledger_updated_preserving_guide(
    sanitizer: &Sanitizer,
    event: &mut ImplementFlowLedgerUpdatedEvent,
) -> Result<(), crate::sanitizer::SanitizerError> {
    let guide = std::mem::take(&mut event.snapshot.acceptance_guide_excerpt);
    let result = sanitizer.scrub_and_validate(event);
    event.snapshot.acceptance_guide_excerpt = guide;
    result
}

fn scrub_implement_flow_completed_preserving_guide(
    sanitizer: &Sanitizer,
    event: &mut ImplementFlowCompletedEvent,
) -> Result<(), crate::sanitizer::SanitizerError> {
    let guide = std::mem::take(&mut event.snapshot.acceptance_guide_excerpt);
    let result = sanitizer.scrub_and_validate(event);
    event.snapshot.acceptance_guide_excerpt = guide;
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnsealLevel {
    /// Strip trailing `close` and `final` from `events.jsonl`, reset `state: running`,
    /// `final: none`, and remove `outcome:` in `ledger.md`.
    RequiresFinalReview,
    /// Strip only trailing `close` from `events.jsonl`, reset `state: running` and remove
    /// `outcome:` in `ledger.md`, preserving `final: ready (...)`.
    GuideOnly,
}

fn jsonl_event_type(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    value.get("type")?.as_str().map(ToString::to_string)
}

/// Locally unseals `.pi/matt-implement/<brief_id>/{events.jsonl,ledger.md}` before resuming a
/// sealed flow (`ADR-0023`), eliminating `0ms` immediate re-completion on the first tick.
fn unseal_flow_ledger(flow_dir: &Path, level: UnsealLevel) -> Result<(), ImplementFlowError> {
    let events_path = flow_dir.join("events.jsonl");
    if let Ok(raw) = fs::read_to_string(&events_path) {
        let mut lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.last().and_then(|l| jsonl_event_type(l)).as_deref() == Some("close") {
            lines.pop();
        }
        if level == UnsealLevel::RequiresFinalReview
            && lines.last().and_then(|l| jsonl_event_type(l)).as_deref() == Some("final")
        {
            lines.pop();
        }
        let rewritten = if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        };
        fs::write(&events_path, rewritten)
            .map_err(|err| ImplementFlowError::io(&events_path, err))?;
    }

    let ledger_path = flow_dir.join("ledger.md");
    if let Ok(raw) = fs::read_to_string(&ledger_path) {
        let mut out_lines: Vec<String> = Vec::new();
        let mut in_header = true;
        for line in raw.lines() {
            let trimmed = line.trim();
            if in_header && (trimmed.starts_with('|') || trimmed.starts_with("## ")) {
                in_header = false;
            }
            if in_header {
                if let Some((key, _value)) = parse_kv_line(trimmed) {
                    let key_lower = key.to_ascii_lowercase();
                    let prefix = if trimmed.starts_with("- ") {
                        "- "
                    } else if trimmed.starts_with("* ") {
                        "* "
                    } else {
                        ""
                    };
                    match key_lower.as_str() {
                        "state" => {
                            out_lines.push(format!("{prefix}state: running"));
                            continue;
                        }
                        "outcome" => {
                            continue;
                        }
                        "final" | "final_review" | "final_review_status"
                            if level == UnsealLevel::RequiresFinalReview =>
                        {
                            out_lines.push(format!("{prefix}final: none"));
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            out_lines.push(line.to_string());
        }
        let mut rewritten = out_lines.join("\n");
        if raw.ends_with('\n') && !rewritten.is_empty() {
            rewritten.push('\n');
        }
        fs::write(&ledger_path, rewritten)
            .map_err(|err| ImplementFlowError::io(&ledger_path, err))?;
    }
    Ok(())
}

/// Incrementally tails `.pi/matt-implement/<brief_id>/events.jsonl` from `offset`, returning the
/// latest human-readable activity summary if any new events were read.
pub fn tail_events_jsonl(events_path: &Path, offset: &mut u64) -> Option<String> {
    let mut file = File::open(events_path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= *offset {
        return None;
    }
    file.seek(SeekFrom::Start(*offset)).ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    *offset = len;

    let mut latest: Option<String> = None;
    for line in buf.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(summary) = format_event_line(&val) {
                latest = Some(summary);
            }
        }
    }
    latest
}

fn format_event_line(val: &Value) -> Option<String> {
    if let Some(msg) = val
        .get("summary")
        .or_else(|| val.get("message"))
        .and_then(Value::as_str)
    {
        let trimmed = msg.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let kind = val
        .get("event")
        .or_else(|| val.get("type"))
        .and_then(Value::as_str)?;
    let ticket = val.get("ticket_id").and_then(Value::as_str);
    let status = val.get("status").and_then(Value::as_str);
    match (ticket, status) {
        (Some(t), Some(s)) => Some(format!("{kind}: {t} ({s})")),
        (Some(t), None) => Some(format!("{kind}: {t}")),
        _ => Some(kind.to_string()),
    }
}

/// Reads and parses `.pi/matt-implement/<brief_id>/ledger.md` and `notes.md` into an
/// [`ImplementFlowLedgerSnapshot`].
pub fn read_ledger_snapshot(
    flow_dir: &Path,
    brief_id: &str,
    integration_branch: &str,
    active_summary: &str,
    sanitizer: &Sanitizer,
) -> Result<Option<ImplementFlowLedgerSnapshot>, ImplementFlowError> {
    let ledger_path = flow_dir.join("ledger.md");
    let ledger_raw = match fs::read_to_string(&ledger_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ImplementFlowError::io(&ledger_path, err)),
    };

    let notes_path = flow_dir.join("notes.md");
    let notes_excerpt = match fs::read_to_string(&notes_path) {
        Ok(content) => {
            let trimmed = content.trim();
            let tail = tail_of(trimmed, 40, 2048);
            sanitizer.scrub_str(&tail)
        }
        Err(_) => String::new(),
    };

    let mut state = ImplementFlowRunState::Running;
    let mut abandoned = false;
    let mut final_review_status: Option<String> = None;
    let mut parsed_branch = integration_branch.to_string();
    let mut tickets = Vec::new();
    let mut header_cols: Vec<String> = Vec::new();

    for line in ledger_raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }
        if let Some((key, value)) = parse_kv_line(trimmed) {
            let key_lower = key.to_ascii_lowercase();
            let val_clean = value.trim_matches('`').trim();
            match key_lower.as_str() {
                "state" => {
                    state = parse_run_state(header_token(val_clean));
                }
                "outcome" => {
                    // `outcome: completed` is the healthy seal; `abandoned` seals a run that
                    // was given up on. Anything else (e.g. `unknown（旧记录未记录结果）` from
                    // re-sealed pre-outcome records) must not disturb state / final.
                    abandoned = header_token(val_clean).eq_ignore_ascii_case("abandoned");
                }
                "final" | "final_review" | "final_review_status" => {
                    if !val_clean.is_empty() {
                        final_review_status = Some(val_clean.to_string());
                    }
                }
                "branch" | "integration_branch" if !val_clean.is_empty() => {
                    parsed_branch = val_clean.to_string();
                }
                _ => {}
            }
            continue;
        }

        if trimmed.starts_with('|') {
            let cells: Vec<String> = trimmed
                .trim_matches('|')
                .split('|')
                .map(|c| c.trim().trim_matches('`').to_string())
                .collect();
            if cells.is_empty() {
                continue;
            }
            // Separator row like `| :--- | :--- |`
            if cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '))
            {
                continue;
            }
            if header_cols.is_empty()
                && cells
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case("ticket") || c.eq_ignore_ascii_case("status"))
            {
                header_cols = cells.into_iter().map(|c| c.to_ascii_lowercase()).collect();
                continue;
            }
            if let Some(row) = parse_ticket_row(&header_cols, &cells, sanitizer) {
                tickets.push(row);
            }
        }
    }

    // `outcome: abandoned` seals the event stream (`state: complete`) but the work was given
    // up on, so the run must never read as delivered — it falls back to the not-complete path
    // (fallback card / resume decision), never Stage 4.
    if abandoned {
        state = ImplementFlowRunState::Running;
    }

    let acceptance_guide_excerpt = read_acceptance_guide_excerpt(flow_dir, brief_id);

    Ok(Some(ImplementFlowLedgerSnapshot {
        brief_id: brief_id.to_string(),
        state,
        integration_branch: parsed_branch,
        final_review_status,
        tickets,
        active_summary: sanitizer.scrub_str(active_summary),
        notes_excerpt,
        acceptance_guide_excerpt,
        acceptance_gate: None,
        updated_at_ms: now_unix_millis(),
    }))
}

fn parse_kv_line(line: &str) -> Option<(&str, &str)> {
    let stripped = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line);
    let (key, val) = stripped.split_once(':')?;
    let key = key.trim().trim_matches('*');
    if key.is_empty() || key.contains(' ') && !key.contains('_') {
        return None;
    }
    Some((key, val.trim()))
}

fn parse_run_state(val: &str) -> ImplementFlowRunState {
    match val.to_ascii_lowercase().as_str() {
        "complete" | "completed" => ImplementFlowRunState::Complete,
        "paused" | "blocked" | "waiting" => ImplementFlowRunState::Paused,
        "failed" | "aborted" | "error" => ImplementFlowRunState::Failed,
        _ => ImplementFlowRunState::Running,
    }
}

fn parse_ticket_row(
    headers: &[String],
    cells: &[String],
    sanitizer: &Sanitizer,
) -> Option<ImplementFlowTicketRow> {
    let find_col = |names: &[&str]| -> Option<String> {
        for name in names {
            if let Some(idx) = headers.iter().position(|h| h == name) {
                if let Some(val) = cells.get(idx) {
                    return Some(val.clone());
                }
            }
        }
        None
    };

    let ticket_id = find_col(&["ticket_id", "ticket", "id", "#"])
        .or_else(|| cells.first().cloned())
        .unwrap_or_default();
    if ticket_id.is_empty() {
        return None;
    }
    let title = find_col(&["title", "name", "slug"])
        .map(|s| sanitizer.scrub_str(&s))
        .unwrap_or_default();
    let status = find_col(&["status", "state"])
        .or_else(|| cells.get(1).cloned())
        .unwrap_or_else(|| "unknown".to_string());
    let wave = find_col(&["wave"]).and_then(|w| w.parse::<u32>().ok());
    let reviewer_verdict = find_col(&["reviewer", "reviewer_verdict", "verdict"])
        .filter(|s| !s.is_empty() && s != "-" && s != "—")
        .map(|s| sanitizer.scrub_str(&s));
    let note = find_col(&["note", "notes", "blocker"])
        .filter(|s| !s.is_empty() && s != "-" && s != "—")
        .map(|s| sanitizer.scrub_str(&s));

    Some(ImplementFlowTicketRow {
        ticket_id,
        title,
        status,
        wave,
        reviewer_verdict,
        note,
    })
}

// ---------------------------------------------------------------------------
// Pre-flight Git status inspection
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct GitStatusPartition {
    domain_docs: Vec<String>,
    unrelated: Vec<String>,
}

fn is_domain_doc_path(path: &str) -> bool {
    path == "GLOSSARY.md" || path.starts_with("docs/adr/")
}

fn is_ignored_panel_scratch(path: &str) -> bool {
    path == ".scratch" || path.starts_with(".scratch/") || path == ".pi" || path.starts_with(".pi/")
}

async fn inspect_git_status_in(
    git: &Git,
    dir: &Path,
) -> Result<GitStatusPartition, ImplementFlowError> {
    // Do NOT `.trim()` stdout: `git status --porcelain` uses a leading space in column 0
    // (e.g. ` M GLOSSARY.md`), and trimming stdout would shift every column on the first line.
    let args = ["status", "--porcelain", "--untracked-files=all"];
    let output = git.execute(dir, &args).await?;
    if !output.status.success() {
        return Err(git.error(dir, &args, &output));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(partition_porcelain_output(&text))
}

async fn current_checked_out_branch(
    git: &Git,
    repo_root: &Path,
) -> Result<Option<String>, ImplementFlowError> {
    let output = git
        .execute(repo_root, &["symbolic-ref", "-q", "--short", "HEAD"])
        .await?;
    if output.status.success() {
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!name.is_empty()).then_some(name))
    } else {
        Ok(None)
    }
}

struct SessionIpcGuard {
    ipc: Arc<RunningLocalIpc>,
    session_id: String,
}

impl Drop for SessionIpcGuard {
    fn drop(&mut self) {
        self.ipc.unregister_session_brief(&self.session_id);
        self.ipc.unregister_session_sanitizer(&self.session_id);
    }
}

fn sync_scratch_to_worktree(
    repo_root: &Path,
    integration_worktree: &Path,
    brief_id: &str,
) -> Result<(), ImplementFlowError> {
    let src = repo_root.join(".scratch").join(brief_id);
    if !src.is_dir() {
        return Ok(());
    }
    let dst = integration_worktree.join(".scratch").join(brief_id);
    if let (Ok(canon_src), Ok(canon_dst)) = (src.canonicalize(), dst.canonicalize()) {
        if canon_src == canon_dst {
            return Ok(());
        }
    }
    crate::worktree_mgr::copy_dir_skip_symlinks(&src, &dst)?;
    Ok(())
}

fn collect_recorded_worktree_paths(flow_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for file_name in ["events.jsonl", "ledger.md"] {
        let Ok(content) = fs::read_to_string(flow_dir.join(file_name)) else {
            continue;
        };
        for line in content.lines() {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
                for key in ["worktree", "worktree_path", "cwd", "path"] {
                    if let Some(raw) = map.get(key).and_then(Value::as_str) {
                        if raw.contains("pi-worktree-") {
                            paths.push(PathBuf::from(raw));
                        }
                    }
                }
            }
            for token in
                line.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '`' | ';'))
            {
                if token.contains("pi-worktree-")
                    && (token.starts_with('/') || token.starts_with("~/"))
                {
                    paths.push(PathBuf::from(token));
                }
            }
        }
    }
    paths
}

fn partition_porcelain_output(output: &str) -> GitStatusPartition {
    let mut part = GitStatusPartition::default();
    for line in output.lines() {
        if line.len() < 4 {
            continue;
        }
        let raw_path = line[3..].trim();
        let path = raw_path
            .rsplit(" -> ")
            .next()
            .unwrap_or(raw_path)
            .trim_matches('"');
        if path.is_empty() || is_ignored_panel_scratch(path) {
            continue;
        }
        if is_domain_doc_path(path) {
            part.domain_docs.push(path.to_string());
        } else {
            part.unrelated.push(path.to_string());
        }
    }
    part
}

// ---------------------------------------------------------------------------
// Git & diff helpers (shared with Stage 4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Git {
    repo_root: PathBuf,
    program: PathBuf,
}

impl Git {
    async fn execute(
        &self,
        dir: &Path,
        args: &[&str],
    ) -> Result<std::process::Output, ImplementFlowError> {
        let mut command = Command::new(&self.program);
        command
            .arg("-C")
            .arg(dir)
            .args(DAEMON_GIT_IDENTITY)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
            .output()
            .await
            .map_err(|source| ImplementFlowError::io(&self.program, source))
    }

    async fn run(&self, args: &[&str]) -> Result<String, ImplementFlowError> {
        self.run_in(&self.repo_root, args).await
    }

    async fn run_in(&self, dir: &Path, args: &[&str]) -> Result<String, ImplementFlowError> {
        let output = self.execute(dir, args).await?;
        if !output.status.success() {
            return Err(self.error(dir, args, &output));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn error(
        &self,
        dir: &Path,
        args: &[&str],
        output: &std::process::Output,
    ) -> ImplementFlowError {
        ImplementFlowError::Git {
            command: format!("git -C {} {}", dir.display(), args.join(" ")),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        }
    }
}

async fn is_ancestor(
    git: &Git,
    dir: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, ImplementFlowError> {
    let output = git
        .execute(dir, &["merge-base", "--is-ancestor", ancestor, descendant])
        .await?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git.error(
            dir,
            &["merge-base", "--is-ancestor", ancestor, descendant],
            &output,
        )),
    }
}

fn utf8_path(path: &Path) -> Result<&str, ImplementFlowError> {
    path.to_str().ok_or_else(|| {
        ImplementFlowError::InvalidRequest(format!("path `{}` is not valid UTF-8", path.display()))
    })
}

/// The whitelist of `docs/merge-conflict-policy.md`: the only paths the conflict-resolution
/// agent may auto-resolve, by union. Everything else is a Commander decision.
const CONFLICT_POLICY_WHITELIST: &[&str] = &[".gitignore", "GLOSSARY.md", "docs/STATUS.md"];

/// Whether a repo-relative conflicted path may be auto-resolved under
/// `docs/merge-conflict-policy.md`.
fn is_policy_whitelist_path(path: &str) -> bool {
    CONFLICT_POLICY_WHITELIST.contains(&path)
}

/// The conflicted paths of a `git merge-tree --write-tree --name-only` output (first line is the
/// partial tree, then the conflicted paths). Shared by the ticket-01 preflight and the ticket-03
/// conflict agent.
fn parse_merge_tree_files(preflight: &std::process::Output) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&preflight.stdout);
    let mut lines = stdout.lines();
    let _tree = lines.next();
    lines
        .take_while(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// A sanitized summary of a red acceptance run: every failing command with its exit code and the
/// tail of its output, so the Hub can show the Commander why no bundle was offered.
fn acceptance_failure_reason(report: &VerifyReport) -> String {
    let failures: Vec<String> = report
        .results
        .iter()
        .filter(|result| result.exit_code != 0)
        .map(|result| {
            format!(
                "`{}` exited {} in {}ms: {}",
                result.command, result.exit_code, result.duration_ms, result.log_tail
            )
        })
        .collect();
    if failures.is_empty() {
        "acceptance failed with no per-command detail".to_string()
    } else {
        format!("acceptance failed: {}", failures.join("; "))
    }
}

const ACCEPTANCE_REPAIR_FILE: &str = "acceptance-repair.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct AcceptanceRepairState {
    #[serde(default)]
    repair_attempt: u32,
    #[serde(default)]
    last_failed_head_sha: Option<String>,
    #[serde(default)]
    guide_nudge_attempted: bool,
    #[serde(default)]
    last_passed_head_sha: Option<String>,
}

enum AcceptanceGateStep {
    Completed {
        head_commit_sha: String,
        bundle: Option<Box<AcceptanceBundle>>,
    },
    Repair {
        repair_prompt: String,
        requires_new_commit: bool,
    },
}

fn load_acceptance_repair_state(flow_dir: &Path) -> AcceptanceRepairState {
    let path = flow_dir.join(ACCEPTANCE_REPAIR_FILE);
    let Ok(raw) = fs::read_to_string(path) else {
        return AcceptanceRepairState::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_acceptance_repair_state(
    flow_dir: &Path,
    state: &AcceptanceRepairState,
) -> std::io::Result<()> {
    fs::create_dir_all(flow_dir)?;
    let path = flow_dir.join(ACCEPTANCE_REPAIR_FILE);
    let encoded = serde_json::to_string_pretty(state)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    fs::write(path, encoded)
}

fn build_acceptance_repair_prompt(
    brief_id: &str,
    integration_branch: &str,
    report: &VerifyReport,
    repair_attempt: u32,
    max_repair_attempts: u32,
    sanitizer: &Sanitizer,
) -> String {
    let zh_rule = crate::stage2_grill_runner::MANDATORY_ZH_CN_PROMPT_RULE;
    let mut details = String::new();
    for result in report.results.iter().filter(|r| r.exit_code != 0) {
        details.push_str(&format!(
            "- 命令: `{}`\n  退出码: {}\n  输出摘要:\n```\n{}\n```\n",
            sanitizer.scrub_str(&result.command),
            result.exit_code,
            sanitizer.scrub_str(&result.log_tail),
        ));
    }
    if details.is_empty() {
        details.push_str("- 全局验收命令未通过（无详细输出）。\n");
    }

    let guide_rule = acceptance_guide_rule(brief_id);
    format!(
        "{zh_rule}\n\n\
         需求 `{brief_id}` 的集成工作区 `{integration_branch}` 在进入 Stage 4 签收前的全局验收检查未通过（第 {repair_attempt}/{max_repair_attempts} 次自动自修）。\n\
         账本已解封为 `state: running`（`final: none`）。\n\n\
         失败详情：\n{details}\n\
         {guide_rule}\n\n\
         请直接修复以上失败原因，在集成分支 `{integration_branch}` 上提交新的修复提交，重新运行全局验收检查与 final-reviewer 确认通过，更新 `.scratch/{brief_id}/acceptance-guide.md`，最后将 `.pi/matt-implement/{brief_id}/ledger.md` 重新封账为 `state: complete`（`final: ready`）。\n\
         注意：若遇到确实需要人类架构决策或外部权限的阻塞，请通过 `ask_human_decision` 提问；否则不要停下来询问确认，直接完成修复并提交。"
    )
}

fn build_acceptance_guide_nudge_prompt(brief_id: &str, integration_branch: &str) -> String {
    let zh_rule = crate::stage2_grill_runner::MANDATORY_ZH_CN_PROMPT_RULE;
    let guide_rule = acceptance_guide_rule(brief_id);
    format!(
        "{zh_rule}\n\n\
         需求 `{brief_id}`（集成分支 `{integration_branch}`）的代码实现与全局验收命令均已通过，\
         且终审结论 `final: ready` 已保留，唯独缺少 `.scratch/{brief_id}/acceptance-guide.md`。\n\
         账本已按 GuideOnly 级别解封为 `state: running`（保留 `final: ready`）。\n\n\
         {guide_rule}\n\n\
         本次**无需**修改业务代码或重跑 `final-reviewer`：只需写好 \
         `.scratch/{brief_id}/acceptance-guide.md`，然后执行 `ledger.js add close --outcome completed` \
         与 `ledger.js build` 将 `.pi/matt-implement/{brief_id}/ledger.md` 重新封账回 `state: complete`。"
    )
}

/// The deterministic `PANEL_SESSION_ID` for a brief's ticket-03 conflict-resolution agent, built
/// on the shared `panel-protocol` prefix the Hub keys its `DecisionReply` pass-through on.
fn conflict_resolution_session_id(brief_id: &str) -> String {
    format!("{CONFLICT_RESOLUTION_SESSION_PREFIX}{brief_id}")
}

/// The ticket-03 question card's option ids. They are Worker vocabulary (not routed
/// `CARD_OPTION_*`s): the Hub records the answer and echoes it back verbatim through
/// `DecisionReply`, where the worker's `continue_conflict_resolution` applies it.
pub const CONFLICT_OPTION_KEEP_INTEGRATION: &str = "keep_integration_side";
/// See [`CONFLICT_OPTION_KEEP_INTEGRATION`].
pub const CONFLICT_OPTION_KEEP_TARGET: &str = "keep_target_side";
/// See [`CONFLICT_OPTION_KEEP_INTEGRATION`].
pub const CONFLICT_OPTION_RESOLVE_MANUALLY: &str = "resolve_manually_and_retry";

/// Which side wins the non-whitelist conflict, per the Commander's answer on the question card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictSideDecision {
    /// Keep the integration branch's version (this brief's work).
    Integration,
    /// Adopt the target branch's version.
    Target,
}

impl ConflictSideDecision {
    /// The question-card option id that maps to this decision.
    pub fn from_option_id(option_id: Option<&str>) -> Option<Self> {
        match option_id {
            Some(CONFLICT_OPTION_KEEP_INTEGRATION) => Some(Self::Integration),
            Some(CONFLICT_OPTION_KEEP_TARGET) => Some(Self::Target),
            _ => None,
        }
    }

    /// Human-readable name used in failure diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Integration => "integration side",
            Self::Target => "target side",
        }
    }
}

/// The in-progress merge a conflict-resolution path started: the conflicted paths, or the merge
/// failure detail when the merge itself failed (never a conflict).
struct StartedConflictMerge {
    unmerged_paths: Vec<String>,
    failure_detail: String,
}

/// Both sides' provenance for the ticket-03 conflict prompt / question card (ticket req 2):
/// each side's commit subjects since the merge base, conflict-hunk summaries, and where both
/// sides' documents live.
struct ConflictProvenance {
    integration_commits: Vec<String>,
    target_commits: Vec<String>,
    hunk_summaries: Vec<String>,
    worktree_note: String,
}

/// Commit subjects each side carries since the merge base, bounded so a card stays readable.
async fn commit_subjects_since(
    git: &Git,
    base: &str,
    head: &str,
) -> Result<Vec<String>, ImplementFlowError> {
    let out = git
        .run(&[
            "log",
            "--format=%s",
            "--max-count=10",
            &format!("{base}..{head}"),
        ])
        .await?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Conflict-block summaries from the conflicted files of an in-progress merge: per file, up to
/// three blocks, each rendered as `<REPO_ROOT>/<path>:<line>: ours "..." | theirs "..."`,
/// bounded overall so a card stays readable.
fn conflict_hunk_summaries(worktree: &Path, unmerged: &[String]) -> Vec<String> {
    const MAX_BLOCKS_PER_FILE: usize = 3;
    const MAX_SUMMARIES: usize = 12;
    let mut summaries: Vec<String> = Vec::new();
    'files: for path in unmerged {
        let Ok(content) = std::fs::read_to_string(worktree.join(path)) else {
            // A binary or unreadable conflicted file: name it without a hunk summary.
            summaries.push(format!(
                "{REPO_ROOT_PLACEHOLDER}/{path}: (no textual hunk summary)"
            ));
            if summaries.len() >= MAX_SUMMARIES {
                break;
            }
            continue;
        };
        let mut in_block = false;
        let mut block_start = 0usize;
        let mut ours_first = String::new();
        let mut theirs_first = String::new();
        let mut ours_done = false;
        let mut blocks = 0usize;
        for (idx, line) in content.lines().enumerate() {
            if line.starts_with("<<<<<<<") {
                in_block = true;
                block_start = idx + 1;
                ours_first.clear();
                theirs_first.clear();
                ours_done = false;
                continue;
            }
            if !in_block {
                continue;
            }
            if line.starts_with("=======") {
                ours_done = true;
                continue;
            }
            if line.starts_with(">>>>>>>") {
                in_block = false;
                let ours = first_meaningful_line(&ours_first);
                let theirs = first_meaningful_line(&theirs_first);
                summaries.push(format!(
                    "{REPO_ROOT_PLACEHOLDER}/{path}:{block_start}: ours \"{ours}\" | theirs \"{theirs}\""
                ));
                blocks += 1;
                if blocks >= MAX_BLOCKS_PER_FILE || summaries.len() >= MAX_SUMMARIES {
                    continue 'files;
                }
                continue;
            }
            if !line.trim().is_empty() {
                if !ours_done && ours_first.is_empty() {
                    ours_first = line.trim().to_string();
                } else if ours_done && theirs_first.is_empty() {
                    theirs_first = line.trim().to_string();
                }
            }
        }
        if in_block {
            summaries.push(format!(
                "{REPO_ROOT_PLACEHOLDER}/{path}: unterminated conflict block"
            ));
        }
    }
    summaries
}

/// The first non-empty trimmed line of a conflict-block side, shortened for a card.
fn first_meaningful_line(raw: &str) -> String {
    const MAX: usize = 80;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "(empty)".to_string();
    }
    if trimmed.chars().count() > MAX {
        let cut: String = trimmed.chars().take(MAX).collect();
        format!("{cut}\u{2026}")
    } else {
        trimmed.to_string()
    }
}

/// The one-shot prompt for the conflict-resolution agent. It carries the policy (whitelist +
/// union rules, from `docs/merge-conflict-policy.md`), the conflict inventory with hunk
/// summaries, and both provenances (heads, commit subjects, and where both sides' documents
/// live), and ends at the resolution commit that completes the in-progress merge.
#[allow(clippy::too_many_arguments)]
fn build_conflict_resolution_prompt(
    brief_id: &str,
    integration_branch: &str,
    target_branch: &str,
    integration_head: &str,
    target_head: &str,
    conflicted_files: &[String],
    provenance: &ConflictProvenance,
    sanitizer: &Sanitizer,
) -> String {
    let scrub = |raw: String| sanitizer.scrub_str(&raw);
    let files: Vec<String> = conflicted_files
        .iter()
        .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
        .collect();
    let whitelist = CONFLICT_POLICY_WHITELIST
        .iter()
        .map(|path| format!("{REPO_ROOT_PLACEHOLDER}/{path}"))
        .collect::<Vec<_>>()
        .join(", ");
    let worktree_note = scrub(format!(
        "You are running inside the integration worktree for `{integration_branch}`; resolve the conflict there."
    ));
    let provenance_block = scrub(format!(
        "Provenance:\n\
         - Integration side `{integration_branch}` at {integration_head} (brief {brief_id}); its \
         commits since the merge base: {}\n\
         - Target side `{target_branch}` at {target_head}; its commits since the merge base: {}\n\
         - Both sides' documents: this brief's `.scratch/{brief_id}/spec.md`; both sides' \
         `GLOSSARY.md` and `docs/adr/`; the committing briefs' specs under `.scratch/*/spec.md`.\n\
         - Conflict hunks: {}",
        provenance.integration_commits.join("; "),
        provenance.target_commits.join("; "),
        provenance.hunk_summaries.join(" | "),
    ));
    format!(
        "You are resolving a Git merge conflict so a Stage 4 acceptance can be re-offered.\n\
         {worktree_note}\n\
         \n\
         {provenance_block}\n\
         \n\
         Conflicted files: {files}.\n\
         \n\
         Policy (`docs/merge-conflict-policy.md`, binding): only the whitelist documents \
         ({whitelist}) may be auto-resolved, and only by union:\n\
         - `.gitignore`: union both sides' entries; semantically duplicate entries appear once; \
         keep both sides' comment groups; never delete the other side's entries.\n\
         - `GLOSSARY.md`: union both sides' terms; for the same term keep the fuller/newer \
         definition; keep every term only one side has, filed in the semantically right section.\n\
         - `docs/STATUS.md`: union both sides' to-do and conclusion entries; append \
         phase/timeline records in chronological order; never delete the other side's entries.\n\
         - If even a whitelist file cannot be unioned (contradictory definitions, deletions, \
         renames, encoding problems), do NOT resolve it: stop and leave it unmerged.\n\
         - Files outside the whitelist are NEVER auto-resolved. If you find one, stop and leave \
         it unmerged.\n\
         \n\
         Steps:\n\
         1. Read each conflicted whitelist file and the conflict markers inside it.\n\
         2. Rewrite the file to the union of both sides per the rules above (no conflict \
         markers left).\n\
         3. `git add` only the files you resolved.\n\
         4. Run `git commit --no-edit` to conclude the in-progress merge. Do not amend, rebase, \
         or rewrite anything else.\n\
         5. Do NOT run acceptance commands; the Worker re-runs them on the new head.\n\
         \n\
         If you cannot complete the merge per the policy, stop without committing and say why.",
        files = files.join(", "),
    )
}

fn rust_module_path(path: &str) -> String {
    let segments = module_segments(path);
    if segments.is_empty() {
        return "crate".to_string();
    }
    if segments.len() >= 3 && segments[0] == "crates" && segments[2] == "src" {
        let crate_name = segments[1].replace('-', "_");
        let tail = &segments[3..];
        if tail.is_empty() {
            return crate_name;
        }
        return format!("{crate_name}::{}", tail.join("::"));
    }
    segments.join("::")
}

fn module_segments(path: &str) -> Vec<String> {
    let stem = path.strip_suffix(".rs").unwrap_or(path);
    let parts: Vec<&str> = stem.split('/').filter(|part| !part.is_empty()).collect();
    let modules = match parts.split_last() {
        Some((last, head)) if matches!(*last, "lib" | "mod" | "main") => head,
        _ => &parts[..],
    };
    modules.iter().map(|module| (*module).to_string()).collect()
}

fn contract_item_name(signature: &str) -> Option<String> {
    const KEYWORDS: [&str; 9] = [
        "fn", "struct", "enum", "trait", "union", "type", "const", "static", "mod",
    ];
    let mut tokens = signature
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty());
    while let Some(token) = tokens.next() {
        if !KEYWORDS.contains(&token) {
            continue;
        }
        loop {
            let name = tokens.next()?;
            if !KEYWORDS.contains(&name) {
                return (name != "self").then(|| name.to_string());
            }
        }
    }
    None
}

fn contract_signature(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let is_public = trimmed == "pub" || trimmed.starts_with("pub ") || trimmed.starts_with("pub(");
    if !is_public {
        return None;
    }
    Some(trimmed.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn tail_of(text: &str, max_lines: usize, max_bytes: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines.max(1));
    let mut tail = lines[start..].join("\n");
    if tail.len() > max_bytes {
        let mut cut = tail.len() - max_bytes;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail = tail[cut..].to_string();
    }
    tail
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use panel_protocol::{AttentionResolutionKind, TicketDAGDraft, TicketDraftItem};
    use tokio::sync::broadcast;

    use super::*;
    use crate::drivers::AgentDiagnostic;
    use crate::sanitizer::SanitizerConfig;

    #[derive(Default)]
    struct RecordingSink {
        events: StdMutex<Vec<WorkerEvent>>,
        next_seq: StdMutex<u64>,
    }

    impl RecordingSink {
        fn events(&self) -> Vec<WorkerEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl OutboundEventSink for RecordingSink {
        fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
            let mut seq = self.next_seq.lock().unwrap();
            *seq += 1;
            let env = WorkerEventEnvelope {
                seq_id: *seq,
                worker_id: "test-worker".to_string(),
                emitted_at_ms: now_unix_millis(),
                event: event.clone(),
            };
            self.events.lock().unwrap().push(event);
            Ok(env)
        }
    }

    type ScriptAction = Box<dyn FnOnce(&Path, &str) + Send>;

    struct ScriptedDriver {
        actions: StdMutex<VecDeque<ScriptAction>>,
        captured_prompts: Arc<StdMutex<Vec<String>>>,
        captured_cfgs: StdMutex<Vec<SpawnConfig>>,
    }

    impl ScriptedDriver {
        fn new(actions: Vec<ScriptAction>) -> Self {
            Self {
                actions: StdMutex::new(VecDeque::from(actions)),
                captured_prompts: Arc::new(StdMutex::new(Vec::new())),
                captured_cfgs: StdMutex::new(Vec::new()),
            }
        }

        fn prompts(&self) -> Vec<String> {
            self.captured_prompts.lock().unwrap().clone()
        }

        fn cfgs(&self) -> Vec<SpawnConfig> {
            self.captured_cfgs.lock().unwrap().clone()
        }
    }

    struct ScriptedSession {
        session_id: String,
        cwd: PathBuf,
        action: StdMutex<Option<ScriptAction>>,
        events: broadcast::Sender<AgentTelemetryEvent>,
        prompts: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait]
    impl AgentDriver for ScriptedDriver {
        async fn spawn(
            &self,
            cfg: SpawnConfig,
        ) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
            self.captured_cfgs.lock().unwrap().push(cfg.clone());
            let action = self.actions.lock().unwrap().pop_front();
            let (events, _) = broadcast::channel(64);
            Ok(Box::new(ScriptedSession {
                session_id: cfg.session_id,
                cwd: cfg.cwd,
                action: StdMutex::new(action),
                events,
                // Share the driver's capture so `driver.prompts()` sees every session's prompts.
                prompts: Arc::clone(&self.captured_prompts),
            }))
        }
    }

    #[async_trait]
    impl ManagedAgentSession for ScriptedSession {
        async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError> {
            self.prompts.lock().unwrap().push(message.to_string());
            let _ = self.events.send(AgentTelemetryEvent::SessionStarted {
                session_id: self.session_id.clone(),
            });
            if let Some(action) = self.action.lock().unwrap().take() {
                action(&self.cwd, &self.session_id);
            }
            let _ = self.events.send(AgentTelemetryEvent::TurnCompleted {
                session_id: self.session_id.clone(),
                tool_result_count: 1,
            });
            // Real pi sequence for one RPC round: `agent_end` closes the run, `agent_settled`
            // flushes it, and the driver synthesizes `ProcessExited` when stdout closes.
            let _ = self.events.send(AgentTelemetryEvent::SessionEnded {
                session_id: self.session_id.clone(),
                will_retry: false,
                last_assistant_message: None,
            });
            let _ = self.events.send(AgentTelemetryEvent::SessionSettled {
                session_id: self.session_id.clone(),
                aborted: false,
            });
            let _ = self.events.send(AgentTelemetryEvent::ProcessExited {
                session_id: self.session_id.clone(),
            });
            Ok(())
        }

        async fn inject_feedback(&mut self, _message: &str) -> Result<(), DriverError> {
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            let _ = self.events.send(AgentTelemetryEvent::SessionEnded {
                session_id: self.session_id.clone(),
                will_retry: false,
                last_assistant_message: None,
            });
            let _ = self.events.send(AgentTelemetryEvent::SessionSettled {
                session_id: self.session_id.clone(),
                aborted: true,
            });
            let _ = self.events.send(AgentTelemetryEvent::ProcessExited {
                session_id: self.session_id.clone(),
            });
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
            self.events.subscribe()
        }

        fn subscribe_diagnostics(&self) -> broadcast::Receiver<AgentDiagnostic> {
            let (_, rx) = broadcast::channel(1);
            rx
        }
    }

    fn init_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        std::fs::create_dir_all(dir).expect("mkdir");
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.join(".gitignore"), ".scratch/\n.pi/\n").expect("gitignore");
        std::fs::create_dir_all(dir.join("src")).expect("src");
        std::fs::write(dir.join("src/lib.rs"), "pub fn base() -> u32 { 1 }\n").expect("lib.rs");
        std::fs::write(dir.join("GLOSSARY.md"), "# Glossary\n").expect("glossary");
        run(&["add", "-A"]);
        run(&["commit", "-m", "initial"]);
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn sample_dag(brief_id: &str) -> TicketDAGDraft {
        TicketDAGDraft {
            brief_id: brief_id.to_string(),
            tickets: vec![TicketDraftItem {
                ticket_id: "01".to_string(),
                title: "Add widget".to_string(),
                objective: "Implement widget".to_string(),
                depends_on: vec![],
                owned_paths: vec!["src/lib.rs".to_string()],
                shared_readonly_paths: vec![],
                verify_cmds: vec!["true".to_string()],
                acceptance_criteria: vec!["widget works".to_string()],
            }],
        }
    }

    fn make_runner(
        dir: &Path,
        repo: &Path,
        driver: Arc<dyn AgentDriver>,
        sink: Arc<RecordingSink>,
    ) -> ImplementFlowRunner {
        let worktrees = WorktreeManager::with_worktrees_dir(repo, dir.join("worktrees"));
        let sanitizer = Sanitizer::new(SanitizerConfig::new(repo, dir.join("home")));
        ImplementFlowRunner::new(
            worktrees,
            driver,
            sink,
            sanitizer,
            AgentSpawnDefaults {
                ipc_url: "http://127.0.0.1:1".to_string(),
                ipc_token: "tok".to_string(),
                pi_binary_path: PathBuf::from("/bin/true"),
            },
        )
        .with_ledger_poll_interval(Duration::from_millis(20))
    }

    #[tokio::test]
    async fn stage3_sandbox_spec_allows_top_level_worktree_symlink_targets() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, Arc::clone(&driver) as _, sink);

        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-sandbox", "main", None)
            .await
            .expect("integration worktree");
        let shared = repo.join("runtime");
        std::fs::create_dir_all(shared.join("sdk")).expect("shared runtime");
        let link = wt.join("runtime");
        if !link.exists() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&shared, &link).expect("runtime symlink");
        }

        let spec = runner.sandbox_spec("proj-1", "brief-sandbox", &wt);
        let paths = spec.resolve_writable_paths().expect("writable paths");
        assert!(paths.contains(&std::fs::canonicalize(&shared).expect("canonical runtime")));
    }

    #[tokio::test]
    async fn restart_reconcile_completes_a_sealed_ledger_without_spawning_a_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        std::fs::create_dir_all(repo.join(".scratch/brief-restart")).expect("scratch");
        std::fs::write(
            repo.join(".scratch/brief-restart/spec.md"),
            "# Restart\n\n> **Status:** In Progress\n",
        )
        .expect("spec");

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));

        // Simulate the crash site: the integration worktree survives the reboot with a REAL
        // sealed ledger header (`ledger-core.js` output, ticket 01's lenient parsing target).
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-restart", "main", None)
            .await
            .expect("integration worktree");
        let flow_dir = wt.join(".pi").join("matt-implement").join("brief-restart");
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: complete（封账 2026-12-16 19:59:57）\noutcome: completed\nfinal: ready (d60fcea5)\n---\n\n| Ticket | Title | Status | Wave | Reviewer |\n| :--- | :--- | :--- | :--- | :--- |\n| 01 | Add widget | done | 1 | pass |\n",
        )
        .expect("sealed ledger.md");
        std::fs::create_dir_all(wt.join(".scratch/brief-restart")).expect("scratch");
        std::fs::write(
            wt.join(".scratch/brief-restart/acceptance-guide.md"),
            "## 模块：重启恢复\n- [ ] widget 存在 —— 执行 grep\n",
        )
        .expect("guide");

        // The restart reconcile scan finds the brief and reports it for the snapshot.
        assert_eq!(
            runner.sealed_ledger_briefs("proj-1"),
            vec!["brief-restart".to_string()]
        );

        // Completion happens with zero spawned sessions.
        let outcome = runner
            .complete_sealed_run(
                "proj-1",
                "brief-restart",
                "main",
                &["grep -q base src/lib.rs".to_string()],
            )
            .await
            .expect("restart reconcile")
            .expect("sealed ledger completes");
        assert!(outcome.bundle.is_some(), "first pass offers Stage 4");
        assert!(runner.stage4_offered("proj-1", "brief-restart"));
        assert!(driver.cfgs().is_empty(), "no session may be spawned");
        let events = sink.events();
        assert!(events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::ImplementFlowCompleted(_))));
        assert!(events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::AcceptanceBundleReady(_))));
        assert_eq!(
            outcome.snapshot.final_review_status.as_deref(),
            Some("ready (d60fcea5)"),
            "the real sealed header must parse leniently (ticket 01)"
        );
    }

    #[tokio::test]
    async fn repeated_restart_reconcile_never_produces_a_second_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-restart", "main", None)
            .await
            .expect("integration worktree");
        let flow_dir = wt.join(".pi").join("matt-implement").join("brief-restart");
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: complete\nfinal: ready\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
        )
        .expect("sealed ledger.md");
        std::fs::create_dir_all(wt.join(".scratch/brief-restart")).expect("scratch");
        std::fs::write(
            wt.join(".scratch/brief-restart/acceptance-guide.md"),
            "## 模块：幂等\n- [ ] 不重复发包\n",
        )
        .expect("guide");

        let request = ("proj-1", "brief-restart", "main");
        let first = runner
            .complete_sealed_run(request.0, request.1, request.2, &[])
            .await
            .expect("first pass")
            .expect("completes");
        assert!(first.bundle.is_some());

        // The same scenario triggering again (another reboot) must not re-offer Stage 4.
        let second = runner
            .complete_sealed_run(request.0, request.1, request.2, &[])
            .await
            .expect("second pass")
            .expect("still completes");
        assert!(second.bundle.is_none(), "stage4-offered gates the bundle");
        let bundles = sink
            .events()
            .iter()
            .filter(|ev| matches!(ev, WorkerEvent::AcceptanceBundleReady(_)))
            .count();
        assert_eq!(bundles, 1, "exactly one AcceptanceBundleReady may exist");
        assert!(driver.cfgs().is_empty());
    }

    fn ready_bundles(sink: &RecordingSink) -> Vec<AcceptanceBundle> {
        sink.events()
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::AcceptanceBundleReady(event) => Some(event.bundle.clone()),
                _ => None,
            })
            .collect()
    }

    /// Ticket 02: the durable `stage4-offered` marker records the offered head — the same head
    /// never re-offers, a changed head re-offers once and updates the marker.
    #[tokio::test]
    async fn stage4_accept_same_head_is_idempotent_and_a_new_head_reoffers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-flow", "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/lib.rs"), "pub fn base() -> u32 { 2 }\n").expect("edit");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "land"]);
        let head1 = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-flow/integration"],
        );

        let request = Stage4Request {
            project_id: "proj-1".to_string(),
            brief_id: "brief-flow".to_string(),
            target_branch: "main".to_string(),
            global_acceptance_cmds: vec!["true".to_string()],
        };

        let first = runner
            .stage4_accept(request.clone())
            .await
            .expect("first offer")
            .expect("the first offer emits a bundle");
        assert_eq!(first.bundle.head_commit_sha, head1);
        assert_eq!(ready_bundles(&sink).len(), 1);
        assert_eq!(
            runner
                .stage4_offered_head("proj-1", "brief-flow")
                .as_deref(),
            Some(head1.as_str()),
            "the marker records the offered head"
        );

        // The same head a second time: existing idempotence, no second bundle.
        let second = runner.stage4_accept(request.clone()).await.expect("replay");
        assert!(second.is_none(), "the same head never re-offers");
        assert_eq!(ready_bundles(&sink).len(), 1);

        // The head moves (rework/reconcile landed new commits): re-offer once, marker updates,
        // and the bundle names the superseded head plus what changed between the two heads.
        std::fs::create_dir_all(wt.join("docs")).expect("docs dir");
        std::fs::write(wt.join("docs/NOTE.md"), "# note\n").expect("doc");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "docs"]);
        let head2 = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-flow/integration"],
        );
        assert_ne!(head1, head2);

        let third = runner
            .stage4_accept(request)
            .await
            .expect("re-offer")
            .expect("a changed head re-offers");
        assert_eq!(third.bundle.head_commit_sha, head2);
        assert_eq!(
            third.bundle.previous_head_commit_sha.as_deref(),
            Some(head1.as_str()),
            "the re-offered bundle names the superseded head"
        );
        assert!(third
            .bundle
            .head_change_files
            .iter()
            .any(|file| file.path.ends_with("docs/NOTE.md")));
        assert_eq!(ready_bundles(&sink).len(), 2);
        assert_eq!(
            runner
                .stage4_offered_head("proj-1", "brief-flow")
                .as_deref(),
            Some(head2.as_str()),
            "the marker records the new head"
        );
    }

    /// Ticket 02: `ReconcileIntegration` merges the current `target_branch` into the integration
    /// branch, re-runs acceptance, and re-offers the bundle because the head changed.
    #[tokio::test]
    async fn reconcile_integration_merges_target_and_reoffers_the_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-rec", "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/feature.rs"), "pub fn feature() -> u32 { 1 }\n")
            .expect("feature");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief work"]);
        let offered_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-rec/integration"],
        );
        runner
            .record_stage4_offer("proj-1", "brief-rec", &offered_head)
            .expect("record offer");

        // `main` moved on after the offer.
        std::fs::write(repo.join("src/growth.rs"), "pub fn grown() -> u32 { 1 }\n")
            .expect("growth");
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-m", "target moves"]);

        let outcome = runner
            .reconcile_integration(ReconcileIntegrationCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-rec".to_string(),
                integration_branch: "panel/brief-rec/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
                expected_previous_head: None,
            })
            .await
            .expect("reconcile");
        assert!(outcome.merged, "the target merge advanced the branch");
        let new_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-rec/integration"],
        );
        assert_ne!(new_head, offered_head);
        let bundle = outcome.bundle.expect("the new head re-offers");
        assert_eq!(bundle.head_commit_sha, new_head);
        assert_eq!(
            bundle.previous_head_commit_sha.as_deref(),
            Some(offered_head.as_str())
        );
        assert!(bundle
            .head_change_files
            .iter()
            .any(|file| file.path.ends_with("src/growth.rs")));
        assert_eq!(
            runner.stage4_offered_head("proj-1", "brief-rec").as_deref(),
            Some(new_head.as_str()),
            "the marker records the reconciled head"
        );
        assert_eq!(ready_bundles(&sink).len(), 1);
    }

    /// Ticket 02: a reconcile conflict never forces the merge onto disk — the branch stays where
    /// it was, the marker keeps the old head, and the conflict is reported to the Hub.
    #[tokio::test]
    async fn reconcile_integration_reports_conflicts_without_forcing_the_merge() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-conflict", "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/lib.rs"), "pub fn base() -> u32 { 42 }\n").expect("edit");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief work"]);
        let offered_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-conflict/integration"],
        );
        runner
            .record_stage4_offer("proj-1", "brief-conflict", &offered_head)
            .expect("record offer");

        // `main` edits the same line the integration branch edited: a real conflict.
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> u32 { 7 }\n").expect("edit");
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-m", "target moves"]);

        let error = runner
            .reconcile_integration(ReconcileIntegrationCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-conflict".to_string(),
                integration_branch: "panel/brief-conflict/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
                expected_previous_head: None,
            })
            .await
            .expect_err("a conflict is an error");
        assert!(
            error.already_emitted_finalize_failed(),
            "the conflict is reported to the Hub: {error}"
        );
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceFinalizeFailed(_))),
            "the conflict reaches the Hub as a Stage 4 failure event"
        );
        assert_eq!(
            git_out(
                &repo,
                &["rev-parse", "refs/heads/panel/brief-conflict/integration"]
            ),
            offered_head,
            "the conflicted merge left the branch untouched"
        );
        assert_eq!(
            runner
                .stage4_offered_head("proj-1", "brief-conflict")
                .as_deref(),
            Some(offered_head.as_str()),
            "the marker keeps the old head"
        );
        assert!(ready_bundles(&sink).is_empty(), "no bundle is re-offered");
    }

    /// Ticket 03: a conflicted whitelist document (`.gitignore`, `GLOSSARY.md`,
    /// `docs/STATUS.md`) is unioned by the conflict-resolution agent inside the integration
    /// worktree; the merge is completed, acceptance is re-run on the new head, and the bundle is
    /// re-offered for the re-sign-off card.
    #[tokio::test]
    async fn conflict_agent_resolves_a_whitelist_document_and_reoffers_the_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![Box::new(|cwd: &Path, _| {
            // The agent: union both sides' GLOSSARY entries and conclude the merge.
            std::fs::write(
                cwd.join("GLOSSARY.md"),
                "# Glossary\n\n- integration term\n- target term\n",
            )
            .expect("union glossary");
            git_out(cwd, &["add", "GLOSSARY.md"]);
            git_out(cwd, &["commit", "--no-edit"]);
        })]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let (offered_head, _wt) = stage4_conflict_setup(&runner, &repo, "brief-agent").await;

        let outcome = runner
            .resolve_conflict_with_agent(ResolveConflictWithAgentCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-agent".to_string(),
                integration_branch: "panel/brief-agent/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
            })
            .await
            .expect("the whitelist conflict is resolved");
        assert!(outcome.merged, "the agent's resolution commit landed");
        let resolved_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-agent/integration"],
        );
        assert_eq!(outcome.integration_head_sha, resolved_head);
        let bundle = outcome.bundle.expect("the resolved head re-offers");
        assert_eq!(bundle.head_commit_sha, resolved_head);
        assert_eq!(
            bundle.previous_head_commit_sha.as_deref(),
            Some(offered_head.as_str()),
            "the re-offered bundle names the superseded (conflicted) head"
        );
        assert_eq!(ready_bundles(&sink).len(), 1);
        assert_eq!(
            runner
                .stage4_offered_head("proj-1", "brief-agent")
                .as_deref(),
            Some(resolved_head.as_str())
        );
        // The prompt carried the policy and both provenances.
        let prompts = driver.prompts();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("docs/merge-conflict-policy.md"));
        assert!(prompts[0].contains("GLOSSARY.md"));
    }

    /// Ticket 03: a conflicted file outside the whitelist is never auto-resolved — the agent
    /// does not even run; a Commander question card carries both provenances and trade-off
    /// options, the conflict is reported so the Stage 4 card stays actionable, and the branch
    /// (and marker) stay untouched.
    #[tokio::test]
    async fn conflict_agent_opens_a_question_card_for_code_conflicts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let (offered_head_before_code, wt) =
            stage4_conflict_setup(&runner, &repo, "brief-code").await;
        let _ = offered_head_before_code;
        // Both sides edit `src/lib.rs`: a code conflict outside the whitelist.
        std::fs::write(wt.join("src/lib.rs"), "pub fn base() -> u32 { 2 }\n")
            .expect("integration edit");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "integration code change"]);
        let offered_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-code/integration"],
        );
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> u32 { 7 }\n")
            .expect("target edit");
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-m", "target code change"]);

        let error = runner
            .resolve_conflict_with_agent(ResolveConflictWithAgentCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-code".to_string(),
                integration_branch: "panel/brief-code/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
            })
            .await
            .expect_err("a code conflict blocks the agent");
        assert!(
            matches!(error, ImplementFlowError::ConflictResolutionBlocked { .. }),
            "unexpected error: {error}"
        );
        assert!(
            driver.prompts().is_empty(),
            "the agent never runs for code conflicts"
        );
        let events = sink.events();
        let questions: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::HumanDecisionRequested(question) => Some(question.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            questions.len(),
            1,
            "one Stage3BlockedQuestion ask is emitted"
        );
        assert_eq!(
            questions[0].options.len(),
            3,
            "the ask offers 2-3 trade-offs"
        );
        assert!(questions[0].context.contains("Integration side"));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceFinalizeFailed(_))),
            "the conflict is reported so the Stage 4 card stays actionable"
        );
        assert!(ready_bundles(&sink).is_empty(), "no bundle is offered");
        assert_eq!(
            git_out(
                &repo,
                &["rev-parse", "refs/heads/panel/brief-code/integration"]
            ),
            offered_head,
            "nothing was resolved on the branch"
        );
    }

    /// Ticket 03: an agent that gives up (no resolution commit) is reported honestly — the merge
    /// is aborted, the branch stays at its head, and no bundle is offered.
    #[tokio::test]
    async fn a_conflict_agent_that_gives_up_is_reported_honestly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        // The scripted session does nothing: the agent "gave up".
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver, Arc::clone(&sink));
        let (offered_head, wt) = stage4_conflict_setup(&runner, &repo, "brief-giveup").await;

        let error = runner
            .resolve_conflict_with_agent(ResolveConflictWithAgentCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-giveup".to_string(),
                integration_branch: "panel/brief-giveup/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
            })
            .await
            .expect_err("an agent without a resolution is a failure");
        assert!(matches!(
            error,
            ImplementFlowError::ConflictResolutionAgentFailed { .. }
        ));
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceFinalizeFailed(_))),
            "the failure is reported to the Hub"
        );
        assert_eq!(
            git_out(
                &repo,
                &["rev-parse", "refs/heads/panel/brief-giveup/integration"]
            ),
            offered_head,
            "the aborted merge left the branch untouched"
        );
        assert!(
            !wt.join("GLOSSARY.md").exists()
                || !std::fs::read_to_string(wt.join("GLOSSARY.md"))
                    .expect("read")
                    .contains("<<<<<<<"),
            "no conflict markers are left in the worktree"
        );
        assert!(ready_bundles(&sink).is_empty(), "no bundle is offered");
    }

    /// Ticket 03, requirement 4: a resolution that changes the integration tree must pass the
    /// re-run `global_acceptance_cmds` before any bundle is offered — red offers nothing and
    /// reports the failure.
    #[tokio::test]
    async fn a_red_acceptance_after_conflict_resolution_offers_no_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![Box::new(|cwd: &Path, _| {
            std::fs::write(
                cwd.join("GLOSSARY.md"),
                "# Glossary\n\n- integration term\n- target term\n",
            )
            .expect("union glossary");
            git_out(cwd, &["add", "GLOSSARY.md"]);
            git_out(cwd, &["commit", "--no-edit"]);
        })]));
        let runner = make_runner(tmp.path(), &repo, driver, Arc::clone(&sink));
        let (offered_head, _wt) = stage4_conflict_setup(&runner, &repo, "brief-red").await;

        let error = runner
            .resolve_conflict_with_agent(ResolveConflictWithAgentCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-red".to_string(),
                integration_branch: "panel/brief-red/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["false".to_string()],
            })
            .await
            .expect_err("a red acceptance is an error");
        assert!(matches!(
            error,
            ImplementFlowError::Stage4AcceptanceFailed { .. }
        ));
        assert!(
            ready_bundles(&sink).is_empty(),
            "a red verdict never offers a bundle"
        );
        assert_eq!(
            runner.stage4_offered_head("proj-1", "brief-red").as_deref(),
            Some(offered_head.as_str()),
            "the marker keeps the old head"
        );
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceFinalizeFailed(_))),
            "the acceptance failure is reported so the conflict card stays actionable"
        );
    }

    /// Ticket 03, option (b): a `conflict_resolved_retry` reconcile names the signed-off head. A
    /// head that moved past it (manual resolution commit) re-runs acceptance and re-offers.
    #[tokio::test]
    async fn conflict_resolved_retry_reconciles_after_a_manual_resolution() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver, Arc::clone(&sink));
        let (offered_head, wt) = stage4_conflict_setup(&runner, &repo, "brief-manual").await;

        // The Commander resolves by hand: run the conflicting merge in the worktree, union the
        // glossary, and conclude the merge commit.
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["merge", "--no-edit", "main"])
            .output()
            .expect("conflicting merge attempt");
        std::fs::write(
            wt.join("GLOSSARY.md"),
            "# Glossary\n\n- integration term\n- target term\n",
        )
        .expect("union glossary");
        git_out(&wt, &["add", "GLOSSARY.md"]);
        git_out(&wt, &["commit", "--no-edit"]);
        let manual_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-manual/integration"],
        );
        assert_ne!(manual_head, offered_head);

        let outcome = runner
            .reconcile_integration(ReconcileIntegrationCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-manual".to_string(),
                integration_branch: "panel/brief-manual/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
                expected_previous_head: Some(offered_head.clone()),
            })
            .await
            .expect("the manual resolution re-offers");
        assert!(!outcome.merged, "the target was already merged in by hand");
        let bundle = outcome.bundle.expect("the manual head re-offers");
        assert_eq!(bundle.head_commit_sha, manual_head);
        assert_eq!(ready_bundles(&sink).len(), 1);
    }

    /// Ticket 03 (review round 1, P1): the Commander's `keep_integration_side` answer on the
    /// code-conflict question card reaches `continue_conflict_resolution`, which applies the
    /// chosen side, concludes the merge, re-runs acceptance, and re-offers the bundle — the
    /// question card has a real continuation path.
    #[tokio::test]
    async fn conflict_answer_keep_integration_side_resolves_and_reoffers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&sink),
        );
        let (_offered_head, _wt) =
            stage4_code_conflict_setup(&runner, &repo, "brief-keep-ours").await;

        let outcome = runner
            .continue_conflict_resolution(
                "proj-1",
                "brief-keep-ours",
                "main",
                &["true".to_string()],
                ConflictSideDecision::Integration,
            )
            .await
            .expect("the chosen side resolves the conflict");
        assert!(outcome.merged);
        let bundle = outcome.bundle.expect("the resolved head re-offers");
        let resolved_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-keep-ours/integration"],
        );
        assert_eq!(bundle.head_commit_sha, resolved_head);
        assert_eq!(ready_bundles(&sink).len(), 1);
        // The integration side won: `src/lib.rs` keeps this brief's version.
        let wt = runner
            .worktrees
            .integration_worktree_path("proj-1", "brief-keep-ours")
            .expect("worktree path");
        assert_eq!(
            std::fs::read_to_string(wt.join("src/lib.rs")).expect("lib.rs"),
            "pub fn base() -> u32 { 2 }\n"
        );
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceFinalizeFailed(_))),
            "no failure is reported on the happy path"
        );
    }

    /// The mirror choice: `keep_target_side` adopts the target side's version.
    #[tokio::test]
    async fn conflict_answer_keep_target_side_adopts_the_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&sink),
        );
        let (_offered_head, _wt) =
            stage4_code_conflict_setup(&runner, &repo, "brief-keep-theirs").await;

        let outcome = runner
            .continue_conflict_resolution(
                "proj-1",
                "brief-keep-theirs",
                "main",
                &["true".to_string()],
                ConflictSideDecision::Target,
            )
            .await
            .expect("the chosen side resolves the conflict");
        assert!(outcome.bundle.is_some());
        let wt = runner
            .worktrees
            .integration_worktree_path("proj-1", "brief-keep-theirs")
            .expect("worktree path");
        assert_eq!(
            std::fs::read_to_string(wt.join("src/lib.rs")).expect("lib.rs"),
            "pub fn base() -> u32 { 7 }\n"
        );
    }

    /// Ticket 03 review round 1 (#3): the plain ticket-02 reconcile keeps `stage4_accept`'s
    /// original semantics — a red acceptance still offers the bundle with its report attached
    /// (a restart reconcile is not a conflict resolution).
    #[tokio::test]
    async fn plain_reconcile_with_red_acceptance_still_offers_the_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&sink),
        );
        let (offered_head, _wt) = stage4_up_to_date_setup(&runner, &repo, "brief-red-t02").await;
        // `main` advances cleanly so the reconcile has something to merge.
        std::fs::write(repo.join("src/growth.rs"), "pub fn grown() -> u32 { 1 }\n")
            .expect("growth");
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-m", "target moves"]);

        let outcome = runner
            .reconcile_integration(ReconcileIntegrationCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-red-t02".to_string(),
                integration_branch: "panel/brief-red-t02/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["false".to_string()],
                expected_previous_head: None,
            })
            .await
            .expect("the ticket-02 reconcile offers the bundle even when acceptance is red");
        let bundle = outcome.bundle.expect("the re-offer still happens");
        assert!(!bundle.global_verify_report.passed, "the report is red");
        assert_ne!(bundle.head_commit_sha, offered_head);
        assert_eq!(ready_bundles(&sink).len(), 1);
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceFinalizeFailed(_))),
            "no failure event: offering a red report is the documented ticket-02 semantics"
        );
    }

    /// The conflict-resolution dispatch keeps the gate: a `conflict_resolved_retry` reconcile
    /// (signed-off head named) with a red acceptance offers no bundle and reports the failure.
    #[tokio::test]
    async fn conflict_resolved_retry_with_red_acceptance_offers_no_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&sink),
        );
        let (offered_head, wt) = stage4_conflict_setup(&runner, &repo, "brief-red-manual").await;
        // Manual resolution: complete the merge by hand.
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["merge", "--no-edit", "main"])
            .output()
            .expect("conflicting merge attempt");
        std::fs::write(
            wt.join("GLOSSARY.md"),
            "# Glossary\n\n- integration term\n- target term\n",
        )
        .expect("union glossary");
        git_out(&wt, &["add", "GLOSSARY.md"]);
        git_out(&wt, &["commit", "--no-edit"]);

        let error = runner
            .reconcile_integration(ReconcileIntegrationCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-red-manual".to_string(),
                integration_branch: "panel/brief-red-manual/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["false".to_string()],
                expected_previous_head: Some(offered_head),
            })
            .await
            .expect_err("a red acceptance gates the conflict-resolution re-offer");
        assert!(matches!(
            error,
            ImplementFlowError::Stage4AcceptanceFailed { .. }
        ));
        assert!(ready_bundles(&sink).is_empty());
    }

    /// Ticket 03 review round 1 (#2): the blocked path's question card carries the conflict hunk
    /// summary, both sides' commit provenance, and per-option trade-offs.
    #[tokio::test]
    async fn conflict_question_card_carries_hunks_provenance_and_tradeoffs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&sink),
        );
        let (_offered_head, _wt) = stage4_code_conflict_setup(&runner, &repo, "brief-q").await;

        let error = runner
            .resolve_conflict_with_agent(ResolveConflictWithAgentCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-q".to_string(),
                integration_branch: "panel/brief-q/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
            })
            .await
            .expect_err("a code conflict blocks the agent");
        assert!(matches!(
            error,
            ImplementFlowError::ConflictResolutionBlocked { .. }
        ));
        let questions: Vec<_> = sink
            .events()
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::HumanDecisionRequested(question) => Some(question.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(questions.len(), 1);
        let question = &questions[0];
        // Both sides' commit subjects (provenance).
        assert!(question.context.contains("integration code change"));
        assert!(question.context.contains("target code change"));
        // Conflict hunk summary.
        assert!(
            question.context.contains("ours") && question.context.contains("theirs"),
            "the context carries the conflict hunk summary: {}",
            question.context
        );
        // Per-option trade-offs in the question text.
        assert!(question.question.contains("`keep_integration_side`:"));
        assert!(question.question.contains("`keep_target_side`:"));
        assert!(question.question.contains("`resolve_manually_and_retry`:"));
        assert!(question.question.contains("risk:"));
    }

    /// Ticket 03 review round 1 (#2): the agent prompt carries the hunk summaries, both sides'
    /// commit provenance, and the both-sides document pointers.
    #[tokio::test]
    async fn conflict_agent_prompt_carries_hunks_provenance_and_docs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![Box::new(|cwd: &Path, _| {
            std::fs::write(
                cwd.join("GLOSSARY.md"),
                "# Glossary\n\n- integration term\n- target term\n",
            )
            .expect("union glossary");
            git_out(cwd, &["add", "GLOSSARY.md"]);
            git_out(cwd, &["commit", "--no-edit"]);
        })]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let (_offered_head, _wt) = stage4_conflict_setup(&runner, &repo, "brief-prompt").await;

        runner
            .resolve_conflict_with_agent(ResolveConflictWithAgentCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-prompt".to_string(),
                integration_branch: "panel/brief-prompt/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
            })
            .await
            .expect("the whitelist conflict is resolved");
        let prompts = driver.prompts();
        assert_eq!(prompts.len(), 1);
        let prompt = &prompts[0];
        assert!(prompt.contains("Provenance"));
        assert!(
            prompt.contains("brief glossary"),
            "integration commit subject"
        );
        assert!(prompt.contains("target glossary"), "target commit subject");
        assert!(
            prompt.contains("ours") && prompt.contains("theirs"),
            "the prompt carries the conflict hunk summary"
        );
        assert!(
            prompt.contains(".scratch/brief-prompt/spec.md")
                && prompt.contains("GLOSSARY.md")
                && prompt.contains("docs/adr"),
            "the prompt points at both sides' documents"
        );
    }

    /// Shared ticket-03 setup variant: both sides edit `src/lib.rs`, so the conflict is fully
    /// outside the documentation whitelist. Returns the offered head and the worktree path.
    async fn stage4_code_conflict_setup(
        runner: &ImplementFlowRunner,
        repo: &Path,
        brief_id: &str,
    ) -> (String, PathBuf) {
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", brief_id, "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/lib.rs"), "pub fn base() -> u32 { 2 }\n").expect("edit");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "integration code change"]);
        let offered_head = git_out(
            repo,
            &[
                "rev-parse",
                &format!("refs/heads/panel/{brief_id}/integration"),
            ],
        );
        runner
            .record_stage4_offer("proj-1", brief_id, &offered_head)
            .expect("record offer");
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> u32 { 7 }\n").expect("edit");
        git_out(repo, &["add", "-A"]);
        git_out(repo, &["commit", "-m", "target code change"]);
        (offered_head, wt)
    }

    /// Ticket 03, option (b): clicking `conflict_resolved_retry` without resolving anything
    /// leaves the integration head at the signed-off SHA — the Worker reports a failure instead
    /// of silently offering nothing.
    #[tokio::test]
    async fn conflict_resolved_retry_without_a_resolution_reports_a_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver, Arc::clone(&sink));
        let (offered_head, _wt) = stage4_conflict_setup(&runner, &repo, "brief-noop").await;

        // No manual resolution: the reconcile merge itself conflicts; the Worker must report the
        // conflict (never a bundle) with the branch untouched.
        let error = runner
            .reconcile_integration(ReconcileIntegrationCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-noop".to_string(),
                integration_branch: "panel/brief-noop/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
                expected_previous_head: Some(offered_head.clone()),
            })
            .await
            .expect_err("the unresolved conflict is a failure");
        assert!(matches!(
            error,
            ImplementFlowError::ReconcileMergeConflict { .. }
        ));
        assert!(ready_bundles(&sink).is_empty(), "no bundle is offered");
        assert_eq!(
            git_out(
                &repo,
                &["rev-parse", "refs/heads/panel/brief-noop/integration"]
            ),
            offered_head,
        );

        // Shape 2: the target is already an ancestor (nothing to merge) and the head has not
        // moved past the signed-off SHA → the head-unchanged check fires instead of a silent
        // no-op.
        let runner2_sink = Arc::new(RecordingSink::default());
        let runner2 = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&runner2_sink),
        );
        let (uptodate_head, _wt2) =
            stage4_up_to_date_setup(&runner2, &repo, "brief-uptodate").await;
        let error = runner2
            .reconcile_integration(ReconcileIntegrationCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-uptodate".to_string(),
                integration_branch: "panel/brief-uptodate/integration".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
                expected_previous_head: Some(uptodate_head.clone()),
            })
            .await
            .expect_err("an unchanged head is a failure, not a silent no-op");
        assert!(matches!(
            error,
            ImplementFlowError::ReconcileHeadUnchanged { .. }
        ));
        assert!(
            runner2_sink
                .events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceFinalizeFailed(_))),
            "the failure is reported so the conflict card stays actionable"
        );
    }

    /// Setup variant for the head-unchanged check: the integration branch is a descendant of
    /// `main` (nothing to merge), with the offer marker at the current head.
    async fn stage4_up_to_date_setup(
        runner: &ImplementFlowRunner,
        repo: &Path,
        brief_id: &str,
    ) -> (String, PathBuf) {
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", brief_id, "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/feature.rs"), "pub fn feature() -> u32 { 1 }\n")
            .expect("feature");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief work"]);
        let head = git_out(
            repo,
            &[
                "rev-parse",
                &format!("refs/heads/panel/{brief_id}/integration"),
            ],
        );
        runner
            .record_stage4_offer("proj-1", brief_id, &head)
            .expect("record offer");
        (head, wt)
    }

    /// Shared ticket-03 setup: an integration branch with an offered head whose `GLOSSARY.md`
    /// edit conflicts with a later `main` edit. Returns the offered head and the worktree path.
    async fn stage4_conflict_setup(
        runner: &ImplementFlowRunner,
        repo: &Path,
        brief_id: &str,
    ) -> (String, PathBuf) {
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", brief_id, "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("GLOSSARY.md"), "# Glossary\n\n- integration term\n")
            .expect("integration glossary");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief glossary"]);
        let offered_head = git_out(
            repo,
            &[
                "rev-parse",
                &format!("refs/heads/panel/{brief_id}/integration"),
            ],
        );
        runner
            .record_stage4_offer("proj-1", brief_id, &offered_head)
            .expect("record offer");

        // `main` edits the same glossary line: a real whitelist conflict.
        std::fs::write(repo.join("GLOSSARY.md"), "# Glossary\n\n- target term\n")
            .expect("target glossary");
        git_out(repo, &["add", "-A"]);
        git_out(repo, &["commit", "-m", "target glossary"]);
        (offered_head, wt)
    }

    /// Ticket 01: before a bundle is generated, an advanced but cleanly-mergeable
    /// `target_branch` is merged into the integration branch (inside the integration worktree),
    /// the acceptance commands are re-run on the merged head, and the bundle names that head.
    #[tokio::test]
    async fn stage4_accept_syncs_an_advanced_clean_target_before_offering() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-sync", "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/feature.rs"), "pub fn feature() -> u32 { 1 }\n")
            .expect("feature");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief work"]);
        let preflight_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-sync/integration"],
        );

        // `main` moved on while Stage 3 ran, in a non-conflicting file.
        std::fs::write(repo.join("src/growth.rs"), "pub fn grown() -> u32 { 1 }\n")
            .expect("growth");
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-m", "target moves"]);
        let target_head = git_out(&repo, &["rev-parse", "refs/heads/main"]);

        // The acceptance command only passes on the merged head — it must run there.
        let acceptance = runner
            .stage4_accept(Stage4Request {
                project_id: "proj-1".to_string(),
                brief_id: "brief-sync".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["test -f src/growth.rs".to_string()],
            })
            .await
            .expect("stage4 accept")
            .expect("the synced head offers a bundle");

        let synced_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-sync/integration"],
        );
        assert_eq!(
            acceptance.bundle.head_commit_sha, synced_head,
            "the bundle names the synced head"
        );
        assert_ne!(synced_head, preflight_head, "the target merge landed");
        let parents = git_out(&repo, &["rev-list", "--parents", "-n", "1", &synced_head]);
        let parents: Vec<&str> = parents.split_whitespace().collect();
        assert_eq!(
            parents[1..],
            vec![preflight_head.as_str(), target_head.as_str()],
            "the sync is a merge commit of the target into the integration branch"
        );
        assert!(
            acceptance.bundle.global_verify_report.passed,
            "acceptance ran on the merged head, where src/growth.rs exists"
        );
        assert_eq!(
            runner
                .stage4_offered_head("proj-1", "brief-sync")
                .as_deref(),
            Some(synced_head.as_str()),
            "the marker records the synced head"
        );
        assert_eq!(ready_bundles(&sink).len(), 1);
    }

    /// Ticket 01: a conflicting `target_branch` never produces a bundle — the preflight is
    /// side-effect free, the integration branch stays put, and the conflict (files + both
    /// heads) reaches the Hub through the Stage 4 conflict path.
    #[tokio::test]
    async fn stage4_accept_reports_target_conflicts_without_generating_a_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-conf", "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/lib.rs"), "pub fn base() -> u32 { 42 }\n").expect("edit");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief work"]);
        let integration_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-conf/integration"],
        );
        runner
            .record_stage4_offer("proj-1", "brief-conf", &integration_head)
            .expect("record offer");

        // `main` edits the same line: the preflight must see the conflict before any bundle.
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> u32 { 7 }\n").expect("edit");
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-m", "target moves"]);
        let target_head = git_out(&repo, &["rev-parse", "refs/heads/main"]);

        let error = runner
            .stage4_accept(Stage4Request {
                project_id: "proj-1".to_string(),
                brief_id: "brief-conf".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
            })
            .await
            .expect_err("a conflicted target is an error");
        assert!(
            error.already_emitted_finalize_failed(),
            "the conflict is reported to the Hub: {error}"
        );
        let failures: Vec<AcceptanceFinalizeFailedEvent> = sink
            .events()
            .iter()
            .filter_map(|event| match event {
                WorkerEvent::AcceptanceFinalizeFailed(event) => Some(event.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(failures.len(), 1, "one Stage 4 conflict event: {:?}", error);
        assert_eq!(failures[0].head_commit_sha, integration_head);
        assert!(
            failures[0].reason.contains("src/lib.rs"),
            "conflict file list is visible: {}",
            failures[0].reason
        );
        assert!(
            failures[0].reason.contains(&integration_head),
            "both commits are visible: {}",
            failures[0].reason
        );
        assert!(
            failures[0].reason.contains(&target_head),
            "both commits are visible: {}",
            failures[0].reason
        );
        assert!(
            ready_bundles(&sink).is_empty(),
            "no bundle may be generated from a conflicted target"
        );
        assert_eq!(
            git_out(
                &repo,
                &["rev-parse", "refs/heads/panel/brief-conf/integration"]
            ),
            integration_head,
            "the preflight touched nothing"
        );
        assert_eq!(
            runner
                .stage4_offered_head("proj-1", "brief-conf")
                .as_deref(),
            Some(integration_head.as_str()),
            "the marker keeps the old head"
        );
    }

    /// Ticket 01: an unchanged (ancestor) `target_branch` keeps the current behavior — no
    /// extra merge commit, the bundle still names the integration head.
    #[tokio::test]
    async fn stage4_accept_does_not_merge_an_already_up_to_date_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-uptodate", "main", None)
            .await
            .expect("integration worktree");
        std::fs::write(wt.join("src/feature.rs"), "pub fn feature() -> u32 { 1 }\n")
            .expect("feature");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief work"]);
        let head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-uptodate/integration"],
        );

        let acceptance = runner
            .stage4_accept(Stage4Request {
                project_id: "proj-1".to_string(),
                brief_id: "brief-uptodate".to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec!["true".to_string()],
            })
            .await
            .expect("stage4 accept")
            .expect("the unchanged target still offers a bundle");
        assert_eq!(acceptance.bundle.head_commit_sha, head);
        assert_eq!(
            git_out(
                &repo,
                &["rev-parse", "refs/heads/panel/brief-uptodate/integration"]
            ),
            head,
            "no merge commit may be created"
        );
        assert_eq!(ready_bundles(&sink).len(), 1);
    }

    /// Ticket 01: the restart reconcile path (sealed ledger, no session) also syncs an
    /// advanced, cleanly-mergeable target before offering the bundle.
    #[tokio::test]
    async fn restart_reconcile_syncs_an_advanced_clean_target_before_offering() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-restart", "main", None)
            .await
            .expect("integration worktree");
        let flow_dir = wt.join(".pi").join("matt-implement").join("brief-restart");
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: complete\nfinal: ready\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
        )
        .expect("sealed ledger.md");
        std::fs::create_dir_all(wt.join(".scratch/brief-restart")).expect("scratch");
        std::fs::write(
            wt.join(".scratch/brief-restart/acceptance-guide.md"),
            "## 模块：同步\n- [ ] growth.rs 存在\n",
        )
        .expect("guide");
        std::fs::write(wt.join("src/feature.rs"), "pub fn feature() -> u32 { 1 }\n")
            .expect("feature");
        git_out(&wt, &["add", "-A"]);
        git_out(&wt, &["commit", "-m", "brief work"]);

        // `main` advanced while the process was down, in a non-conflicting file.
        std::fs::write(repo.join("src/growth.rs"), "pub fn grown() -> u32 { 1 }\n")
            .expect("growth");
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-m", "target moves"]);

        // The acceptance command only passes on the merged head.
        let outcome = runner
            .complete_sealed_run(
                "proj-1",
                "brief-restart",
                "main",
                &["test -f src/growth.rs".to_string()],
            )
            .await
            .expect("restart reconcile")
            .expect("sealed ledger completes");
        let bundle = outcome.bundle.expect("a bundle is offered after the sync");
        let synced_head = git_out(
            &repo,
            &["rev-parse", "refs/heads/panel/brief-restart/integration"],
        );
        assert_eq!(bundle.head_commit_sha, synced_head);
        assert!(bundle.global_verify_report.passed);
        assert_eq!(ready_bundles(&sink).len(), 1);
    }

    #[tokio::test]
    async fn restart_reconcile_leaves_an_unsealed_ledger_to_the_recovery_card_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-running", "main", None)
            .await
            .expect("integration worktree");
        let flow_dir = wt.join(".pi").join("matt-implement").join("brief-running");
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\nfinal: pending\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | running |\n",
        )
        .expect("running ledger.md");

        assert!(runner.sealed_ledger_briefs("proj-1").is_empty());
        let outcome = runner
            .complete_sealed_run("proj-1", "brief-running", "main", &[])
            .await
            .expect("unsealed ledger is not an error");
        assert!(outcome.is_none(), "an unsealed ledger never auto-completes");
        assert!(sink.events().is_empty());
        assert!(driver.cfgs().is_empty());
    }

    #[tokio::test]
    async fn preflight_commits_domain_docs_and_syncs_issues_in_isolated_integration_worktree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        // Developer has uncommitted work on another checked-out branch in `repo`.
        git_out(&repo, &["checkout", "-b", "feature/wip"]);
        std::fs::write(repo.join("wip.txt"), "uncommitted developer work\n").expect("wip");

        // Pre-seed `.scratch/brief-1/spec.md` as Stage 2 did.
        std::fs::create_dir_all(repo.join(".scratch/brief-1")).expect("scratch");
        std::fs::write(
            repo.join(".scratch/brief-1/spec.md"),
            "# Brief\n\n> **Status:** In Progress\n",
        )
        .expect("spec.md");

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver, Arc::clone(&sink));

        let cmd = PrepareImplementFlowBranchCommand {
            project_id: "proj-1".to_string(),
            brief_id: "brief-1".to_string(),
            integration_branch: "panel/brief-1/integration".to_string(),
            target_branch: "main".to_string(),
            execution_plan: sample_dag("brief-1"),
            resolution: None,
            domain_doc_draft: Some(panel_protocol::DomainDocDraft {
                glossary_updates: vec![panel_protocol::GlossaryEntryDraft {
                    term: "Widget".to_string(),
                    section: Some("Core".to_string()),
                    definition: "A thing".to_string(),
                }],
                adr_drafts: vec![panel_protocol::AdrDraft {
                    filename: "0016-test.md".to_string(),
                    title: "ADR 0016".to_string(),
                    status: "Accepted".to_string(),
                    context: "Context".to_string(),
                    decision: "Decision".to_string(),
                    consequences: vec!["Clean".to_string()],
                }],
            }),
            base_commit_sha: None,
        };

        let outcome = runner.prepare_branch(&cmd).await.expect("prepare_branch");
        assert_eq!(
            outcome,
            PreFlightOutcome::ReadyToRun {
                integration_branch: "panel/brief-1/integration".to_string(),
                committed_docs: true,
            }
        );

        // Developer's repo_root stays on feature/wip with uncommitted wip.txt intact & clean of domain docs.
        assert_eq!(
            git_out(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "feature/wip"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("wip.txt")).unwrap(),
            "uncommitted developer work\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("GLOSSARY.md")).unwrap(),
            "# Glossary\n"
        );
        assert!(!repo.join("docs/adr/0016-test.md").exists());

        // Integration worktree holds panel/brief-1/integration with mirrored .scratch & committed domain docs!
        let wt = tmp.path().join("worktrees/proj-1/brief-1-integration");
        assert!(wt.is_dir());
        assert_eq!(
            git_out(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "panel/brief-1/integration"
        );
        assert!(git_out(&wt, &["status", "--porcelain"]).is_empty());
        assert!(wt.join(".scratch/brief-1/spec.md").is_file());
        assert!(wt
            .join(".scratch/brief-1/issues/01-add-widget.md")
            .is_file());
        assert!(wt.join("GLOSSARY.md").is_file());
        assert!(wt.join("docs/adr/0016-test.md").is_file());
    }

    #[tokio::test]
    async fn implement_flow_runner_tails_ledger_catches_silent_pause_and_completes_stage4() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        std::fs::create_dir_all(repo.join(".scratch/brief-flow")).expect("scratch");
        std::fs::write(
            repo.join(".scratch/brief-flow/spec.md"),
            "# Flow\n\n> **Status:** In Progress\n",
        )
        .expect("spec");

        // Action 1: orchestrator writes running ledger + events.jsonl + notes.md blocker, then exits/pauses.
        let action_pause: ScriptAction = Box::new(|cwd, _session_id| {
            let flow_dir = cwd.join(".pi/matt-implement/brief-flow");
            std::fs::create_dir_all(&flow_dir).expect("flow dir");
            std::fs::write(
                flow_dir.join("events.jsonl"),
                format!(
                    "{{\"event\":\"wave_started\",\"ticket_id\":\"01\",\"status\":\"running\",\"summary\":\"Running in {}\"}}\n",
                    cwd.display()
                ),
            )
            .expect("events.jsonl");
            std::fs::write(
                flow_dir.join("ledger.md"),
                "---\nstate: running\nfinal: pending\n---\n\n| Ticket | Title | Status | Wave |\n| :--- | :--- | :--- | :--- |\n| 01 | Add widget | running | 1 |\n",
            )
            .expect("ledger.md");
            std::fs::write(
                flow_dir.join("notes.md"),
                format!("Need decision on API shape in {}/src/lib.rs", cwd.display()),
            )
            .expect("notes.md");
        });

        // Action 2 (Cold Resume): updates src/lib.rs, commits, and marks ledger state: complete, final: ready.
        let action_complete: ScriptAction = Box::new(|cwd, _session_id| {
            std::fs::write(
                cwd.join("src/lib.rs"),
                "pub fn base() -> u32 { 1 }\npub fn widget() -> u32 { 42 }\n",
            )
            .expect("write lib.rs");
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["add", "src/lib.rs"])
                .output();
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["commit", "-m", "feat: add widget"])
                .output();
            let flow_dir = cwd.join(".pi/matt-implement/brief-flow");
            std::fs::write(
                flow_dir.join("ledger.md"),
                "---\nstate: complete\nfinal: ready\n---\n\n| Ticket | Title | Status | Wave | Reviewer |\n| :--- | :--- | :--- | :--- | :--- |\n| 01 | Add widget | done | 1 | pass |\n",
            )
            .expect("ledger.md");
            std::fs::create_dir_all(cwd.join(".scratch/brief-flow")).expect("scratch");
            std::fs::write(
                cwd.join(".scratch/brief-flow/acceptance-guide.md"),
                "## 模块：Widget\n- [ ] widget 返回正确值\n",
            )
            .expect("guide");
        });

        // Action 3 (Stage4Rework): updates widget to 99, commits, marks complete again.
        let action_rework: ScriptAction = Box::new(|cwd, _session_id| {
            std::fs::write(
                cwd.join("src/lib.rs"),
                "pub fn base() -> u32 { 1 }\npub fn widget() -> u32 { 99 }\n",
            )
            .expect("write lib.rs");
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["add", "src/lib.rs"])
                .output();
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["commit", "-m", "fix: return 99 per review"])
                .output();
            let flow_dir = cwd.join(".pi/matt-implement/brief-flow");
            std::fs::write(
                flow_dir.join("ledger.md"),
                "---\nstate: complete\nfinal: ready\n---\n\n| Ticket | Title | Status | Wave | Reviewer |\n| :--- | :--- | :--- | :--- | :--- |\n| 01 | Add widget | done | 1 | pass |\n",
            )
            .expect("ledger.md");
        });

        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![
            action_pause,
            action_complete,
            action_rework,
        ]));
        let runner = make_runner(tmp.path(), &repo, driver.clone(), Arc::clone(&sink));

        // 1. Initial run pauses with state != complete -> emits ImplementFlowLedgerUpdated + HumanDecisionRequested.
        let out1 = runner
            .run_session(
                "proj-1",
                "brief-flow",
                ".scratch/brief-flow/spec.md",
                "panel/brief-flow/integration",
                "main",
                &["grep -q widget src/lib.rs".to_string()],
                ImplementFlowMode::Initial,
            )
            .await
            .expect("paused run");
        match out1 {
            ImplementFlowRunOutcome::PausedForHuman { question, .. } => {
                assert_eq!(question.brief_id.as_deref(), Some("brief-flow"));
                assert!(question.context.contains("<REPO_ROOT>/src/lib.rs"));
            }
            other => panic!("expected PausedForHuman, got {other:?}"),
        }

        let cfgs = driver.cfgs();
        assert_eq!(
            cfgs[0].profile,
            AgentSessionProfile::ImplementFlowOrchestrator
        );
        assert_eq!(
            cfgs[0].cwd,
            tmp.path().join("worktrees/proj-1/brief-flow-integration")
        );

        // Verify ImplementFlowLedgerUpdated was emitted and sanitized.
        assert!(sink.events().iter().any(|ev| matches!(
            ev,
            WorkerEvent::ImplementFlowLedgerUpdated(u)
                if u.snapshot.state == ImplementFlowRunState::Running
                    && u.snapshot.active_summary.contains("<REPO_ROOT>")
        )));

        // 2. Cold Resume completes -> emits ImplementFlowCompleted + AcceptanceBundleReady & sets stage4-offered under state/.
        let resolution = AttentionResolution {
            card_id: "card-ask".to_string(),
            answer_to: None,
            tier2_approval: None,
            resolution_kind: AttentionResolutionKind::Resolved,
            chosen_option_id: Some("Acknowledge & Resume".to_string()),
            open_question_answers: vec![],
            note: "Use u32 return type".to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 1_732_000_000_000,
        };
        let out2 = runner
            .run_session(
                "proj-1",
                "brief-flow",
                ".scratch/brief-flow/spec.md",
                "panel/brief-flow/integration",
                "main",
                &["grep -q widget src/lib.rs".to_string()],
                ImplementFlowMode::ColdResume(Box::new(resolution)),
            )
            .await
            .expect("completed run");
        let (head1, bundle1) = match out2 {
            ImplementFlowRunOutcome::Completed {
                head_commit_sha,
                bundle,
                ..
            } => (head_commit_sha, bundle),
            other => panic!("expected Completed, got {other:?}"),
        };
        assert!(
            bundle1
                .as_ref()
                .expect("the first completion offers a bundle")
                .global_verify_report
                .passed
        );
        assert!(runner.stage4_offered("proj-1", "brief-flow"));
        assert!(
            runner
                .stage4_offer_path("proj-1", "brief-flow")
                .starts_with(tmp.path().join("state")),
            "stage4-offered must live under state/, not worktrees_dir"
        );
        assert!(bundle1
            .as_ref()
            .expect("the first completion offers a bundle")
            .contract_diffs
            .iter()
            .any(|c| c.item_path.contains("widget") && c.change == ContractChange::Added));

        // 3. Stage 4 Reject & Rework clears stage4-offered, runs inside integration worktree, and re-bundles.
        let out3 = runner
            .run_session(
                "proj-1",
                "brief-flow",
                ".scratch/brief-flow/spec.md",
                "panel/brief-flow/integration",
                "main",
                &["grep -q '99' src/lib.rs".to_string()],
                ImplementFlowMode::Stage4Rework {
                    feedback: "Return 99 instead of 42".to_string(),
                },
            )
            .await
            .expect("rework run");
        let head2 = match out3 {
            ImplementFlowRunOutcome::Completed {
                head_commit_sha,
                bundle,
                ..
            } => {
                assert!(
                    bundle
                        .as_ref()
                        .expect("the rework completion offers a bundle")
                        .global_verify_report
                        .passed
                );
                head_commit_sha
            }
            other => panic!("expected Completed after rework, got {other:?}"),
        };
        assert_ne!(head1, head2);
        assert_eq!(
            git_out(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "main"
        );

        // 4. FinalizeAcceptance LocalMerge lands cleanly on checked-out `main`, archives flow dir,
        // marks spec.md Merged, removes integration worktree & branch, and clears stage4-offered.
        let finalized = runner
            .finalize_acceptance(FinalizeAcceptanceCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-flow".to_string(),
                integration_branch: "panel/brief-flow/integration".to_string(),
                integration_commit_sha: head2.clone(),
                target_branch: "main".to_string(),
                mode: FinalizeAcceptanceMode::LocalMerge,
            })
            .await
            .expect("finalize LocalMerge");
        assert_eq!(finalized.commit_sha, head2);
        assert_eq!(git_out(&repo, &["rev-parse", "refs/heads/main"]), head2);
        assert!(git_out(&repo, &["status", "--porcelain"]).is_empty());
        assert!(
            std::fs::read_to_string(repo.join("src/lib.rs"))
                .unwrap()
                .contains("99"),
            "checked-out repo working tree must advance cleanly on LocalMerge"
        );
        assert!(repo
            .join(".pi/matt-implement/brief-flow/ledger.md")
            .is_file());
        assert!(
            std::fs::read_to_string(repo.join(".scratch/brief-flow/spec.md"))
                .unwrap()
                .contains("> **Status:** Merged")
        );
        assert!(!tmp
            .path()
            .join("worktrees/proj-1/brief-flow-integration")
            .exists());
        assert!(!runner.stage4_offered("proj-1", "brief-flow"));

        // Silence unused helper warning in test.
        let _ = driver.prompts();
    }

    #[tokio::test]
    async fn local_merge_refuses_dirty_target_checkout_without_touching_refs_or_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let main_before = git_out(&repo, &["rev-parse", "refs/heads/main"]);

        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&sink),
        );
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-dirty-merge", "main", None)
            .await
            .expect("integration wt");
        std::fs::write(wt.join("src/lib.rs"), "pub fn base() -> u32 { 2 }\n").expect("write");
        git_out(&wt, &["add", "src/lib.rs"]);
        git_out(&wt, &["commit", "-m", "feat: update base"]);
        let int_sha = git_out(&wt, &["rev-parse", "HEAD"]);

        // Make checked-out `main` dirty in `repo`.
        std::fs::write(repo.join("uncommitted.txt"), "hands off\n").expect("dirty");

        let err = runner
            .finalize_acceptance(FinalizeAcceptanceCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-dirty-merge".to_string(),
                integration_branch: "panel/brief-dirty-merge/integration".to_string(),
                integration_commit_sha: int_sha,
                target_branch: "main".to_string(),
                mode: FinalizeAcceptanceMode::LocalMerge,
            })
            .await
            .expect_err("dirty checked-out main must fail finalize cleanly");
        assert!(matches!(
            err,
            ImplementFlowError::DirtyTargetCheckout { .. }
        ));
        assert_eq!(
            git_out(&repo, &["rev-parse", "refs/heads/main"]),
            main_before
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("uncommitted.txt")).unwrap(),
            "hands off\n"
        );
        assert!(sink
            .events()
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::AcceptanceFinalizeFailed(_))));

        runner.cancel_brief("proj-1", "brief-dirty-merge").await;
    }

    #[tokio::test]
    async fn open_ipc_human_ask_suppresses_duplicate_turn_end_pause_card() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let sink = Arc::new(RecordingSink::default());

        let ipc_cfg = crate::local_ipc::LocalIpcConfig::new(
            tmp.path().join("ipc.token"),
            repo.clone(),
            tmp.path().to_path_buf(),
        );
        let ipc = Arc::new(
            crate::local_ipc::LocalIpcServer::start(
                ipc_cfg,
                Arc::clone(&sink) as Arc<dyn OutboundEventSink>,
            )
            .await
            .expect("start ipc"),
        );

        let action_exit_while_open: ScriptAction = Box::new(|cwd, _session_id| {
            let flow_dir = cwd.join(".pi/matt-implement/brief-ask");
            std::fs::create_dir_all(&flow_dir).expect("flow dir");
            std::fs::write(
                flow_dir.join("ledger.md"),
                "---\nstate: running\nfinal: pending\n---\n",
            )
            .expect("ledger");
        });
        let driver = Arc::new(ScriptedDriver::new(vec![action_exit_while_open]));
        let worktrees = WorktreeManager::with_worktrees_dir(&repo, tmp.path().join("worktrees"));
        let sanitizer = Sanitizer::new(
            SanitizerConfig::new(&repo, tmp.path())
                .with_worktrees_dir(tmp.path().join("worktrees")),
        );
        let runner = ImplementFlowRunner::new(
            worktrees,
            driver,
            Arc::clone(&sink) as Arc<dyn OutboundEventSink>,
            sanitizer,
            AgentSpawnDefaults {
                ipc_url: ipc.base_url(),
                ipc_token: ipc.token().to_string(),
                pi_binary_path: PathBuf::from("/bin/true"),
            },
        )
        .with_state_dir(tmp.path().join("state"))
        .with_local_ipc(Arc::clone(&ipc))
        .with_ledger_poll_interval(Duration::from_millis(20));

        assert!(
            runner.agent_turn_timeout().is_none(),
            "default runtime is unbounded"
        );

        // Park an L1 ask for the orchestrator session while `run_session` exits without ledger completion.
        let ipc_url = ipc.base_url();
        let ipc_tok = ipc.token().to_string();
        let ask_req = panel_protocol::LocalIpcRequest::HumanAsk(panel_protocol::HumanAskRequest {
            session_id: implement_flow_session_id("brief-ask"),
            client_ask_id: None,
            agent_kind: None,
            cwd: None,
            session_label: None,
            ticket_id: Some("01".to_string()),
            question: "Pick API".to_string(),
            options: vec!["A".to_string(), "B".to_string()],
            recommended_option: "A".to_string(),
            context: "Choice".to_string(),
        });
        let ask_task = tokio::spawn(async move {
            let client = reqwest::Client::new();
            let _ = client
                .post(format!("{ipc_url}/ipc/v1/human/ask"))
                .header(panel_protocol::IPC_TOKEN_HEADER, ipc_tok)
                .json(&ask_req)
                .send()
                .await;
        });

        // Wait until ask waiter is parked in IPC.
        for _ in 0..40 {
            if ipc.has_open_human_ask(&implement_flow_session_id("brief-ask")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(ipc.has_open_human_ask(&implement_flow_session_id("brief-ask")));

        let out = runner
            .run_session(
                "proj-1",
                "brief-ask",
                ".scratch/brief-ask/spec.md",
                "panel/brief-ask/integration",
                "main",
                &[],
                ImplementFlowMode::Initial,
            )
            .await
            .expect("paused");
        assert!(matches!(
            out,
            ImplementFlowRunOutcome::PausedForHuman { .. }
        ));

        let human_ask_count = sink
            .events()
            .iter()
            .filter(|ev| matches!(ev, WorkerEvent::HumanDecisionRequested(_)))
            .count();
        assert_eq!(
            human_ask_count, 1,
            "duplicate turn-end HumanDecisionRequested must be suppressed while L1 ask is open"
        );

        ipc.cancel_session_asks(&implement_flow_session_id("brief-ask"));
        let _ = ask_task.await;
        if let Ok(owned_ipc) = Arc::try_unwrap(ipc) {
            owned_ipc.shutdown().await;
        }
    }

    #[tokio::test]
    async fn checked_out_local_merge_conflict_aborts_cleanly_and_emits_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let main_before = git_out(&repo, &["rev-parse", "refs/heads/main"]);

        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(
            tmp.path(),
            &repo,
            Arc::new(ScriptedDriver::new(vec![])),
            Arc::clone(&sink),
        );
        let wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-conf", "main", None)
            .await
            .expect("wt");

        // Advance `main` cleanly in `repo`.
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> u32 { 100 }\n").unwrap();
        git_out(&repo, &["add", "src/lib.rs"]);
        git_out(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "main advance",
            ],
        );
        let main_mid = git_out(&repo, &["rev-parse", "refs/heads/main"]);
        assert_ne!(main_before, main_mid);

        // Conflicting change on `panel/brief-conf/integration` inside `wt`.
        std::fs::write(wt.join("src/lib.rs"), "pub fn base() -> u32 { 200 }\n").unwrap();
        git_out(&wt, &["add", "src/lib.rs"]);
        git_out(
            &wt,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "int advance",
            ],
        );
        let int_sha = git_out(&wt, &["rev-parse", "HEAD"]);

        let err = runner
            .finalize_acceptance(FinalizeAcceptanceCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-conf".to_string(),
                integration_branch: "panel/brief-conf/integration".to_string(),
                integration_commit_sha: int_sha,
                target_branch: "main".to_string(),
                mode: FinalizeAcceptanceMode::LocalMerge,
            })
            .await
            .expect_err("merge conflict must fail closed");
        assert!(matches!(err, ImplementFlowError::MergeConflict { .. }));
        assert_eq!(git_out(&repo, &["rev-parse", "refs/heads/main"]), main_mid);
        assert!(
            git_out(&repo, &["status", "--porcelain"]).is_empty(),
            "merge --abort must leave checked-out repo clean"
        );
        assert!(sink
            .events()
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::AcceptanceFinalizeFailed(_))));

        runner.cancel_brief("proj-1", "brief-conf").await;
    }

    // -----------------------------------------------------------------------
    // Settle keep-alive harness: a controllable session + a switchable probe.
    // -----------------------------------------------------------------------

    use crate::active_subagents::ActiveSubagentProbe;
    use crate::drivers::PiSessionIdentity;

    /// Fake probe whose answer the test flips between settles.
    struct SwitchableProbe {
        active: StdMutex<bool>,
    }

    impl SwitchableProbe {
        fn new(active: bool) -> Self {
            Self {
                active: StdMutex::new(active),
            }
        }

        fn set_active(&self, active: bool) {
            *self.active.lock().unwrap() = active;
        }
    }

    impl ActiveSubagentProbe for SwitchableProbe {
        fn has_active_runs(&self, _session_identities: &[String]) -> bool {
            *self.active.lock().unwrap()
        }
    }

    /// One scripted round: an optional filesystem action, then telemetry events pushed in order.
    type ScriptedAction = Box<dyn FnOnce(&Path) + Send>;
    struct ControlledRound {
        action: Option<ScriptedAction>,
        events: Vec<AgentTelemetryEvent>,
    }

    struct ControlledInner {
        session_id: StdMutex<String>,
        cwd: StdMutex<PathBuf>,
        identity: StdMutex<PiSessionIdentity>,
        events: broadcast::Sender<AgentTelemetryEvent>,
        prompts: StdMutex<Vec<String>>,
        steered_prompts: StdMutex<Vec<String>>,
        rounds: StdMutex<VecDeque<ControlledRound>>,
        dropped: StdMutex<bool>,
    }

    impl ControlledInner {
        fn send(&self, event: AgentTelemetryEvent) {
            let _ = self.events.send(event);
        }

        /// Mirrors the trait method on shared state so the test can wake the session exactly the
        /// way a native pi wake (`sendUserMessage`) would: a prompt that starts the next round.
        fn run_prompt(&self, message: &str) {
            self.prompts.lock().unwrap().push(message.to_string());
            self.run_round();
        }

        /// Mirrors `inject_feedback` (`streamingBehavior: "steer"`): records the steering
        /// delivery and still drives the queued test round.
        fn run_steered_prompt(&self, message: &str) {
            self.prompts.lock().unwrap().push(message.to_string());
            self.steered_prompts
                .lock()
                .unwrap()
                .push(message.to_string());
            self.run_round();
        }

        fn run_round(&self) {
            self.send(AgentTelemetryEvent::SessionStarted {
                session_id: self.session_id.lock().unwrap().clone(),
            });
            let round = self.rounds.lock().unwrap().pop_front();
            if let Some(round) = round {
                let cwd = self.cwd.lock().unwrap().clone();
                if let Some(action) = round.action {
                    action(&cwd);
                }
                for event in round.events {
                    self.send(event);
                }
            }
        }
    }

    /// Test-side handle to the controllable session.
    #[derive(Clone)]
    struct ControlledHandle {
        inner: Arc<ControlledInner>,
    }

    impl ControlledHandle {
        fn new(session_id: &str) -> Self {
            let (events, _) = broadcast::channel(64);
            Self {
                inner: Arc::new(ControlledInner {
                    session_id: StdMutex::new(session_id.to_string()),
                    cwd: StdMutex::new(PathBuf::new()),
                    identity: StdMutex::new(PiSessionIdentity::default()),
                    events,
                    prompts: StdMutex::new(Vec::new()),
                    steered_prompts: StdMutex::new(Vec::new()),
                    rounds: StdMutex::new(VecDeque::new()),
                    dropped: StdMutex::new(false),
                }),
            }
        }

        fn set_identity(&self, identity: PiSessionIdentity) {
            *self.inner.identity.lock().unwrap() = identity;
        }

        fn push_round(&self, round: ControlledRound) {
            self.inner.rounds.lock().unwrap().push_back(round);
        }

        async fn send_prompt(&self, message: &str) {
            self.inner.run_prompt(message);
        }

        fn prompts(&self) -> Vec<String> {
            self.inner.prompts.lock().unwrap().clone()
        }

        fn steered_prompts(&self) -> Vec<String> {
            self.inner.steered_prompts.lock().unwrap().clone()
        }

        fn dropped(&self) -> bool {
            *self.inner.dropped.lock().unwrap()
        }

        fn push_event(&self, event: AgentTelemetryEvent) {
            self.inner.send(event);
        }
    }

    struct ControlledSession {
        inner: Arc<ControlledInner>,
    }

    impl Drop for ControlledSession {
        fn drop(&mut self) {
            *self.inner.dropped.lock().unwrap() = true;
        }
    }

    #[async_trait]
    impl ManagedAgentSession for ControlledSession {
        async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError> {
            self.inner.run_prompt(message);
            Ok(())
        }

        async fn inject_feedback(&mut self, message: &str) -> Result<(), DriverError> {
            self.inner.run_steered_prompt(message);
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            self.inner.send(AgentTelemetryEvent::ProcessExited {
                session_id: self.inner.session_id.lock().unwrap().clone(),
            });
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
            self.inner.events.subscribe()
        }

        async fn session_identity(&mut self) -> Result<Option<PiSessionIdentity>, DriverError> {
            Ok(Some(self.inner.identity.lock().unwrap().clone()))
        }
    }

    /// Driver handing out pre-built controllable handles; `spawn` adopts the spawn config.
    struct ControlledDriver {
        pending: StdMutex<VecDeque<ControlledHandle>>,
    }

    impl ControlledDriver {
        fn new(handles: Vec<ControlledHandle>) -> Self {
            Self {
                pending: StdMutex::new(VecDeque::from(handles)),
            }
        }
    }

    #[async_trait]
    impl AgentDriver for ControlledDriver {
        async fn spawn(
            &self,
            cfg: SpawnConfig,
        ) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
            let handle = self
                .pending
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ControlledHandle::new(&cfg.session_id));
            *handle.inner.cwd.lock().unwrap() = cfg.cwd.clone();
            *handle.inner.session_id.lock().unwrap() = cfg.session_id.clone();
            Ok(Box::new(ControlledSession {
                inner: handle.inner,
            }))
        }
    }

    fn write_running_ledger(cwd: &Path, brief_id: &str, notes: Option<&str>) {
        let flow_dir = cwd.join(".pi/matt-implement").join(brief_id);
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\nfinal: pending\n---\n",
        )
        .expect("ledger.md");
        if let Some(notes) = notes {
            std::fs::write(flow_dir.join("notes.md"), notes).expect("notes.md");
        }
    }

    fn write_complete_ledger(cwd: &Path, brief_id: &str) {
        let flow_dir = cwd.join(".pi/matt-implement").join(brief_id);
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: complete\nfinal: ready\n---\n",
        )
        .expect("ledger.md");
    }

    /// Sealed ledger header plus an explicit ticket table whose rows carry `ticket_status` —
    /// used to prove the shared completion criterion requires every row `done`.
    fn write_sealed_ledger_with_tickets(cwd: &Path, brief_id: &str, ticket_status: &str) {
        let flow_dir = cwd.join(".pi/matt-implement").join(brief_id);
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(
            flow_dir.join("ledger.md"),
            format!(
                "---\nstate: complete\nfinal: ready\n---\n\n\
                 | Ticket | Title | Status | Wave |\n\
                 | :--- | :--- | :--- | :--- |\n\
                 | 01 | Add widget | {ticket_status} | 1 |\n"
            ),
        )
        .expect("ledger.md");
    }

    fn settled_round(last_assistant_message: Option<&str>) -> ControlledRound {
        ControlledRound {
            action: None,
            events: vec![
                AgentTelemetryEvent::SessionEnded {
                    session_id: String::new(),
                    will_retry: false,
                    last_assistant_message: last_assistant_message.map(str::to_string),
                },
                AgentTelemetryEvent::SessionSettled {
                    session_id: String::new(),
                    aborted: false,
                },
            ],
        }
    }

    /// Stamp the controllable round events with the live session id (`run_prompt` fixes it up).
    fn stamp_round(round: &mut ControlledRound, session_id: &str) {
        for event in &mut round.events {
            match event {
                AgentTelemetryEvent::SessionEnded { session_id: id, .. }
                | AgentTelemetryEvent::SessionSettled { session_id: id, .. }
                | AgentTelemetryEvent::ProcessExited { session_id: id }
                | AgentTelemetryEvent::SessionStarted { session_id: id } => {
                    *id = session_id.to_string();
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn settled_with_active_subagents_keeps_session_alive_without_pause_card() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let session_id = implement_flow_session_id("brief-keep");

        let probe = Arc::new(SwitchableProbe::new(true));
        let handle = ControlledHandle::new(&session_id);
        handle.set_identity(PiSessionIdentity {
            session_file: Some("/tmp/keep/.pi/sessions/abc.jsonl".to_string()),
            session_id: Some("3f9d2c1e-0000-4000-8000-000000000001".to_string()),
        });
        let mut round = settled_round(None);
        stamp_round(&mut round, &session_id);
        let brief_id = "brief-keep".to_string();
        round.action = Some(Box::new(move |cwd| {
            write_running_ledger(cwd, &brief_id, None);
        }));
        handle.push_round(round);

        let driver = Arc::new(ControlledDriver::new(vec![handle.clone()]));
        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(
            make_runner(tmp.path(), &repo, driver, Arc::clone(&sink))
                .with_active_subagent_probe(probe.clone()),
        );

        let outcome: Arc<StdMutex<Option<Result<ImplementFlowRunOutcome, ImplementFlowError>>>> =
            Arc::new(StdMutex::new(None));
        let task_outcome = Arc::clone(&outcome);
        let task_runner = Arc::clone(&runner);
        let task = tokio::spawn(async move {
            let result = task_runner
                .run_session(
                    "proj-1",
                    "brief-keep",
                    ".scratch/brief-keep/spec.md",
                    "panel/brief-keep/integration",
                    "main",
                    &[],
                    ImplementFlowMode::Initial,
                )
                .await;
            *task_outcome.lock().unwrap() = Some(result);
        });

        // Give the loop time to observe the settle with an active subagent run.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            outcome.lock().unwrap().is_none(),
            "settle with active subagents must not return from run_session"
        );
        assert!(!handle.dropped(), "the session must stay alive");
        assert!(
            !sink
                .events()
                .iter()
                .any(|ev| matches!(ev, WorkerEvent::HumanDecisionRequested(_))),
            "no fallback card while subagents are active"
        );

        // End the keep-alive with a real process exit.
        handle.push_event(AgentTelemetryEvent::ProcessExited {
            session_id: session_id.clone(),
        });
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("run_session must finish after ProcessExited")
            .expect("join");
        let joined = outcome.lock().unwrap().take();
        assert!(matches!(
            joined,
            Some(Ok(ImplementFlowRunOutcome::PausedForHuman { .. }))
        ));
        assert!(handle.dropped());
    }

    #[tokio::test]
    async fn settled_without_active_subagents_emits_card_once_and_keeps_session_alive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let session_id = implement_flow_session_id("brief-card");

        let probe = Arc::new(SwitchableProbe::new(true));
        let handle = ControlledHandle::new(&session_id);
        let mut round1 = settled_round(Some("Wave 1 dispatched; waiting for coders."));
        stamp_round(&mut round1, &session_id);
        let brief_id = "brief-card".to_string();
        round1.action = Some(Box::new(move |cwd| {
            write_running_ledger(cwd, &brief_id, None);
        }));
        handle.push_round(round1);

        let driver = Arc::new(ControlledDriver::new(vec![handle.clone()]));
        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(
            make_runner(tmp.path(), &repo, driver, Arc::clone(&sink))
                .with_active_subagent_probe(probe.clone()),
        );

        let outcome: Arc<StdMutex<Option<Result<ImplementFlowRunOutcome, ImplementFlowError>>>> =
            Arc::new(StdMutex::new(None));
        let task_outcome = Arc::clone(&outcome);
        let task_runner = Arc::clone(&runner);
        let task = tokio::spawn(async move {
            let result = task_runner
                .run_session(
                    "proj-1",
                    "brief-card",
                    ".scratch/brief-card/spec.md",
                    "panel/brief-card/integration",
                    "main",
                    &[],
                    ImplementFlowMode::Initial,
                )
                .await;
            *task_outcome.lock().unwrap() = Some(result);
        });

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(outcome.lock().unwrap().is_none());
        assert!(!handle.dropped());
        assert!(!sink
            .events()
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::HumanDecisionRequested(_))));

        // Subagents go quiet; the next settle emits exactly one fallback card, with the last
        // assistant message and the notes.md summary, but still keeps the session alive.
        probe.set_active(false);
        let mut round2 = settled_round(Some(
            "Paused: need a decision on the widget API shape before wave 2.",
        ));
        stamp_round(&mut round2, &session_id);
        let brief_id = "brief-card".to_string();
        round2.action = Some(Box::new(move |cwd| {
            write_running_ledger(cwd, &brief_id, Some("Blocker: widget API shape undecided."));
        }));
        handle.push_round(round2);
        handle
            .send_prompt("wake: subagents finished, still blocked")
            .await;

        tokio::time::sleep(Duration::from_millis(400)).await;
        let cards: Vec<HumanDecisionRequestedEvent> = sink
            .events()
            .iter()
            .filter_map(|ev| match ev {
                WorkerEvent::HumanDecisionRequested(card) => Some(card.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(cards.len(), 1, "exactly one fallback card per pause");
        assert!(
            cards[0].context.contains("widget API shape"),
            "context must carry the last assistant message: {:?}",
            cards[0].context
        );
        assert!(
            cards[0].context.contains("widget API shape undecided"),
            "context must carry the notes.md summary: {:?}",
            cards[0].context
        );
        assert!(!handle.dropped(), "a pause card must not kill the session");
        assert!(outcome.lock().unwrap().is_none());

        // A later real exit must not duplicate the card.
        handle.push_event(AgentTelemetryEvent::ProcessExited {
            session_id: session_id.clone(),
        });
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("run_session must finish after ProcessExited")
            .expect("join");
        let joined = outcome.lock().unwrap().take();
        assert!(matches!(
            joined,
            Some(Ok(ImplementFlowRunOutcome::PausedForHuman { .. }))
        ));
        assert_eq!(
            sink.events()
                .iter()
                .filter(|ev| matches!(ev, WorkerEvent::HumanDecisionRequested(_)))
                .count(),
            1,
            "the dead-session path must not re-emit the card"
        );
    }

    #[tokio::test]
    async fn wake_with_prompt_completing_ledger_returns_completed_and_keeps_session_until_signoff()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let session_id = implement_flow_session_id("brief-wake");

        let probe = Arc::new(SwitchableProbe::new(true));
        let handle = ControlledHandle::new(&session_id);
        let mut round1 = settled_round(Some("Dispatched wave 1."));
        stamp_round(&mut round1, &session_id);
        let brief_id = "brief-wake".to_string();
        round1.action = Some(Box::new(move |cwd| {
            write_running_ledger(cwd, &brief_id, None);
        }));
        handle.push_round(round1);

        let driver = Arc::new(ControlledDriver::new(vec![handle.clone()]));
        let sink = Arc::new(RecordingSink::default());
        let registry = Arc::new(SessionRegistry::default());
        let runner = Arc::new(
            make_runner(tmp.path(), &repo, driver, Arc::clone(&sink))
                .with_active_subagent_probe(probe.clone())
                .with_session_registry(Arc::clone(&registry)),
        );

        let outcome: Arc<StdMutex<Option<Result<ImplementFlowRunOutcome, ImplementFlowError>>>> =
            Arc::new(StdMutex::new(None));
        let task_outcome = Arc::clone(&outcome);
        let task_runner = Arc::clone(&runner);
        let task = tokio::spawn(async move {
            let result = task_runner
                .run_session(
                    "proj-1",
                    "brief-wake",
                    ".scratch/brief-wake/spec.md",
                    "panel/brief-wake/integration",
                    "main",
                    &["true".to_string()],
                    ImplementFlowMode::Initial,
                )
                .await;
            *task_outcome.lock().unwrap() = Some(result);
        });

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(outcome.lock().unwrap().is_none());
        assert!(!handle.dropped(), "the session must survive the settle");

        // Native wake: a prompt lands in the live session and completes the ledger.
        let mut round2 = settled_round(Some("All tickets done; ledger complete."));
        stamp_round(&mut round2, &session_id);
        let brief_id = "brief-wake".to_string();
        round2.action = Some(Box::new(move |cwd| {
            write_complete_ledger(cwd, &brief_id);
            std::fs::create_dir_all(cwd.join(".scratch").join(&brief_id)).unwrap();
            std::fs::write(
                cwd.join(".scratch")
                    .join(&brief_id)
                    .join("acceptance-guide.md"),
                "## 模块：唤醒\n- [ ] 账本已完成\n",
            )
            .unwrap();
        }));
        handle.push_round(round2);
        handle.send_prompt("wake: continue to completion").await;

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("run_session must return Completed")
            .expect("join");
        let outcome_value = outcome
            .lock()
            .unwrap()
            .take()
            .expect("run_session stored a result");
        let head_commit_sha = match outcome_value {
            Ok(ImplementFlowRunOutcome::Completed {
                head_commit_sha, ..
            }) => head_commit_sha,
            other => panic!("expected Completed, got {other:?}"),
        };
        assert!(
            !sink
                .events()
                .iter()
                .any(|ev| matches!(ev, WorkerEvent::HumanDecisionRequested(_))),
            "PausedForHuman must not appear on the completion path"
        );
        assert!(
            !handle.dropped(),
            "the session must survive the completed run: retention until sign-off"
        );
        // The retained session is still live in the registry: continued questioning works.
        assert!(matches!(
            registry
                .send_prompt(&session_id, "follow-up question after seal")
                .await,
            Ok(true)
        ));
        let prompts = handle.prompts();
        assert_eq!(prompts.len(), 3);
        assert_eq!(prompts[1], "wake: continue to completion");
        assert_eq!(prompts[2], "follow-up question after seal");

        // Sign-off (`FinalizeAcceptance`) ends the kept-alive session.
        runner
            .finalize_acceptance(FinalizeAcceptanceCommand {
                project_id: "proj-1".to_string(),
                brief_id: "brief-wake".to_string(),
                integration_branch: "panel/brief-wake/integration".to_string(),
                integration_commit_sha: head_commit_sha,
                target_branch: "main".to_string(),
                mode: FinalizeAcceptanceMode::TagArchive,
            })
            .await
            .expect("finalize TagArchive");
        assert!(
            handle.dropped(),
            "sign-off must drop the retained Stage 3 session"
        );
        assert!(matches!(
            registry.send_prompt(&session_id, "anyone there?").await,
            Ok(false)
        ));
    }

    #[tokio::test]
    async fn tick_poll_completes_sealed_run_without_session_settled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let session_id = implement_flow_session_id("brief-tick");

        // One round writes a running ledger and never delivers `SessionSettled`.
        let handle = ControlledHandle::new(&session_id);
        let mut round1 = ControlledRound {
            action: None,
            events: vec![AgentTelemetryEvent::SessionEnded {
                session_id: String::new(),
                will_retry: false,
                last_assistant_message: Some("Wave 1 dispatched.".to_string()),
            }],
        };
        stamp_round(&mut round1, &session_id);
        let brief_id = "brief-tick".to_string();
        round1.action = Some(Box::new(move |cwd| {
            write_running_ledger(cwd, &brief_id, None);
        }));
        handle.push_round(round1);

        let driver = Arc::new(ControlledDriver::new(vec![handle.clone()]));
        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(make_runner(tmp.path(), &repo, driver, Arc::clone(&sink)));

        let outcome: Arc<StdMutex<Option<Result<ImplementFlowRunOutcome, ImplementFlowError>>>> =
            Arc::new(StdMutex::new(None));
        let task_outcome = Arc::clone(&outcome);
        let task_runner = Arc::clone(&runner);
        let task = tokio::spawn(async move {
            let result = task_runner
                .run_session(
                    "proj-1",
                    "brief-tick",
                    ".scratch/brief-tick/spec.md",
                    "panel/brief-tick/integration",
                    "main",
                    &[],
                    ImplementFlowMode::Initial,
                )
                .await;
            *task_outcome.lock().unwrap() = Some(result);
        });

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            outcome.lock().unwrap().is_none(),
            "a running ledger must not complete the run"
        );

        // The ledger is sealed (all tickets `done`) with no settle ever delivered: the next
        // poll cycle must enter the completion path on its own.
        let integration = tmp.path().join("worktrees/proj-1/brief-tick-integration");
        std::fs::create_dir_all(integration.join(".scratch/brief-tick")).unwrap();
        std::fs::write(
            integration.join(".scratch/brief-tick/acceptance-guide.md"),
            "## 模块：轮询完成\n- [ ] 无 settle 自动完成\n",
        )
        .unwrap();
        write_sealed_ledger_with_tickets(&integration, "brief-tick", "done");

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("sealed ledger must complete within one poll cycle without a settle")
            .expect("join");
        let outcome_value = outcome.lock().unwrap().take().expect("result stored");
        assert!(
            matches!(outcome_value, Ok(ImplementFlowRunOutcome::Completed { .. })),
            "expected Completed, got {outcome_value:?}"
        );
        let events = sink.events();
        assert!(events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::ImplementFlowCompleted(_))));
        assert!(events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::AcceptanceBundleReady(_))));
        assert!(!events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::HumanDecisionRequested(_))));
    }

    #[tokio::test]
    async fn sealed_ledger_with_undone_tickets_keeps_run_open_and_emits_fallback_card() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let session_id = implement_flow_session_id("brief-sealed");

        let probe = Arc::new(SwitchableProbe::new(false));
        let handle = ControlledHandle::new(&session_id);
        let mut round1 = settled_round(None);
        stamp_round(&mut round1, &session_id);
        let brief_id = "brief-sealed".to_string();
        round1.action = Some(Box::new(move |cwd| {
            // Sealed header but the ticket table still has a non-`done` row: must NOT complete.
            write_sealed_ledger_with_tickets(cwd, &brief_id, "running");
        }));
        handle.push_round(round1);

        let driver = Arc::new(ControlledDriver::new(vec![handle.clone()]));
        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(
            make_runner(tmp.path(), &repo, driver, Arc::clone(&sink))
                .with_active_subagent_probe(probe.clone()),
        );

        let outcome: Arc<StdMutex<Option<Result<ImplementFlowRunOutcome, ImplementFlowError>>>> =
            Arc::new(StdMutex::new(None));
        let task_outcome = Arc::clone(&outcome);
        let task_runner = Arc::clone(&runner);
        let task = tokio::spawn(async move {
            let result = task_runner
                .run_session(
                    "proj-1",
                    "brief-sealed",
                    ".scratch/brief-sealed/spec.md",
                    "panel/brief-sealed/integration",
                    "main",
                    &[],
                    ImplementFlowMode::Initial,
                )
                .await;
            *task_outcome.lock().unwrap() = Some(result);
        });

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            outcome.lock().unwrap().is_none(),
            "a sealed ledger with unfinished ticket rows must not complete the run"
        );
        assert!(!handle.dropped(), "no completion means no session teardown");
        let events = sink.events();
        assert!(!events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::ImplementFlowCompleted(_))));
        assert_eq!(
            events
                .iter()
                .filter(|ev| matches!(ev, WorkerEvent::HumanDecisionRequested(_)))
                .count(),
            1,
            "the still-open run must emit exactly one fallback pause card per pause"
        );

        // A later real exit leaves the run open (PausedForHuman), never Completed.
        handle.push_event(AgentTelemetryEvent::ProcessExited {
            session_id: session_id.clone(),
        });
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("run_session must finish after ProcessExited")
            .expect("join");
        let joined = outcome.lock().unwrap().take().expect("result stored");
        assert!(matches!(
            joined,
            Ok(ImplementFlowRunOutcome::PausedForHuman { .. })
        ));
    }

    fn wake_resolution(note: &str) -> AttentionResolution {
        AttentionResolution {
            card_id: "card-live-wake".to_string(),
            answer_to: Some(panel_protocol::HumanAskIdentity {
                session_id: "implement-flow-brief-wake".to_string(),
                ask_id: None,
            }),
            tier2_approval: None,
            resolution_kind: AttentionResolutionKind::Resolved,
            chosen_option_id: Some("Acknowledge & Resume".to_string()),
            open_question_answers: vec![],
            note: note.to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 1_732_000_000_000,
        }
    }

    #[test]
    fn build_live_commander_prompt_carries_decision_note_and_resume_contract() {
        let prompt = build_live_commander_prompt("brief-wake", &wake_resolution("Ship wave 2."));

        assert!(prompt.starts_with("/skill:pi-matt-implement-flow "));
        assert!(!prompt.starts_with("/skill:pi-matt-implement-flow\n"));
        assert!(prompt.contains(crate::stage2_grill_runner::MANDATORY_ZH_CN_PROMPT_RULE));
        assert!(prompt.contains("card-live-wake"), "must name the card id");
        assert!(prompt.contains("Acknowledge & Resume"));
        assert!(prompt.contains("Ship wave 2."), "must carry the note");
        assert!(prompt.contains(".scratch/brief-wake/spec.md"));
        assert!(prompt.contains(".pi/matt-implement/brief-wake/"));
        assert!(prompt.contains("ledger.md"));
        assert!(prompt.contains("state: complete"));
        assert!(prompt.contains("final: ready"));
    }

    #[test]
    fn build_live_commander_prompt_omits_empty_note_and_defaults_missing_choice() {
        let mut resolution = wake_resolution("   ");
        resolution.chosen_option_id = None;
        let prompt = build_live_commander_prompt("brief-wake", &resolution);

        assert!(!prompt.contains("Commander note:"), "empty note is dropped");
        assert!(prompt.contains("`continue`"));
    }

    #[test]
    fn build_prompts_format_custom_decision_without_option_name_or_note_duplication() {
        let mut resolution = wake_resolution("  Keep backward compat and skip migration.  ");
        resolution.chosen_option_id = Some(CARD_OPTION_CUSTOM_DECISION.to_string());

        let cold = build_implement_flow_prompt(
            "brief-wake",
            ".scratch/brief-wake/spec.md",
            "panel/brief-wake/integration",
            &ImplementFlowMode::ColdResume(Box::new(resolution.clone())),
        );
        let live = build_live_commander_prompt("brief-wake", &resolution);

        let expected = "Commander custom directive (card `card-live-wake`, instead of offered options): Keep backward compat and skip migration.";
        for prompt in [cold, live] {
            assert!(
                prompt.contains(expected),
                "missing custom directive line: {prompt}"
            );
            assert!(
                !prompt.contains(CARD_OPTION_CUSTOM_DECISION),
                "must not leak literal custom_decision: {prompt}"
            );
            assert!(
                !prompt.contains("Commander note:"),
                "must not duplicate note line: {prompt}"
            );
        }
    }

    #[test]
    fn all_implement_flow_prompts_start_with_the_explicit_skill_command() {
        let spec = ".scratch/brief-x/spec.md";
        let branch = "panel/brief-x/integration";
        let initial =
            build_implement_flow_prompt("brief-x", spec, branch, &ImplementFlowMode::Initial);
        let cold = build_implement_flow_prompt(
            "brief-x",
            spec,
            branch,
            &ImplementFlowMode::ColdResume(Box::new(wake_resolution("continue"))),
        );
        let rework = build_implement_flow_prompt(
            "brief-x",
            spec,
            branch,
            &ImplementFlowMode::Stage4Rework {
                feedback: "fix it".to_string(),
            },
        );
        for prompt in [initial, cold, rework] {
            assert!(
                prompt.starts_with("/skill:pi-matt-implement-flow "),
                "prompt must follow pi's /skill:<name> <args> ASCII space format: {prompt:?}"
            );
            assert!(
                !prompt.starts_with("/skill:pi-matt-implement-flow\n"),
                "newline after /skill:<name> prevents pi _expandSkillCommand expansion: {prompt:?}"
            );
            assert!(
                !prompt.starts_with("/pi-matt-implement-flow"),
                "bare slash name is not an RPC skill command: {prompt:?}"
            );
        }
    }

    // -- Ledger header parsing: the reader must understand the real seal -------------

    /// Verbatim header + ticket table of a sealed ledger produced by the ledger's only
    /// writer (`pi-matt-implement-flow/scripts/ledger.js build`, fixture run
    /// `fx`, 2026-12-17): `state: complete（封账 <ts>）` with CJK parens,
    /// `outcome: completed`, `final: ready (<shortRunId>)` with a runId suffix.
    /// Exact whole-value matching reads this as Running — which is what kept a finished
    /// run from ever reaching Stage 4.
    const REAL_SEALED_LEDGER: &str = "# fx — implement ledger\n\
        \n\
        state: complete（封账 2026-12-17 00:32:19）\n\
        outcome: completed\n\
        branch: feat/fx\n\
        branchBase: develop\n\
        baselineSha: c0544b81cba721b261a76d9c42f38560f5dfa943\n\
        spec: .scratch/fixturespec/spec.md\n\
        testCommand: `cargo test`\n\
        tracker: local\n\
        flow: reviewer=off, maxConcurrent=3\n\
        pr: none\n\
        final: ready (d60fcea5)\n\
        \n\
        | ticket | title | status | blockedBy | coderRunId | coderWorktree | branch | headSha | mergedIn | fixes | escalated |\n\
        |---|---|---|---|---|---|---|---|---|---|---|\n\
        | 01 | fixture | done | — | — | — | ticket-01(已删) | b71b216 | b71b216 | 0 | — |\n";

    /// Verbatim header of a sealed ledger produced by `ledger.js add close --outcome abandoned`
    /// followed by `ledger.js build` (fixture run `fx-abandoned`, 2026-12-17). The seal is real —
    /// `state: complete（封账 …）` — but the run was given up on and must never read as done.
    const REAL_ABANDONED_SEALED_LEDGER: &str = "# fx-abandoned — implement ledger\n\
        \n\
        state: complete（封账 2026-12-17 00:32:21）\n\
        outcome: abandoned\n\
        branch: feat/fx2\n\
        branchBase: develop\n\
        baselineSha: b71b216c1583d78584fe99434209ed14b8473d23\n\
        spec: .scratch/fixturespec/spec.md\n\
        testCommand: `cargo test`\n\
        tracker: local\n\
        flow: reviewer=off, maxConcurrent=3\n\
        pr: none\n\
        final: none\n\
        \n\
        | ticket | title | status | blockedBy | coderRunId | coderWorktree | branch | headSha | mergedIn | fixes | escalated |\n\
        |---|---|---|---|---|---|---|---|---|---|---|\n\
        | 01 | fixture | open | — | — | — | — | — | — | 0 | — |\n";

    fn write_ledger(dir: &Path, brief_id: &str, ledger: &str) -> std::path::PathBuf {
        let flow_dir = dir.join(".pi/matt-implement").join(brief_id);
        std::fs::create_dir_all(&flow_dir).expect("flow dir");
        std::fs::write(flow_dir.join("ledger.md"), ledger).expect("ledger.md");
        flow_dir
    }

    #[test]
    fn header_token_stops_at_ledger_decorations() {
        // The writer decorates facts with human context; the token is the machine fact.
        assert_eq!(
            header_token("complete（封账 2026-12-17 00:32:19）"),
            "complete"
        );
        assert_eq!(header_token("ready (d60fcea5)"), "ready");
        assert_eq!(header_token("Complete（封账 …）"), "Complete");
        assert_eq!(header_token("`running`"), "running");
        // Old format without decoration must pass through unchanged.
        assert_eq!(header_token("complete"), "complete");
        // Verdicts that merely start with `ready` keep their whole token — the real
        // verdict set is ready / ready_with_fixes / not_ready (ledger-core.js).
        assert_eq!(
            header_token("ready_with_fixes (abc12345)"),
            "ready_with_fixes"
        );
        assert_eq!(header_token("not_ready (abc12345)"), "not_ready");
        // Empty and missing values degrade to an empty token.
        assert_eq!(header_token(""), "");
        assert_eq!(header_token("   "), "");
    }

    #[test]
    fn real_sealed_ledger_reads_complete() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let flow_dir = write_ledger(tmp.path(), "brief-real-seal", REAL_SEALED_LEDGER);
        let sanitizer = Sanitizer::new(SanitizerConfig::new(tmp.path(), tmp.path()));

        let snapshot =
            read_ledger_snapshot(&flow_dir, "brief-real-seal", "feat/fx", "", &sanitizer)
                .expect("read ledger")
                .expect("some snapshot");

        assert_eq!(snapshot.state, ImplementFlowRunState::Complete);
        assert_eq!(
            snapshot.final_review_status.as_deref(),
            Some("ready (d60fcea5)")
        );
        assert_eq!(snapshot.tickets.len(), 1, "the ticket table still parses");
        assert_eq!(snapshot.tickets[0].status, "done");
        assert!(
            is_ledger_complete(&snapshot),
            "a real sealed ledger is a finished run: {snapshot:?}"
        );
    }

    #[test]
    fn real_sealed_ledger_state_is_case_insensitive_on_first_token() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ledger = REAL_SEALED_LEDGER.replace(
            "state: complete（封账 2026-12-17 00:32:19）",
            "state: COMPLETE（封账 2026-12-17 00:32:19）",
        );
        let flow_dir = write_ledger(tmp.path(), "brief-real-seal-upper", &ledger);
        let sanitizer = Sanitizer::new(SanitizerConfig::new(tmp.path(), tmp.path()));

        let snapshot = read_ledger_snapshot(
            &flow_dir,
            "brief-real-seal-upper",
            "feat/fx",
            "",
            &sanitizer,
        )
        .expect("read ledger")
        .expect("some snapshot");

        assert_eq!(snapshot.state, ImplementFlowRunState::Complete);
    }

    #[test]
    fn real_abandoned_seal_never_reads_complete() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let flow_dir = write_ledger(tmp.path(), "brief-abandoned", REAL_ABANDONED_SEALED_LEDGER);
        let sanitizer = Sanitizer::new(SanitizerConfig::new(tmp.path(), tmp.path()));

        let snapshot =
            read_ledger_snapshot(&flow_dir, "brief-abandoned", "feat/fx2", "", &sanitizer)
                .expect("read ledger")
                .expect("some snapshot");

        assert_ne!(snapshot.state, ImplementFlowRunState::Complete);
        assert!(
            !is_ledger_complete(&snapshot),
            "an abandoned run is not delivered: {snapshot:?}"
        );
    }

    #[test]
    fn outcome_unknown_from_old_records_does_not_affect_parsing() {
        // Pre-outcome ledgers render `outcome: unknown（旧记录未记录结果）` after re-seal;
        // anomalous outcome values must not disturb state / final determination.
        let tmp = tempfile::tempdir().expect("tempdir");
        let ledger = REAL_SEALED_LEDGER
            .replace("outcome: completed", "outcome: unknown（旧记录未记录结果）");
        let flow_dir = write_ledger(tmp.path(), "brief-unknown-outcome", &ledger);
        let sanitizer = Sanitizer::new(SanitizerConfig::new(tmp.path(), tmp.path()));

        let snapshot = read_ledger_snapshot(
            &flow_dir,
            "brief-unknown-outcome",
            "feat/fx",
            "",
            &sanitizer,
        )
        .expect("read ledger")
        .expect("some snapshot");

        assert_eq!(snapshot.state, ImplementFlowRunState::Complete);
        assert!(is_ledger_complete(&snapshot));
    }

    #[test]
    fn not_ready_verdict_on_sealed_ledger_is_not_complete() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ledger =
            REAL_SEALED_LEDGER.replace("final: ready (d60fcea5)", "final: not_ready (d60fcea5)");
        let flow_dir = write_ledger(tmp.path(), "brief-not-ready", &ledger);
        let sanitizer = Sanitizer::new(SanitizerConfig::new(tmp.path(), tmp.path()));

        let snapshot =
            read_ledger_snapshot(&flow_dir, "brief-not-ready", "feat/fx", "", &sanitizer)
                .expect("read ledger")
                .expect("some snapshot");

        assert!(
            !is_ledger_complete(&snapshot),
            "not_ready fails the final gate: {snapshot:?}"
        );
    }

    #[test]
    fn old_format_unsealed_ledger_still_reads_running() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let flow_dir = write_ledger(
            tmp.path(),
            "brief-old",
            "---\nstate: running\nfinal: none\n---\n",
        );
        let sanitizer = Sanitizer::new(SanitizerConfig::new(tmp.path(), tmp.path()));

        let snapshot = read_ledger_snapshot(&flow_dir, "brief-old", "feat/fx", "", &sanitizer)
            .expect("read ledger")
            .expect("some snapshot");

        assert_eq!(snapshot.state, ImplementFlowRunState::Running);
        assert!(!is_ledger_complete(&snapshot));
    }

    #[tokio::test]
    async fn acceptance_self_repair_fixes_red_gate_on_live_session_then_emits_green_bundle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        init_repo(&repo);
        let integration_branch = "panel/brief-repair/integration";
        let session_id = implement_flow_session_id("brief-repair");

        let handle = ControlledHandle::new(&session_id);
        let mut round1 = ControlledRound {
            action: Some(Box::new(|cwd| {
                let flow_dir = cwd.join(".pi/matt-implement/brief-repair");
                std::fs::create_dir_all(&flow_dir).unwrap();
                std::fs::write(
                    flow_dir.join("ledger.md"),
                    "---\nstate: complete\nfinal: ready (run1)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                )
                .unwrap();
                std::fs::write(cwd.join("impl.txt"), "v1\n").unwrap();
                git_out(cwd, &["add", "impl.txt"]);
                git_out(cwd, &["commit", "-m", "initial impl"]);
            })),
            events: vec![AgentTelemetryEvent::SessionSettled {
                session_id: String::new(),
                aborted: false,
            }],
        };
        stamp_round(&mut round1, &session_id);
        let mut round2 = ControlledRound {
            action: Some(Box::new(|cwd| {
                std::fs::write(cwd.join("acceptance.ok"), "ok\n").unwrap();
                git_out(cwd, &["add", "acceptance.ok"]);
                git_out(cwd, &["commit", "-m", "fix acceptance"]);
                let flow_dir = cwd.join(".pi/matt-implement/brief-repair");
                std::fs::write(
                    flow_dir.join("ledger.md"),
                    "---\nstate: complete\nfinal: ready (r2)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                )
                .unwrap();
            })),
            events: vec![AgentTelemetryEvent::SessionSettled {
                session_id: String::new(),
                aborted: false,
            }],
        };
        stamp_round(&mut round2, &session_id);
        handle.push_round(round1);
        handle.push_round(round2);

        let driver = Arc::new(ControlledDriver::new(vec![handle.clone()]));
        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(dir.path(), &repo, driver.clone(), Arc::clone(&sink))
            .with_ledger_poll_interval(Duration::from_millis(5))
            .with_agent_turn_timeout(Duration::from_secs(5))
            .with_max_acceptance_fix_attempts(2);

        let integration_wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-repair", "main", None)
            .await
            .expect("prepare integration worktree");
        let spec_path = integration_wt.join(".scratch/brief-repair/spec.md");
        std::fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
        std::fs::write(&spec_path, "# Spec\n").unwrap();

        let outcome = runner
            .run_session(
                "proj-1",
                "brief-repair",
                spec_path.to_str().unwrap(),
                integration_branch,
                "main",
                &["test -f acceptance.ok".to_string()],
                ImplementFlowMode::Initial,
            )
            .await
            .expect("run_session");

        match outcome {
            ImplementFlowRunOutcome::Completed { bundle, .. } => {
                let bundle = bundle.expect("bundle");
                assert!(bundle.global_verify_report.passed);
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        // Only 1 session was spawned (live in-place repair!).
        let prompts = handle.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("test -f acceptance.ok"));
        let steered = handle.steered_prompts();
        assert_eq!(
            steered.len(),
            1,
            "the acceptance-repair prompt must be steered, not a plain prompt"
        );
        assert!(steered[0].contains("test -f acceptance.ok"));
        assert!(
            !prompts[0].contains("test -f acceptance.ok"),
            "the initial prompt must stay a fresh plain prompt"
        );

        // Verify coarse gate sequence: Checking(0/2) -> Repairing(1/2) -> Checking(1/2).
        let gate_events: Vec<AcceptanceGateStatus> = sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                WorkerEvent::ImplementFlowLedgerUpdated(u) => u.snapshot.acceptance_gate,
                _ => None,
            })
            .collect();
        assert_eq!(
            gate_events,
            vec![
                AcceptanceGateStatus {
                    phase: AcceptanceGatePhase::Checking,
                    repair_attempt: 0,
                    max_repair_attempts: 2,
                },
                AcceptanceGateStatus {
                    phase: AcceptanceGatePhase::Repairing,
                    repair_attempt: 1,
                    max_repair_attempts: 2,
                },
                AcceptanceGateStatus {
                    phase: AcceptanceGatePhase::Checking,
                    repair_attempt: 1,
                    max_repair_attempts: 2,
                },
            ]
        );
        let completed_count = sink
            .events()
            .iter()
            .filter(|e| matches!(e, WorkerEvent::ImplementFlowCompleted(_)))
            .count();
        assert_eq!(completed_count, 1);
    }

    #[tokio::test]
    async fn acceptance_self_repair_circuit_breaker_and_rework_reset() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        init_repo(&repo);
        let integration_branch = "panel/brief-cb/integration";
        let session_id = implement_flow_session_id("brief-cb");

        let handle1 = ControlledHandle::new(&session_id);
        let mut r1 = ControlledRound {
            action: Some(Box::new(|cwd| {
                let flow_dir = cwd.join(".pi/matt-implement/brief-cb");
                std::fs::create_dir_all(&flow_dir).unwrap();
                std::fs::write(
                    flow_dir.join("ledger.md"),
                    "---\nstate: complete\nfinal: ready (r1)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                )
                .unwrap();
            })),
            events: vec![AgentTelemetryEvent::SessionSettled {
                session_id: String::new(),
                aborted: false,
            }],
        };
        stamp_round(&mut r1, &session_id);
        let mut r2 = ControlledRound {
            action: Some(Box::new(|cwd| {
                std::fs::write(cwd.join("attempt1.txt"), "1\n").unwrap();
                git_out(cwd, &["add", "attempt1.txt"]);
                git_out(cwd, &["commit", "-m", "attempt 1"]);
                let flow_dir = cwd.join(".pi/matt-implement/brief-cb");
                std::fs::write(
                    flow_dir.join("ledger.md"),
                    "---\nstate: complete\nfinal: ready (r2)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                )
                .unwrap();
            })),
            events: vec![AgentTelemetryEvent::SessionSettled {
                session_id: String::new(),
                aborted: false,
            }],
        };
        stamp_round(&mut r2, &session_id);
        handle1.push_round(r1);
        handle1.push_round(r2);

        let handle2 = ControlledHandle::new(&session_id);
        let mut r_rework = ControlledRound {
            action: Some(Box::new(|cwd| {
                let flow_dir = cwd.join(".pi/matt-implement/brief-cb");
                let lg = std::fs::read_to_string(flow_dir.join("ledger.md")).unwrap();
                assert!(
                    lg.contains("state: running"),
                    "rework must unseal ledger: {lg}"
                );
                assert!(lg.contains("final: none"), "rework must reset final: {lg}");
                std::fs::write(cwd.join("rework.txt"), "reworked\n").unwrap();
                git_out(cwd, &["add", "rework.txt"]);
                git_out(cwd, &["commit", "-m", "rework commit"]);
                std::fs::write(
                    flow_dir.join("ledger.md"),
                    "---\nstate: complete\nfinal: ready (r3)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                )
                .unwrap();
                std::fs::create_dir_all(cwd.join(".scratch/brief-cb")).unwrap();
                std::fs::write(
                    cwd.join(".scratch/brief-cb/acceptance-guide.md"),
                    "## 模块：返工\n- [ ] 验收通过\n",
                )
                .unwrap();
            })),
            events: vec![AgentTelemetryEvent::SessionSettled {
                session_id: String::new(),
                aborted: false,
            }],
        };
        stamp_round(&mut r_rework, &session_id);
        handle2.push_round(r_rework);

        let driver = Arc::new(ControlledDriver::new(vec![handle1, handle2]));
        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(dir.path(), &repo, driver, Arc::clone(&sink))
            .with_ledger_poll_interval(Duration::from_millis(5))
            .with_agent_turn_timeout(Duration::from_secs(5))
            .with_max_acceptance_fix_attempts(1);

        let integration_wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-cb", "main", None)
            .await
            .expect("prepare integration worktree");
        let spec_path = integration_wt.join(".scratch/brief-cb/spec.md");
        std::fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
        std::fs::write(&spec_path, "# Spec\n").unwrap();

        let outcome = runner
            .run_session(
                "proj-1",
                "brief-cb",
                spec_path.to_str().unwrap(),
                integration_branch,
                "main",
                &["false".to_string()],
                ImplementFlowMode::Initial,
            )
            .await
            .expect("run_session");

        match outcome {
            ImplementFlowRunOutcome::Completed { bundle, .. } => {
                let bundle = bundle.expect("red bundle");
                assert!(!bundle.global_verify_report.passed);
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        let flow_dir = integration_wt.join(".pi/matt-implement/brief-cb");
        assert_eq!(load_acceptance_repair_state(&flow_dir).repair_attempt, 1);

        let rework_outcome = runner
            .run_session(
                "proj-1",
                "brief-cb",
                spec_path.to_str().unwrap(),
                integration_branch,
                "main",
                &["true".to_string()],
                ImplementFlowMode::Stage4Rework {
                    feedback: "rework".to_string(),
                },
            )
            .await
            .expect("rework");
        assert!(
            matches!(rework_outcome, ImplementFlowRunOutcome::Completed { .. }),
            "a committed rework lands and completes: {rework_outcome:?}"
        );
        assert_eq!(load_acceptance_repair_state(&flow_dir).repair_attempt, 0);
    }

    #[tokio::test]
    async fn stage4_rework_waits_for_new_commit_instead_of_completing_from_stale_sealed_ledger() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        init_repo(&repo);
        let integration_branch = "panel/brief-rework/integration";
        let session_id = implement_flow_session_id("brief-rework");

        // First rework round: the agent only explores and settles without a new commit.
        let handle1 = ControlledHandle::new(&session_id);
        let mut r1 = settled_round(Some("explored only, no commit yet"));
        r1.events.push(AgentTelemetryEvent::ProcessExited {
            session_id: String::new(),
        });
        stamp_round(&mut r1, &session_id);
        handle1.push_round(r1);

        // Second rework round: a new commit lands, then the turn settles.
        let handle2 = ControlledHandle::new(&session_id);
        let mut r2 = ControlledRound {
            action: Some(Box::new(|cwd| {
                std::fs::write(cwd.join("rework.txt"), "reworked\n").unwrap();
                git_out(cwd, &["add", "rework.txt"]);
                git_out(cwd, &["commit", "-m", "fix: address stage4 review"]);
                write_sealed_ledger_with_tickets(cwd, "brief-rework", "done");
                std::fs::create_dir_all(cwd.join(".scratch/brief-rework")).unwrap();
                std::fs::write(
                    cwd.join(".scratch/brief-rework/acceptance-guide.md"),
                    "## 模块：返工\n- [ ] rework.txt 已提交\n",
                )
                .unwrap();
            })),
            events: vec![
                AgentTelemetryEvent::SessionEnded {
                    session_id: String::new(),
                    will_retry: false,
                    last_assistant_message: Some("addressed feedback".to_string()),
                },
                AgentTelemetryEvent::SessionSettled {
                    session_id: String::new(),
                    aborted: false,
                },
            ],
        };
        stamp_round(&mut r2, &session_id);
        handle2.push_round(r2);

        let driver = Arc::new(ControlledDriver::new(vec![handle1, handle2]));
        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(dir.path(), &repo, driver, Arc::clone(&sink))
            .with_ledger_poll_interval(Duration::from_millis(5))
            .with_agent_turn_timeout(Duration::from_secs(5));

        let integration_wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-rework", "main", None)
            .await
            .expect("integration worktree");
        write_sealed_ledger_with_tickets(&integration_wt, "brief-rework", "done");
        let spec_path = integration_wt.join(".scratch/brief-rework/spec.md");
        std::fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
        std::fs::write(&spec_path, "# Spec\n").unwrap();
        let head_before = runner
            .integration_head(integration_branch)
            .await
            .expect("head before");

        let paused = runner
            .run_session(
                "proj-1",
                "brief-rework",
                spec_path.to_str().unwrap(),
                integration_branch,
                "main",
                &["test -f rework.txt".to_string()],
                ImplementFlowMode::Stage4Rework {
                    feedback: "make the rework change".to_string(),
                },
            )
            .await
            .expect("first rework run");
        assert!(
            matches!(paused, ImplementFlowRunOutcome::PausedForHuman { .. }),
            "a stale sealed ledger at the unchanged head must pause, not complete: {paused:?}"
        );
        assert_eq!(
            runner.integration_head(integration_branch).await.unwrap(),
            head_before,
            "no commit means the head is unchanged"
        );
        assert!(
            !runner.stage4_offered("proj-1", "brief-rework"),
            "a paused rework must not record a Stage 4 offer"
        );
        let events = sink.events();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, WorkerEvent::HumanDecisionRequested(_))),
            "the settle without a new commit must surface the fallback pause card"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, WorkerEvent::ImplementFlowCompleted(_))),
            "stale sealed ledger must not emit ImplementFlowCompleted"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, WorkerEvent::AcceptanceBundleReady(_))),
            "stale sealed ledger must not re-offer a bundle for the unchanged head"
        );

        let completed = runner
            .run_session(
                "proj-1",
                "brief-rework",
                spec_path.to_str().unwrap(),
                integration_branch,
                "main",
                &["test -f rework.txt".to_string()],
                ImplementFlowMode::Stage4Rework {
                    feedback: "make the rework change".to_string(),
                },
            )
            .await
            .expect("second rework run");
        let (head_after, bundle) = match completed {
            ImplementFlowRunOutcome::Completed {
                head_commit_sha,
                bundle,
                ..
            } => (head_commit_sha, bundle.expect("rework bundle")),
            other => panic!("expected Completed after a new commit, got {other:?}"),
        };
        assert_ne!(
            head_after, head_before,
            "the rework commit must advance HEAD"
        );
        assert_eq!(bundle.head_commit_sha, head_after);
        assert!(bundle.global_verify_report.passed);
        assert!(runner.stage4_offered("proj-1", "brief-rework"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_checkout_frees_the_path_when_leftovers_cannot_be_deleted() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        let runner = make_runner(tmp.path(), &repo, driver, Arc::clone(&sink));
        let git = runner.git();

        let checkout = tmp.path().join("brief-leftover-acceptance");
        let locked = checkout.join("locked");
        std::fs::create_dir_all(&locked).expect("locked dir");
        std::fs::write(locked.join("cache"), "root-owned-like").expect("cache file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
            .expect("lock dir");

        ImplementFlowRunner::remove_checkout(&git, &checkout).await;
        assert!(
            !checkout.exists(),
            "unremovable checkout must be moved aside so the path is reusable"
        );

        // Restore write permission on any moved-aside leftover so tempdir cleanup succeeds.
        if let Ok(entries) = std::fs::read_dir(tmp.path()) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name
                    .to_string_lossy()
                    .starts_with(".stale-brief-leftover-acceptance-")
                {
                    let stale_locked = entry.path().join("locked");
                    let _ = std::fs::set_permissions(
                        &stale_locked,
                        std::fs::Permissions::from_mode(0o755),
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn complete_sealed_run_triggers_cold_resume_repair_when_unoffered_and_red() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        init_repo(&repo);
        let session_id = implement_flow_session_id("brief-cold");

        let handle = ControlledHandle::new(&session_id);
        let mut r_cold = ControlledRound {
            action: Some(Box::new(|cwd| {
                std::fs::write(cwd.join("repaired.ok"), "yes\n").unwrap();
                git_out(cwd, &["add", "repaired.ok"]);
                git_out(cwd, &["commit", "-m", "cold resume fix"]);
                let flow_dir = cwd.join(".pi/matt-implement/brief-cold");
                std::fs::write(
                    flow_dir.join("ledger.md"),
                    "---\nstate: complete\nfinal: ready (r2)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                )
                .unwrap();
                std::fs::create_dir_all(cwd.join(".scratch/brief-cold")).unwrap();
                std::fs::write(
                    cwd.join(".scratch/brief-cold/acceptance-guide.md"),
                    "## 模块：冷启动修复\n- [ ] repaired.ok 存在 —— 执行 `test -f repaired.ok`\n",
                )
                .unwrap();
            })),
            events: vec![AgentTelemetryEvent::SessionSettled {
                session_id: String::new(),
                aborted: false,
            }],
        };
        stamp_round(&mut r_cold, &session_id);
        handle.push_round(r_cold);

        let driver = Arc::new(ControlledDriver::new(vec![handle]));
        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(dir.path(), &repo, driver.clone(), Arc::clone(&sink))
            .with_ledger_poll_interval(Duration::from_millis(5))
            .with_agent_turn_timeout(Duration::from_secs(5))
            .with_max_acceptance_fix_attempts(2);

        let integration_wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", "brief-cold", "main", None)
            .await
            .expect("prepare integration worktree");
        let flow_dir = integration_wt.join(".pi/matt-implement/brief-cold");
        std::fs::create_dir_all(&flow_dir).unwrap();
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: complete\nfinal: ready (r1)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
        )
        .unwrap();

        let outcome = runner
            .complete_sealed_run(
                "proj-1",
                "brief-cold",
                "main",
                &["test -f repaired.ok".to_string()],
            )
            .await
            .expect("complete_sealed_run")
            .expect("some outcome");
        assert!(outcome.bundle.expect("bundle").global_verify_report.passed);
    }

    #[test]
    fn acceptance_guide_reads_via_scratch_symlink_and_head_caps_utf8() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let wt = dir.path().join("wt");
        let brief_id = "brief-guide";
        let real_scratch = repo.join(".scratch").join(brief_id);
        let flow_dir = wt.join(".pi/matt-implement").join(brief_id);
        std::fs::create_dir_all(&real_scratch).unwrap();
        std::fs::create_dir_all(&flow_dir).unwrap();
        std::os::unix::fs::symlink(repo.join(".scratch"), wt.join(".scratch")).unwrap();

        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | doing |\n",
        )
        .unwrap();
        std::fs::write(flow_dir.join("notes.md"), "some notes").unwrap();
        std::fs::write(real_scratch.join("acceptance.md"), "do not fallback").unwrap();

        let sanitizer = Sanitizer::new(SanitizerConfig::new(repo.clone(), dir.path()));
        // Missing acceptance-guide.md must return empty string (no fallback).
        let snap = read_ledger_snapshot(
            &flow_dir,
            brief_id,
            "panel/brief-guide/integration",
            "",
            &sanitizer,
        )
        .unwrap()
        .unwrap();
        assert_eq!(snap.acceptance_guide_excerpt, "");

        // Whitespace-only guide also returns empty string.
        std::fs::write(real_scratch.join("acceptance-guide.md"), "   \n\t\n").unwrap();
        let snap_ws = read_ledger_snapshot(
            &flow_dir,
            brief_id,
            "panel/brief-guide/integration",
            "",
            &sanitizer,
        )
        .unwrap()
        .unwrap();
        assert_eq!(snap_ws.acceptance_guide_excerpt, "");

        // Oversized multi-byte UTF-8 content is safely head-capped <= 16 KB with notice.
        let mut big = String::new();
        for i in 0..400 {
            big.push_str(&format!("- [ ] 功能点 {i} —— 验证中文多字节字符截断边界\n"));
        }
        assert!(big.len() > MAX_ACCEPTANCE_GUIDE_BYTES);
        std::fs::write(real_scratch.join("acceptance-guide.md"), &big).unwrap();
        let snap_big = read_ledger_snapshot(
            &flow_dir,
            brief_id,
            "panel/brief-guide/integration",
            "",
            &sanitizer,
        )
        .unwrap()
        .unwrap();
        assert!(snap_big.acceptance_guide_excerpt.len() <= MAX_ACCEPTANCE_GUIDE_BYTES);
        assert!(snap_big
            .acceptance_guide_excerpt
            .contains("超出 16 KB 已截断"));
        assert!(snap_big
            .acceptance_guide_excerpt
            .contains(".scratch/brief-guide/acceptance-guide.md"));
        assert!(snap_big
            .acceptance_guide_excerpt
            .starts_with("- [ ] 功能点 0"));
    }

    #[test]
    fn sanitizer_exempts_acceptance_guide_while_scrubbing_notes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let wt = dir.path().join("wt");
        let brief_id = "brief-san";
        let scratch = wt.join(".scratch").join(brief_id);
        let flow_dir = wt.join(".pi/matt-implement").join(brief_id);
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(&flow_dir).unwrap();

        let mut cfg = SanitizerConfig::new(repo.clone(), dir.path());
        cfg.enabled = true;
        let sanitizer = Sanitizer::new(cfg);

        let mut guide =
            String::from("## 模块：本机验收\n- [ ] 打开 http://127.0.0.1:8080\n```sh\n");
        for i in 0..30 {
            guide.push_str(&format!("echo \"step {i} path={}\"\n", repo.display()));
        }
        guide.push_str("```\n");
        std::fs::write(scratch.join("acceptance-guide.md"), &guide).unwrap();
        std::fs::write(
            flow_dir.join("notes.md"),
            format!("repo is at {}", repo.display()),
        )
        .unwrap();
        std::fs::write(flow_dir.join("ledger.md"), "---\nstate: running\n---\n").unwrap();

        let mut snap = read_ledger_snapshot(
            &flow_dir,
            brief_id,
            "panel/brief-san/integration",
            "",
            &sanitizer,
        )
        .unwrap()
        .unwrap();
        assert_eq!(snap.acceptance_guide_excerpt, guide);
        assert!(snap.notes_excerpt.contains("<REPO_ROOT>"));
        scrub_ledger_snapshot_preserving_guide(&sanitizer, &mut snap)
            .expect("must not block guide");
        assert_eq!(snap.acceptance_guide_excerpt, guide);
        assert!(snap.notes_excerpt.contains("<REPO_ROOT>"));
    }

    #[test]
    fn unseal_flow_ledger_respects_requires_final_review_and_guide_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let flow_dir = dir.path().join("flow");
        std::fs::create_dir_all(&flow_dir).unwrap();

        let events = concat!(
            "{\"seq\":1,\"type\":\"ticket\",\"ticket\":\"01\"}\n",
            "{\"seq\":2,\"type\":\"final\",\"payload\":{\"finalVerdict\":\"ready\"}}\n",
            "{\"seq\":3,\"type\":\"close\",\"outcome\":\"completed\"}\n"
        );
        let ledger = "---\nstate: complete（封账 2026-12-22 09:00:00）\nfinal: ready (abc123)\noutcome: completed\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n";

        // GuideOnly preserves `final` event & header line.
        std::fs::write(flow_dir.join("events.jsonl"), events).unwrap();
        std::fs::write(flow_dir.join("ledger.md"), ledger).unwrap();
        unseal_flow_ledger(&flow_dir, UnsealLevel::GuideOnly).unwrap();
        let ev_go = std::fs::read_to_string(flow_dir.join("events.jsonl")).unwrap();
        assert!(!ev_go.contains("\"type\":\"close\""));
        assert!(ev_go.contains("\"type\":\"final\""));
        let lg_go = std::fs::read_to_string(flow_dir.join("ledger.md")).unwrap();
        assert!(lg_go.contains("state: running"));
        assert!(lg_go.contains("final: ready (abc123)"));
        assert!(!lg_go.contains("outcome:"));

        // RequiresFinalReview strips both `close` and `final` and resets `final: none`.
        std::fs::write(flow_dir.join("events.jsonl"), events).unwrap();
        std::fs::write(flow_dir.join("ledger.md"), ledger).unwrap();
        unseal_flow_ledger(&flow_dir, UnsealLevel::RequiresFinalReview).unwrap();
        let ev_fr = std::fs::read_to_string(flow_dir.join("events.jsonl")).unwrap();
        assert!(!ev_fr.contains("\"type\":\"close\""));
        assert!(!ev_fr.contains("\"type\":\"final\""));
        assert!(ev_fr.contains("\"type\":\"ticket\""));
        let lg_fr = std::fs::read_to_string(flow_dir.join("ledger.md")).unwrap();
        assert!(lg_fr.contains("state: running"));
        assert!(lg_fr.contains("final: none"));
        assert!(!lg_fr.contains("outcome:"));
    }

    #[test]
    fn all_implement_flow_prompts_embed_acceptance_guide_format_rule() {
        let resolution = wake_resolution("");
        let report = VerifyReport {
            ticket_id: None,
            phase: VerifyPhase::GlobalAcceptance,
            passed: false,
            results: vec![],
            ran_at_ms: 0,
        };
        let sanitizer = Sanitizer::new(SanitizerConfig::new("/tmp/repo", "/tmp/home"));
        let prompts = vec![
            build_implement_flow_prompt(
                "b1",
                ".scratch/b1/spec.md",
                "panel/b1/integration",
                &ImplementFlowMode::Initial,
            ),
            build_implement_flow_prompt(
                "b1",
                ".scratch/b1/spec.md",
                "panel/b1/integration",
                &ImplementFlowMode::ColdResume(Box::new(resolution.clone())),
            ),
            build_implement_flow_prompt(
                "b1",
                ".scratch/b1/spec.md",
                "panel/b1/integration",
                &ImplementFlowMode::Stage4Rework {
                    feedback: "fix".to_string(),
                },
            ),
            build_live_commander_prompt("b1", &resolution),
            build_acceptance_repair_prompt("b1", "panel/b1/integration", &report, 1, 2, &sanitizer),
            build_acceptance_guide_nudge_prompt("b1", "panel/b1/integration"),
        ];
        for prompt in prompts {
            assert!(
                prompt.contains(".scratch/b1/acceptance-guide.md"),
                "{prompt}"
            );
            assert!(prompt.contains("## <模块名>"), "{prompt}");
            assert!(prompt.contains("- [ ]"), "{prompt}");
            assert!(
                prompt.contains("Do NOT write a top-level `#` heading"),
                "{prompt}"
            );
        }
    }

    #[tokio::test]
    async fn complete_sealed_run_nudge_guide_only_once_and_reuses_passed_head() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        init_repo(&repo);
        let brief_id = "brief-nudge";
        let session_id = implement_flow_session_id(brief_id);

        // Nudge round intentionally does NOT write acceptance-guide.md (verifies non-blocking!).
        let handle = ControlledHandle::new(&session_id);
        let mut r_nudge = ControlledRound {
            action: Some(Box::new(|cwd| {
                let flow_dir = cwd.join(".pi/matt-implement/brief-nudge");
                // Confirm GuideOnly unseal preserved final: ready before re-sealing.
                let lg = std::fs::read_to_string(flow_dir.join("ledger.md")).unwrap();
                assert!(lg.contains("state: running"), "{lg}");
                assert!(lg.contains("final: ready (r1)"), "{lg}");
                std::fs::write(
                    flow_dir.join("ledger.md"),
                    "---\nstate: complete\nfinal: ready (r1)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                )
                .unwrap();
            })),
            events: vec![AgentTelemetryEvent::SessionSettled {
                session_id: String::new(),
                aborted: false,
            }],
        };
        stamp_round(&mut r_nudge, &session_id);
        handle.push_round(r_nudge);

        let driver = Arc::new(ControlledDriver::new(vec![handle]));
        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(dir.path(), &repo, driver.clone(), Arc::clone(&sink))
            .with_ledger_poll_interval(Duration::from_millis(5))
            .with_agent_turn_timeout(Duration::from_secs(5))
            .with_max_acceptance_fix_attempts(2);

        let integration_wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", brief_id, "main", None)
            .await
            .expect("prepare integration worktree");
        let flow_dir = integration_wt.join(".pi/matt-implement").join(brief_id);
        std::fs::create_dir_all(&flow_dir).unwrap();
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: complete\nfinal: ready (r1)\noutcome: completed\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
        )
        .unwrap();

        let count_file = dir.path().join("cmd_count");
        let cmd = format!("echo x >> '{}' && test -f src/lib.rs", count_file.display(),);
        let outcome = runner
            .complete_sealed_run("proj-1", brief_id, "main", &[cmd])
            .await
            .expect("complete_sealed_run")
            .expect("some outcome");
        assert!(outcome.bundle.expect("bundle").global_verify_report.passed);
        // Command ran exactly ONCE (cached on head SHA across GuideOnly nudge).
        let runs = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(
            runs.lines().count(),
            1,
            "global cmd should not re-run: {runs}"
        );
        let state = load_acceptance_repair_state(&flow_dir);
        assert!(state.guide_nudge_attempted);
        assert_eq!(state.repair_attempt, 0);
    }

    #[tokio::test]
    async fn complete_sealed_run_reemits_guide_without_spawning_when_stage4_offered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        init_repo(&repo);
        let brief_id = "brief-offered";

        let driver = Arc::new(ControlledDriver::new(vec![]));
        let sink = Arc::new(RecordingSink::default());
        let runner = make_runner(dir.path(), &repo, driver.clone(), Arc::clone(&sink));

        let integration_wt = runner
            .worktrees
            .ensure_integration_worktree("proj-1", brief_id, "main", None)
            .await
            .expect("prepare integration worktree");
        let flow_dir = integration_wt.join(".pi/matt-implement").join(brief_id);
        let scratch = integration_wt.join(".scratch").join(brief_id);
        std::fs::create_dir_all(&flow_dir).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: complete\nfinal: ready (r1)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
        )
        .unwrap();
        std::fs::write(
            scratch.join("acceptance-guide.md"),
            "## 模块：存量需求\n- [ ] 直接回填 —— 无须唤醒会话\n",
        )
        .unwrap();
        runner
            .record_stage4_offer("proj-1", brief_id, "deadbeef")
            .unwrap();

        let outcome = runner
            .complete_sealed_run("proj-1", brief_id, "main", &[])
            .await
            .expect("complete_sealed_run")
            .expect("some outcome");
        assert!(outcome.bundle.is_none());
        assert_eq!(
            outcome.snapshot.acceptance_guide_excerpt,
            "## 模块：存量需求\n- [ ] 直接回填 —— 无须唤醒会话\n"
        );
    }

    struct SilentSession {
        events: broadcast::Sender<AgentTelemetryEvent>,
    }

    impl SilentSession {
        fn pair() -> (
            Arc<Mutex<Box<dyn ManagedAgentSession>>>,
            broadcast::Sender<AgentTelemetryEvent>,
        ) {
            let (events, _) = broadcast::channel(32);
            let tx = events.clone();
            (Arc::new(Mutex::new(Box::new(Self { events }))), tx)
        }
    }

    #[async_trait::async_trait]
    impl ManagedAgentSession for SilentSession {
        async fn send_prompt(&mut self, _message: &str) -> Result<(), DriverError> {
            Ok(())
        }

        async fn inject_feedback(&mut self, _message: &str) -> Result<(), DriverError> {
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
            self.events.subscribe()
        }

        fn subscribe_diagnostics(&self) -> broadcast::Receiver<AgentDiagnostic> {
            let (_, rx) = broadcast::channel(1);
            rx
        }
    }

    fn ledger_updates(sink: &RecordingSink) -> Vec<ImplementFlowLedgerSnapshot> {
        sink.events()
            .into_iter()
            .filter_map(|e| match e {
                WorkerEvent::ImplementFlowLedgerUpdated(u) => Some(u.snapshot),
                _ => None,
            })
            .collect()
    }

    fn make_watcher_runner(
        dir: &Path,
        repo: &Path,
        sink: Arc<RecordingSink>,
        debounce: Duration,
        backoff: Vec<Duration>,
    ) -> ImplementFlowRunner {
        let driver = Arc::new(ScriptedDriver::new(vec![]));
        make_runner(dir, repo, driver, sink)
            .with_ledger_debounce_window(debounce)
            .with_ledger_backoff_schedule(backoff)
    }

    async fn wait_for_updates(sink: &RecordingSink, min_count: usize, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if ledger_updates(sink).len() >= min_count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timed out waiting for {min_count} ImplementFlowLedgerUpdated events (got {})",
            ledger_updates(sink).len()
        );
    }

    #[tokio::test]
    async fn notify_wakes_immediately_on_write_and_atomic_rename() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let flow_dir = repo.join(".pi/matt-implement/brief-notify");
        std::fs::create_dir_all(&flow_dir).unwrap();

        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(make_watcher_runner(
            dir.path(),
            &repo,
            Arc::clone(&sink),
            Duration::from_millis(40),
            vec![Duration::from_secs(60)],
        ));
        let sanitizer = runner.session_sanitizer(&repo);
        let (session, tx) = SilentSession::pair();
        let flow_dir_task = flow_dir.clone();
        let runner_task = Arc::clone(&runner);
        let drive_handle = tokio::spawn(async move {
            runner_task
                .drive_and_tail(
                    "proj-1",
                    "brief-notify",
                    "panel/brief-notify/integration",
                    &flow_dir_task,
                    &sanitizer,
                    &session,
                    "implement-flow-brief-notify",
                    "go",
                    None,
                    PromptDelivery::Fresh,
                )
                .await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        // Atomic tmp -> rename write (must be caught by directory-level watch).
        let tmp_file = flow_dir.join(".ledger.md.tmp");
        std::fs::write(
            &tmp_file,
            "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | running |\n",
        )
        .unwrap();
        std::fs::rename(&tmp_file, flow_dir.join("ledger.md")).unwrap();

        wait_for_updates(&sink, 1, Duration::from_secs(2)).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "notify should wake immediately rather than wait for 60s safety-net"
        );
        let updates = ledger_updates(&sink);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].tickets[0].status, "running");

        let _ = tx.send(AgentTelemetryEvent::ProcessExited {
            session_id: "implement-flow-brief-notify".to_string(),
        });
        let _ = drive_handle.await.expect("join").expect("drive");
    }

    #[tokio::test]
    async fn notify_debounces_rapid_consecutive_writes_into_single_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let flow_dir = repo.join(".pi/matt-implement/brief-debounce");
        std::fs::create_dir_all(&flow_dir).unwrap();

        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(make_watcher_runner(
            dir.path(),
            &repo,
            Arc::clone(&sink),
            Duration::from_millis(120),
            vec![Duration::from_secs(60)],
        ));
        let sanitizer = runner.session_sanitizer(&repo);
        let (session, tx) = SilentSession::pair();
        let flow_dir_task = flow_dir.clone();
        let runner_task = Arc::clone(&runner);
        let drive_handle = tokio::spawn(async move {
            runner_task
                .drive_and_tail(
                    "proj-1",
                    "brief-debounce",
                    "panel/brief-debounce/integration",
                    &flow_dir_task,
                    &sanitizer,
                    &session,
                    "implement-flow-brief-debounce",
                    "go",
                    None,
                    PromptDelivery::Fresh,
                )
                .await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        for step in 1..=5 {
            std::fs::write(
                flow_dir.join("ledger.md"),
                format!(
                    "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 0{step} | running |\n"
                ),
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        wait_for_updates(&sink, 1, Duration::from_secs(2)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let updates = ledger_updates(&sink);
        assert_eq!(
            updates.len(),
            1,
            "rapid consecutive writes should coalesce into a single report, got {}",
            updates.len()
        );
        assert_eq!(updates[0].tickets[0].ticket_id, "05");

        let _ = tx.send(AgentTelemetryEvent::ProcessExited {
            session_id: "implement-flow-brief-debounce".to_string(),
        });
        let _ = drive_handle.await.expect("join").expect("drive");
    }

    #[tokio::test]
    async fn equivalent_ledger_overwrite_emits_no_duplicate_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let flow_dir = repo.join(".pi/matt-implement/brief-dedup");
        std::fs::create_dir_all(&flow_dir).unwrap();
        let ledger_v1 = "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | running |\n";
        let ledger_v2_equiv = "---\nstate: running\nfinal: none\n---\n\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | running |\n\n";
        std::fs::write(flow_dir.join("ledger.md"), ledger_v1).unwrap();

        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(make_watcher_runner(
            dir.path(),
            &repo,
            Arc::clone(&sink),
            Duration::from_millis(40),
            vec![Duration::from_secs(60)],
        ));
        let sanitizer = runner.session_sanitizer(&repo);
        let (session, tx) = SilentSession::pair();
        let flow_dir_task = flow_dir.clone();
        let runner_task = Arc::clone(&runner);
        let drive_handle = tokio::spawn(async move {
            runner_task
                .drive_and_tail(
                    "proj-1",
                    "brief-dedup",
                    "panel/brief-dedup/integration",
                    &flow_dir_task,
                    &sanitizer,
                    &session,
                    "implement-flow-brief-dedup",
                    "go",
                    None,
                    PromptDelivery::Fresh,
                )
                .await
        });

        // Initial read emits the first snapshot.
        wait_for_updates(&sink, 1, Duration::from_secs(2)).await;

        // Overwrite with identical bytes and then equivalent formatting.
        std::fs::write(flow_dir.join("ledger.md"), ledger_v1).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(flow_dir.join("ledger.md"), ledger_v2_equiv).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;

        assert_eq!(
            ledger_updates(&sink).len(),
            1,
            "equivalent overwrites must emit zero duplicate ImplementFlowLedgerUpdated events"
        );

        let _ = tx.send(AgentTelemetryEvent::ProcessExited {
            session_id: "implement-flow-brief-dedup".to_string(),
        });
        let _ = drive_handle.await.expect("join").expect("drive");
    }

    #[tokio::test]
    async fn deferred_flow_dir_creation_upgrades_watcher_and_captures_immediately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let flow_dir = repo.join(".pi/matt-implement/brief-deferred");
        assert!(!flow_dir.exists());

        // Unit-level assertion that watcher attaches to nearest existing ancestor and upgrades.
        let mut raw_watcher =
            FlowDirWatcher::new(&flow_dir, Duration::from_millis(30)).expect("watcher");
        assert_eq!(raw_watcher.watched_path(), Some(repo.as_path()));

        // Drive-loop assertion with 60s safety-net: creating flow_dir and writing ledger.md
        // must automatically upgrade and emit within < 2s.
        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(make_watcher_runner(
            dir.path(),
            &repo,
            Arc::clone(&sink),
            Duration::from_millis(40),
            vec![Duration::from_secs(60)],
        ));
        let sanitizer = runner.session_sanitizer(&repo);
        let (session, tx) = SilentSession::pair();
        let flow_dir_task = flow_dir.clone();
        let runner_task = Arc::clone(&runner);
        let drive_handle = tokio::spawn(async move {
            runner_task
                .drive_and_tail(
                    "proj-1",
                    "brief-deferred",
                    "panel/brief-deferred/integration",
                    &flow_dir_task,
                    &sanitizer,
                    &session,
                    "implement-flow-brief-deferred",
                    "go",
                    None,
                    PromptDelivery::Fresh,
                )
                .await
        });

        tokio::time::sleep(Duration::from_millis(60)).await;
        let started = Instant::now();
        std::fs::create_dir_all(&flow_dir).unwrap();
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | claimed |\n",
        )
        .unwrap();

        wait_for_updates(&sink, 1, Duration::from_secs(2)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        let updates = ledger_updates(&sink);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].tickets[0].status, "claimed");

        raw_watcher.sync_watch_target();
        assert_eq!(raw_watcher.watched_path(), Some(flow_dir.as_path()));

        let _ = tx.send(AgentTelemetryEvent::ProcessExited {
            session_id: "implement-flow-brief-deferred".to_string(),
        });
        let _ = drive_handle.await.expect("join").expect("drive");
    }

    #[test]
    fn dynamic_backoff_escalates_when_unchanged_and_resets_on_change() {
        let mut backoff = DynamicBackoff::new(DEFAULT_LEDGER_BACKOFF_SCHEDULE.to_vec());
        assert_eq!(backoff.current(), Duration::from_secs(5));
        assert_eq!(backoff.escalate(), Duration::from_secs(15));
        assert_eq!(backoff.escalate(), Duration::from_secs(30));
        assert_eq!(backoff.escalate(), Duration::from_secs(60));
        // Stays capped at 60s.
        assert_eq!(backoff.escalate(), Duration::from_secs(60));
        // Immediately resets to 5s.
        assert_eq!(backoff.reset(), Duration::from_secs(5));
        assert_eq!(backoff.current(), Duration::from_secs(5));

        let degraded = degraded_backoff_schedule(
            DEFAULT_LEDGER_POLL_INTERVAL,
            &DEFAULT_LEDGER_BACKOFF_SCHEDULE,
        );
        assert_eq!(degraded.first().copied(), Some(Duration::from_millis(500)));
        assert_eq!(degraded.last().copied(), Some(Duration::from_secs(60)));
        assert!(degraded.windows(2).all(|w| w[0] < w[1]));

        // Empty schedule falls back to default.
        let fallback = DynamicBackoff::new(vec![]);
        assert_eq!(fallback.current(), Duration::from_secs(5));
    }

    async fn recv_safety_tick(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<SafetyTick>,
    ) -> SafetyTick {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for safety-net tick")
            .expect("safety tick channel closed unexpectedly")
    }

    #[tokio::test]
    async fn drive_and_tail_backoff_escalates_and_resets_on_fs_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let flow_dir = repo.join(".pi/matt-implement/brief-backoff-notify");
        std::fs::create_dir_all(&flow_dir).unwrap();
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | running |\n",
        )
        .unwrap();

        let (tick_tx, mut tick_rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(
            make_watcher_runner(
                dir.path(),
                &repo,
                Arc::clone(&sink),
                Duration::from_millis(40),
                vec![
                    Duration::from_millis(50),
                    Duration::from_millis(150),
                    Duration::from_millis(300),
                ],
            )
            .with_safety_tick_observer(tick_tx),
        );
        let sanitizer = runner.session_sanitizer(&repo);
        let (session, tx) = SilentSession::pair();
        let flow_dir_task = flow_dir.clone();
        let runner_task = Arc::clone(&runner);
        let drive_handle = tokio::spawn(async move {
            runner_task
                .drive_and_tail(
                    "proj-1",
                    "brief-backoff-notify",
                    "panel/brief-backoff-notify/integration",
                    &flow_dir_task,
                    &sanitizer,
                    &session,
                    "implement-flow-brief-backoff-notify",
                    "go",
                    None,
                    PromptDelivery::Fresh,
                )
                .await
        });

        wait_for_updates(&sink, 1, Duration::from_secs(2)).await;

        // Unchanged safety-net ticks escalate 50ms -> 150ms -> 300ms with no redundant events.
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: false,
                next_delay: Duration::from_millis(150),
            }
        );
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: false,
                next_delay: Duration::from_millis(300),
            }
        );
        assert_eq!(
            ledger_updates(&sink).len(),
            1,
            "unchanged escalated ticks must not emit redundant ImplementFlowLedgerUpdated events"
        );

        // A snapshot change caught by notify runs reset_safety_timer back to tier 0 (50ms),
        // so the following unchanged tick escalates from 50ms -> 150ms rather than staying at 300ms.
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
        )
        .unwrap();
        wait_for_updates(&sink, 2, Duration::from_secs(2)).await;
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: false,
                next_delay: Duration::from_millis(150),
            }
        );
        assert_eq!(ledger_updates(&sink).len(), 2);

        let _ = tx.send(AgentTelemetryEvent::ProcessExited {
            session_id: "implement-flow-brief-backoff-notify".to_string(),
        });
        let _ = drive_handle.await.expect("join").expect("drive");
    }

    #[tokio::test]
    async fn drive_and_tail_degraded_polling_escalates_and_resets_on_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let flow_dir = repo.join(".pi/matt-implement/brief-backoff-degraded");
        std::fs::create_dir_all(&flow_dir).unwrap();
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | running |\n",
        )
        .unwrap();

        let (tick_tx, mut tick_rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = Arc::new(RecordingSink::default());
        let runner = Arc::new(
            make_watcher_runner(
                dir.path(),
                &repo,
                Arc::clone(&sink),
                Duration::from_millis(40),
                vec![
                    Duration::from_millis(50),
                    Duration::from_millis(150),
                    Duration::from_millis(300),
                ],
            )
            .with_ledger_poll_interval(Duration::from_millis(50))
            .with_safety_tick_observer(tick_tx),
        );
        let sanitizer = runner.session_sanitizer(&repo);
        let (session, tx) = SilentSession::pair();
        let flow_dir_task = flow_dir.clone();
        let runner_task = Arc::clone(&runner);
        let drive_handle = tokio::spawn(async move {
            let tail = LedgerTailState::new(
                "proj-1",
                "brief-backoff-degraded",
                "panel/brief-backoff-degraded/integration",
                &flow_dir_task,
                &sanitizer,
                None,
            );
            runner_task
                .drive_and_tail_with_watcher(
                    tail,
                    &session,
                    "implement-flow-brief-backoff-degraded",
                    "go",
                    PromptDelivery::Fresh,
                    None,
                )
                .await
        });

        wait_for_updates(&sink, 1, Duration::from_secs(2)).await;

        // Degraded schedule: degraded_backoff_schedule(50ms, [50, 150, 300]) = [50, 100, 200, 300].
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: false,
                next_delay: Duration::from_millis(100),
            }
        );
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: false,
                next_delay: Duration::from_millis(200),
            }
        );
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: false,
                next_delay: Duration::from_millis(300),
            }
        );
        assert_eq!(
            ledger_updates(&sink).len(),
            1,
            "unchanged degraded ticks must not emit redundant ImplementFlowLedgerUpdated events"
        );

        // Snapshot change observed by safety_sleep resets the delay immediately to tier 0 (50ms).
        std::fs::write(
            flow_dir.join("ledger.md"),
            "---\nstate: running\nfinal: none\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
        )
        .unwrap();
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: true,
                next_delay: Duration::from_millis(50),
            }
        );
        let updates = ledger_updates(&sink);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[1].tickets[0].status, "done");

        // Subsequent unchanged tick escalates again from tier 0 (50ms -> 100ms).
        assert_eq!(
            recv_safety_tick(&mut tick_rx).await,
            SafetyTick {
                changed: false,
                next_delay: Duration::from_millis(100),
            }
        );
        assert_eq!(ledger_updates(&sink).len(), 2);

        let _ = tx.send(AgentTelemetryEvent::ProcessExited {
            session_id: "implement-flow-brief-backoff-degraded".to_string(),
        });
        let _ = drive_handle.await.expect("join").expect("drive");
    }
}
