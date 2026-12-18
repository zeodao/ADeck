//! The Stage 2 executor: drives a managed agent inside a read-only snapshot and waits for its
//! validated submission.
//!
//! `GLOSSARY.md` §2 defines Stage 2 as `WorkerExploring` (2.1) then `WorkerComparing` (2.3). Both
//! rounds follow the same shape, which is what this module implements once:
//!
//! ```text
//! create_readonly_snapshot ─▶ spawn AgentDriver (Stage2ReadOnly) ─▶ prompt
//!          │                                             │
//!          │                    local_ipc /submit-explore │ /submit-compare → 422 retry loop
//!          │                                             ▼
//!          └─▶ abort session ─▶ chmod -R u+w ─▶ git worktree remove --force
//!                                                   │
//!                                    WorkerEvent::Stage2*Completed ─▶ hub_link WAL
//! ```
//!
//! # Why the snapshot is removed before the event is queued
//!
//! A `Stage2ReadOnly` session has no `bash`/`edit`/`write` tool at all (`--tools
//! read,grep,find,ls`), so the snapshot's `chmod -R a-w` is a second, OS-level barrier rather than
//! the only one. The teardown order is still fixed: stop the child, restore write bits, remove the
//! worktree, and only then report completion — so a queued `Stage2ExploreCompleted` can never refer
//! to a session whose checkout is still on disk.
//!
//! # A failed teardown is not a failed round
//!
//! The completion event is queued as soon as the submission is validated, and a snapshot that
//! cannot be removed afterwards is reported in the outcome
//! ([`Stage2RunOutcome::snapshot_teardown_failure`]) instead of being turned into an error. Losing a
//! completed round over a leaked directory would be worse than the leak: the caller would retry a
//! round the Hub has already accepted, and `worktree_mgr` reclaims the path on the next attempt.
//!
//! # A failed round is reported, not just returned
//!
//! A timeout, an abort, or an agent that dies without submitting still returns its error to the
//! caller, and it *also* queues `WorkerEvent::Stage2Failed`. That event is the only producer of the
//! Hub's `FailedDegraded` / `DegradedRecovery` recovery path (`workflow_engine::on_stage2_failed`):
//! the Worker owns the executor and therefore the only place that knows a Stage 2 session is gone,
//! while the Hub owns `proposal_round` and the retry budget. Reporting the failure is what turns
//! "nothing came back" into a Commander-visible decision instead of a brief parked forever.
//!
//! The failure text is path-free by construction and is additionally passed through the project
//! [`Sanitizer`](crate::Sanitizer) when the daemon gives the runner one
//! ([`ExploreCompareRunner::with_sanitizer`]): a failure message is an outbound payload like any
//! other, so it earns the same three-layer gate the completions get.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use panel_protocol::{
    DomainDocDraft, Stage2CompareAccepted, Stage2CompareCompletedEvent, Stage2ExploreAccepted,
    Stage2ExploreCompletedEvent, Stage2FailedEvent, Stage2SubState, WorkerEvent,
    WorkerEventEnvelope,
};
use tokio::sync::broadcast;

use crate::daemon::{LiveSessionGuard, SessionRegistry};
use crate::drivers::{
    AgentDriver, AgentSessionProfile, AgentTelemetryEvent, DriverError, SpawnConfig,
};
use crate::hub_link::{HubLinkError, OutboundEventSink};
use crate::local_ipc::{AcceptedStage2Artifact, RunningLocalIpc};
use crate::sanitizer::Sanitizer;
use crate::worktree_mgr::{WorktreeError, WorktreeManager};

/// How long one Stage 2 round may run before the session is aborted and the snapshot reclaimed.
pub const DEFAULT_STAGE2_TIMEOUT: Duration = Duration::from_secs(1800);

// ---------------------------------------------------------------------------
// The IPC seam
// ---------------------------------------------------------------------------

/// The coordinates a Stage 2 run needs from the Worker's loopback IPC server.
///
/// The runner talks to [`local_ipc`](crate::local_ipc) but does not own it: the daemon starts one
/// server for the whole process, while a Stage 2 round is created and destroyed per round. This
/// trait is that seam, and it is implemented for [`RunningLocalIpc`] so production passes the real
/// server while a test can pass any double.
pub trait Stage2IpcEndpoint: Send + Sync {
    /// The base URL injected as `PANEL_IPC_URL`, e.g. `http://127.0.0.1:43117`.
    fn ipc_base_url(&self) -> String;
    /// The `0600` token injected as `PANEL_IPC_TOKEN`.
    fn ipc_token(&self) -> String;
    /// A fresh subscription to accepted Stage 2 artifacts.
    fn subscribe_accepted(&self) -> broadcast::Receiver<AcceptedStage2Artifact>;
    /// Registers a per-session [`Sanitizer`] (bound to the project `repo_root` and active snapshot).
    fn register_session_sanitizer(&self, _session_id: &str, _sanitizer: Sanitizer) {}
    /// Removes a session's registered [`Sanitizer`] on exit.
    fn unregister_session_sanitizer(&self, _session_id: &str) {}
}

impl Stage2IpcEndpoint for RunningLocalIpc {
    fn ipc_base_url(&self) -> String {
        self.base_url()
    }

    fn ipc_token(&self) -> String {
        self.token().to_string()
    }

    fn subscribe_accepted(&self) -> broadcast::Receiver<AcceptedStage2Artifact> {
        self.subscribe()
    }

    fn register_session_sanitizer(&self, session_id: &str, sanitizer: Sanitizer) {
        RunningLocalIpc::register_session_sanitizer(self, session_id, sanitizer);
    }

    fn unregister_session_sanitizer(&self, session_id: &str) {
        RunningLocalIpc::unregister_session_sanitizer(self, session_id);
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// Which Stage 2 sub-round a run executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage2RoundKind {
    /// Stage 2.1: the Worker's own read-only exploration and proposal.
    Explore,
    /// Stage 2.3: the evidence-based comparison and `TicketDAGDraft` decomposition.
    Compare,
}

impl Stage2RoundKind {
    /// The wire-ish name used in session ids, errors, and IPC endpoints.
    pub const fn as_str(self) -> &'static str {
        match self {
            Stage2RoundKind::Explore => "explore",
            Stage2RoundKind::Compare => "compare",
        }
    }
}

impl std::fmt::Display for Stage2RoundKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One Stage 2 round to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage2RunRequest {
    /// Stage 2.1 or Stage 2.3.
    pub round_kind: Stage2RoundKind,
    /// The bound project, which decides where the snapshot lives.
    pub project_id: String,
    /// The requirement being explored or compared.
    pub brief_id: String,
    /// The 1-based `proposal_round` of the brief.
    pub proposal_round: u32,
    /// The commit the read-only snapshot is detached at.
    pub head_commit_sha: String,
    /// The structured prompt handed to the agent.
    pub prompt: String,
    /// Optional Stage 2.1 `DomainDocDraft` carried forward into Stage 2.3 so local
    /// materialization preserves it even if the compare response omits `domain_doc_draft`.
    pub domain_doc_draft: Option<DomainDocDraft>,
}

impl Stage2RunRequest {
    /// A Stage 2.1 exploration round.
    pub fn explore(
        project_id: impl Into<String>,
        brief_id: impl Into<String>,
        proposal_round: u32,
        head_commit_sha: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            round_kind: Stage2RoundKind::Explore,
            project_id: project_id.into(),
            brief_id: brief_id.into(),
            proposal_round,
            head_commit_sha: head_commit_sha.into(),
            prompt: prompt.into(),
            domain_doc_draft: None,
        }
    }

    /// A Stage 2.3 comparison round.
    pub fn compare(
        project_id: impl Into<String>,
        brief_id: impl Into<String>,
        proposal_round: u32,
        head_commit_sha: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            round_kind: Stage2RoundKind::Compare,
            ..Self::explore(
                project_id,
                brief_id,
                proposal_round,
                head_commit_sha,
                prompt,
            )
        }
    }

    /// Attach the Stage 2.1 `DomainDocDraft` carry-forward onto a Stage 2.3 compare request.
    pub fn with_domain_doc_draft(mut self, draft: Option<DomainDocDraft>) -> Self {
        self.domain_doc_draft = draft;
        self
    }

    /// The `PANEL_SESSION_ID` injected into the agent, and the only correlation key a submission
    /// needs: the L1 bridge echoes it back, and [`ExploreCompareRunner`] accepts nothing else.
    ///
    /// It is derived from `(kind, brief, round)` because those three already identify one logical
    /// Stage 2 session, which keeps the id stable across a daemon restart mid-round.
    pub fn session_id(&self) -> String {
        format!(
            "stage2-{}-{}-r{}",
            self.round_kind.as_str(),
            self.brief_id,
            self.proposal_round
        )
    }

    /// The `Stage2ReadOnly` profile this round spawns.
    pub fn profile(&self) -> AgentSessionProfile {
        AgentSessionProfile::Stage2ReadOnly {
            round: self.proposal_round,
            is_compare: self.round_kind == Stage2RoundKind::Compare,
        }
    }

    fn validate(&self) -> Result<(), Stage2RunError> {
        if self.prompt.trim().is_empty() {
            return Err(Stage2RunError::InvalidRequest(
                "the Stage 2 prompt is empty, so the agent has nothing to do".to_string(),
            ));
        }
        if self.brief_id.trim().is_empty() {
            return Err(Stage2RunError::InvalidRequest(
                "brief_id is empty, so the run cannot be correlated with a RequirementBrief"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Outcome and errors
// ---------------------------------------------------------------------------

/// What one completed Stage 2 round produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage2RunOutcome {
    /// The session that produced the artifact.
    pub session_id: String,
    /// The snapshot worktree the artifact was produced in.
    pub snapshot_path: PathBuf,
    /// The scrubbed completion event handed to `hub_link`.
    pub event: WorkerEvent,
    /// The envelope `hub_link`'s queue assigned, carrying the `seq_id` the Hub deduplicates by.
    pub envelope: WorkerEventEnvelope,
    /// Set when the snapshot could not be removed after the round completed, rendered for logging.
    ///
    /// This is a *local* cleanup failure, not a round failure: the validated submission is already
    /// queued for the Hub, so the round succeeded. The directory keeps the next round's
    /// deterministic path occupied until `create_readonly_snapshot` reclaims it, which is why the
    /// detail is surfaced instead of swallowed.
    pub snapshot_teardown_failure: Option<String>,
}

/// Why a Stage 2 round did not produce a validated submission.
///
/// The variants split into two groups, and the split is the caller's retry signal:
///
/// * [`Self::InvalidRequest`] and [`Self::Worktree`] on a *creation* failure mean nothing was
///   started — no session was spawned and no snapshot was left behind, so a retry begins cleanly.
/// * every other variant is only returned after the agent session has been stopped and the snapshot
///   released, so a retry begins cleanly there too.
///
/// A *teardown* failure after a validated submission is not an error at all: the round completed and
/// its event is queued, and [`Stage2RunOutcome::snapshot_teardown_failure`] reports the leak.
#[derive(Debug, thiserror::Error)]
pub enum Stage2RunError {
    /// The snapshot worktree could not be created or released.
    #[error("the Stage 2 read-only snapshot failed: {0}")]
    Worktree(#[from] WorktreeError),
    /// The agent could not be spawned, prompted, or stopped.
    #[error("the managed Stage 2 session failed: {0}")]
    Driver(#[from] DriverError),
    /// The request could never produce an artifact.
    #[error("the Stage 2 request is unusable: {0}")]
    InvalidRequest(String),
    /// The round exceeded [`ExploreCompareRunner`]'s timeout.
    #[error("the stage 2 {kind} round timed out after {after:?}; the session was aborted and the snapshot removed")]
    TimedOut {
        /// Which round timed out.
        kind: Stage2RoundKind,
        /// The timeout that elapsed.
        after: Duration,
    },
    /// `pi` **rejected** the round's `prompt`, so the run never started and no submission can
    /// arrive.
    ///
    /// Without this variant the round would wait out its whole timeout for a session that is idle:
    /// `{"type":"response","success":false,…}` is the only signal that nothing is coming
    /// (`crate::drivers::AgentTelemetryEvent::CommandRejected`).
    #[error("pi rejected the {kind} prompt for session {session_id}: {error}")]
    RejectedPrompt {
        /// The session whose prompt was rejected.
        session_id: String,
        /// Which round was running.
        kind: Stage2RoundKind,
        /// `pi`'s own message.
        error: String,
    },
    /// The agent's run ended without a validated submission — a crash, or an agent that gave up.
    #[error("session {session_id} ended without a validated stage 2 {kind} submission")]
    SessionEndedWithoutSubmission {
        /// The session that ended.
        session_id: String,
        /// Which round was running.
        kind: Stage2RoundKind,
    },
    /// The accepted-artifact channel is gone, so no submission can ever arrive.
    #[error("no Stage 2 submission can arrive: the IPC accepted-artifact channel is closed")]
    ArtifactPipelineClosed,
    /// The completion event could not be buffered for the Hub.
    #[error("the Stage 2 completion event could not be queued for the Hub: {0}")]
    Outbound(#[from] HubLinkError),
}

// ---------------------------------------------------------------------------
// The runner
// ---------------------------------------------------------------------------

/// Executes Stage 2.1 and Stage 2.3 rounds end to end.
///
/// One runner instance is cheap to clone-and-share: the only mutable state is the IPC broadcast
/// subscription, which is created per run.
pub struct ExploreCompareRunner {
    worktrees: WorktreeManager,
    driver: Arc<dyn AgentDriver>,
    ipc: Arc<dyn Stage2IpcEndpoint>,
    outbound: Arc<dyn OutboundEventSink>,
    timeout: Duration,
    agent_binary_path: PathBuf,
    extension_paths: Vec<PathBuf>,
    sanitizer: Option<Sanitizer>,
    sessions: Option<Arc<SessionRegistry>>,
    sandbox_mode: crate::sandbox::SandboxMode,
    sandbox_writable_paths: Vec<PathBuf>,
}

impl ExploreCompareRunner {
    /// A runner for `driver`, `ipc`, and `outbound` with the default timeout.
    ///
    /// `agent_binary_path` is required rather than defaulted, for the reason
    /// [`crate::drivers::SpawnConfig`] gives: the driver hands it straight to `Command::new`, so a
    /// bare name is a `PATH` lookup. Production therefore passes the resolved absolute path of the
    /// `pi` executable, exactly as it does for the driver's own spawn config.
    pub fn new(
        worktrees: WorktreeManager,
        driver: Arc<dyn AgentDriver>,
        ipc: Arc<dyn Stage2IpcEndpoint>,
        outbound: Arc<dyn OutboundEventSink>,
        agent_binary_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            worktrees,
            driver,
            ipc,
            outbound,
            timeout: DEFAULT_STAGE2_TIMEOUT,
            agent_binary_path: agent_binary_path.into(),
            extension_paths: Vec::new(),
            sanitizer: None,
            sessions: None,
            sandbox_mode: crate::sandbox::SandboxMode::Off,
            sandbox_writable_paths: Vec::new(),
        }
    }

    /// Configures the Landlock sandbox mode for spawned Stage 2 sessions.
    pub fn with_sandbox_mode(mut self, mode: crate::sandbox::SandboxMode) -> Self {
        self.sandbox_mode = mode;
        self
    }

    /// Configures extra writable paths for the Landlock sandbox.
    pub fn with_sandbox_writable_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.sandbox_writable_paths = paths;
        self
    }

    /// Pass every failure summary through `sanitizer` before it is queued for the Hub.
    ///
    /// The daemon sets this to the same project sanitizer `hub_link` and `local_ipc` use, so a
    /// diagnostic that quotes a path still leaves the workstation as `<REPO_ROOT>/…`.
    pub fn with_sanitizer(mut self, sanitizer: Sanitizer) -> Self {
        self.sanitizer = Some(sanitizer);
        self
    }

    /// Load these L1 extensions (`--extension <path>`) in every Stage 2 session.
    pub fn with_extension_paths(mut self, extension_paths: Vec<PathBuf>) -> Self {
        self.extension_paths = extension_paths;
        self
    }

    /// Attach live Stage 2 session handles to `sessions` so `HubCommand::InjectFeedback` can steer
    /// them directly via `RpcCommand::feedback`.
    pub fn with_session_registry(mut self, sessions: Arc<SessionRegistry>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// Override how long a round may run before the session is aborted.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// How long one round may run.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Run one round: snapshot, spawn, prompt, await the validated submission, tear down, report.
    ///
    /// The teardown runs on every path — success, timeout, abort, agent crash — because a leaked
    /// `chmod -R a-w` worktree would break the next round on the same deterministic path. Every
    /// failure before submission (validation, snapshot creation, `driver.spawn`, prompt rejection,
    /// timeout, dead session, closed pipeline) also queues `WorkerEvent::Stage2Failed` so the Hub
    /// can open a recovery card instead of leaving the brief stranded.
    pub async fn run(&self, request: Stage2RunRequest) -> Result<Stage2RunOutcome, Stage2RunError> {
        let session_id = request.session_id();
        if let Err(error) = request.validate() {
            if !request.brief_id.trim().is_empty() {
                self.log_report_failure(&request, &session_id, &error);
            }
            return Err(error);
        }
        let snapshot = match self
            .worktrees
            .create_readonly_snapshot(
                &request.project_id,
                &request.brief_id,
                request.round_kind.as_str(),
                &request.head_commit_sha,
                request.proposal_round,
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let error = Stage2RunError::from(error);
                self.log_report_failure(&request, &session_id, &error);
                return Err(error);
            }
        };
        let snapshot_path = snapshot.path().to_path_buf();

        // Subscribe before the prompt is sent: a broadcast channel only delivers what is published
        // after the subscription, and an agent can submit before `send_prompt` returns.
        let mut accepted = self.ipc.subscribe_accepted();

        let mut session_sanitizer_config = match &self.sanitizer {
            Some(base) => base.config().clone(),
            None => {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        self.worktrees
                            .repo_root()
                            .parent()
                            .unwrap_or(self.worktrees.repo_root())
                            .to_path_buf()
                    });
                crate::sanitizer::SanitizerConfig::new(self.worktrees.repo_root(), home)
                    .with_enabled(true)
            }
        };
        if session_sanitizer_config.worktrees_dir.is_none() {
            session_sanitizer_config.worktrees_dir =
                Some(self.worktrees.worktrees_dir().to_path_buf());
        }
        session_sanitizer_config.active_worktree = Some(snapshot_path.clone());
        self.ipc
            .register_session_sanitizer(&session_id, Sanitizer::new(session_sanitizer_config));

        let mut sandbox_spec = crate::sandbox::ManagedSandboxSpec::new(
            self.sandbox_mode,
            self.worktrees.repo_root().to_path_buf(),
            self.worktrees.worktrees_dir().to_path_buf(),
            request.project_id.clone(),
            Some(request.brief_id.clone()),
        );
        sandbox_spec.extra_writable_paths = self.sandbox_writable_paths.clone();

        let spawn_config = SpawnConfig {
            session_id: session_id.clone(),
            cwd: snapshot_path.clone(),
            // A Stage 2 session is not implementing one ticket, and `Stage2ReadOnly` is a profile
            // that names none, so the child gets no `PANEL_TICKET_ID`: a fabricated id would let the
            // Hub attribute a Stage 2 ask to a Stage 3 ticket.
            profile: request.profile(),
            ipc_url: self.ipc.ipc_base_url(),
            ipc_token: self.ipc.ipc_token(),
            pi_binary_path: self.agent_binary_path.clone(),
            extension_paths: self.extension_paths.clone(),
            brief_id: Some(request.brief_id.clone()),
            sandbox: Some(sandbox_spec),
        };
        let session = match self.driver.spawn(spawn_config).await {
            Ok(session) => Arc::new(tokio::sync::Mutex::new(session)),
            Err(error) => {
                self.ipc.unregister_session_sanitizer(&session_id);
                let _ = snapshot.release().await;
                let error = Stage2RunError::from(error);
                self.log_report_failure(&request, &session_id, &error);
                return Err(error);
            }
        };
        let live_guard = self.sessions.as_ref().map(|registry| {
            registry.attach_live_session(&session_id, Arc::clone(&session));
            LiveSessionGuard::new(Arc::clone(registry), session_id.clone())
        });
        // One deadline covers the prompt *and* the wait: an agent that never finishes its first
        // turn must time out exactly like one that never submits. Note that the session mutex is
        // NOT held across `await_submission`, so `HubCommand::InjectFeedback` can steer the live
        // session mid-round.
        let round = async {
            let mut telemetry = session.lock().await.subscribe_events();
            session.lock().await.send_prompt(&request.prompt).await?;
            self.await_submission(&request, &session_id, &mut accepted, &mut telemetry)
                .await
        };
        let submission = tokio::time::timeout(self.timeout, round)
            .await
            .map_err(|_| Stage2RunError::TimedOut {
                kind: request.round_kind,
                after: self.timeout,
            })
            .and_then(|result| result);

        // Detach before aborting so no late `InjectFeedback` races with teardown, stop the agent
        // before its working directory disappears, then reclaim the snapshot.
        drop(live_guard);
        let _ = session.lock().await.abort().await;
        self.ipc.unregister_session_sanitizer(&session_id);
        let released = snapshot.release().await;

        // A failed round still owes the Hub an event: `Stage2Failed` is what reaches the Hub's
        // `FailedDegraded` / `DegradedRecovery` path, so a round that produced no submission must
        // not simply return in silence. Queueing the report cannot mask the round's own error — the
        // caller still receives it below — and a sink failure is logged rather than raised, because
        // the local error is the more actionable one.
        let event = match submission {
            Ok(event) => event,
            Err(error) => {
                self.log_report_failure(&request, &session_id, &error);
                return Err(error);
            }
        };
        let envelope = self.outbound.enqueue_event(event.clone())?;
        Ok(Stage2RunOutcome {
            session_id,
            snapshot_path,
            event,
            envelope,
            snapshot_teardown_failure: released.err().map(|error| error.to_string()),
        })
    }

    fn log_report_failure(
        &self,
        request: &Stage2RunRequest,
        session_id: &str,
        error: &Stage2RunError,
    ) {
        if let Err(sink_error) = self.report_failure(request, error) {
            eprintln!(
                "panel-worker: could not queue the Stage 2 failure report for \
                 {session_id}: {sink_error}"
            );
        }
    }

    /// Queue `WorkerEvent::Stage2Failed` for a round that produced no submission.
    ///
    /// `substate` is the sub-state the round is *left* in — `WorkerExploring` for 2.1 and
    /// `WorkerComparing` for 2.3 — because that is what the Hub keys its recovery card on: a failure
    /// while solving is degraded, a failure while exploring or comparing offers a re-dispatch.
    fn report_failure(
        &self,
        request: &Stage2RunRequest,
        error: &Stage2RunError,
    ) -> Result<WorkerEventEnvelope, HubLinkError> {
        let event = WorkerEvent::Stage2Failed(Stage2FailedEvent {
            brief_id: request.brief_id.clone(),
            proposal_round: request.proposal_round,
            substate: match request.round_kind {
                Stage2RoundKind::Explore => Stage2SubState::WorkerExploring,
                Stage2RoundKind::Compare => Stage2SubState::WorkerComparing,
            },
            error: self.failure_summary(request, error),
        });
        self.outbound.enqueue_event(event)
    }

    /// The sanitized, path-free summary a `Stage2Failed` event carries.
    ///
    /// Every variant is rendered from its own structured fields, so the text names the step and the
    /// timeout without quoting a filesystem path; the project sanitizer is applied on top when one is
    /// configured, so a driver diagnostic that does quote one is rewritten rather than dropped.
    fn failure_summary(&self, request: &Stage2RunRequest, error: &Stage2RunError) -> String {
        let kind = request.round_kind;
        let summary = match error {
            Stage2RunError::TimedOut { after, .. } => format!(
                "the stage 2 {kind} session exceeded its {}s budget; \
                 the agent was aborted and the snapshot reclaimed",
                after.as_secs()
            ),
            Stage2RunError::SessionEndedWithoutSubmission { session_id, .. } => format!(
                "the stage 2 {kind} agent session `{session_id}` ended without \
                 a validated submission"
            ),
            Stage2RunError::RejectedPrompt {
                session_id, error, ..
            } => format!(
                "the stage 2 {kind} agent session `{session_id}` had its prompt rejected: {error}"
            ),
            Stage2RunError::ArtifactPipelineClosed => {
                "no stage 2 submission can arrive: the loopback IPC \
                 accepted-artifact channel closed"
                    .to_string()
            }
            Stage2RunError::Driver(error) => {
                format!("the stage 2 {kind} agent session failed: {error}")
            }
            Stage2RunError::Worktree(error) => {
                format!("the stage 2 {kind} read-only snapshot failed: {error}")
            }
            Stage2RunError::InvalidRequest(detail) => {
                format!("the stage 2 {kind} request was rejected before it ran: {detail}")
            }
            Stage2RunError::Outbound(error) => {
                format!("the stage 2 {kind} completion could not be queued: {error}")
            }
        };
        match &self.sanitizer {
            Some(sanitizer) => sanitizer.scrub_str(&summary),
            None => summary,
        }
    }

    /// Wait for *this* session's validated artifact, giving up on timeout or on session death.
    ///
    /// Artifacts from other sessions are ignored rather than rejected: one IPC server serves every
    /// managed session on the workstation, so a Stage 3 submission or another round's exploration
    /// routinely crosses this subscription.
    async fn await_submission(
        &self,
        request: &Stage2RunRequest,
        session_id: &str,
        accepted: &mut broadcast::Receiver<AcceptedStage2Artifact>,
        telemetry: &mut broadcast::Receiver<AgentTelemetryEvent>,
    ) -> Result<WorkerEvent, Stage2RunError> {
        let kind = request.round_kind;
        let wait = async {
            loop {
                // `biased` makes the priority explicit and the outcome deterministic: a submission
                // that is already queued wins over a telemetry `SessionEnded` published by the same
                // fast agent, which would otherwise fail the round at random.
                tokio::select! {
                    biased;
                    artifact = accepted.recv() => match artifact {
                        Ok(AcceptedStage2Artifact::Explore {
                            accepted: artifact,
                            domain_doc_draft,
                        })
                            if kind == Stage2RoundKind::Explore
                                && artifact.session_id == session_id =>
                        {
                            return Ok(explore_completed_event(
                                request,
                                &artifact,
                                domain_doc_draft,
                            ));
                        }
                        Ok(AcceptedStage2Artifact::Compare(artifact))
                            if kind == Stage2RoundKind::Compare
                                && artifact.session_id == session_id =>
                        {
                            return Ok(compare_completed_event(request, &artifact));
                        }
                        // Another session's artifact, or a lagged receiver that missed a few
                        // published items: keep waiting for ours.
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(Stage2RunError::ArtifactPipelineClosed);
                        }
                    },
                    event = telemetry.recv() => match event {
                        Ok(AgentTelemetryEvent::SessionEnded { .. }) => {
                            return Err(Stage2RunError::SessionEndedWithoutSubmission {
                                session_id: session_id.to_string(),
                                kind,
                            });
                        }
                        // (ticket 26 / #28 territory) `pi` refused the prompt: the run never started,
                        // so waiting for the timeout would spend the round's whole budget on an idle
                        // session. A rejection for another session is not this round's business.
                        Ok(AgentTelemetryEvent::CommandRejected {
                            session_id: rejected,
                            error,
                            ..
                        }) if rejected == session_id => {
                            return Err(Stage2RunError::RejectedPrompt {
                                session_id: session_id.to_string(),
                                kind,
                                error,
                            });
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(Stage2RunError::SessionEndedWithoutSubmission {
                                session_id: session_id.to_string(),
                                kind,
                            });
                        }
                    },
                }
            }
        };

        wait.await
    }
}

impl std::fmt::Debug for ExploreCompareRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExploreCompareRunner")
            .field("worktrees_dir", &self.worktrees.worktrees_dir())
            .field("timeout", &self.timeout)
            .field("agent_binary_path", &self.agent_binary_path)
            .finish_non_exhaustive()
    }
}

/// Stage 2.1 completion: the scrubbed facts and the Worker's own proposal.
///
/// `local_ipc` already scrubbed the artifact (that is the gate that produced `Accepted`), so the
/// event carries the `scrubbed_*` payloads verbatim; re-scrubbing here would only mask a gate
/// regression.
fn explore_completed_event(
    request: &Stage2RunRequest,
    accepted: &Stage2ExploreAccepted,
    domain_doc_draft: Option<DomainDocDraft>,
) -> WorkerEvent {
    let mut repo_facts = accepted.scrubbed_repo_facts.clone();
    // Stamp the authoritative brief identity from the run request so LLM-abbreviated or
    // invented `brief_id` strings inside the submitted JSON cannot drift from the session.
    repo_facts.brief_id = request.brief_id.clone();
    WorkerEvent::Stage2ExploreCompleted(Stage2ExploreCompletedEvent {
        brief_id: request.brief_id.clone(),
        proposal_round: request.proposal_round,
        repo_facts,
        worker_proposal: accepted.scrubbed_worker_proposal.clone(),
        grill_questions: accepted.scrubbed_grill_questions.clone(),
        exposed_files: accepted.scrubbed_exposed_files.clone(),
        domain_doc_draft,
    })
}

/// Stage 2.3 completion: the bias-checked decision package.
fn compare_completed_event(
    request: &Stage2RunRequest,
    accepted: &Stage2CompareAccepted,
) -> WorkerEvent {
    let mut report = accepted.scrubbed_report.clone();
    // Stamp the authoritative round metadata from the run request: the agent session is already
    // bound to `(project_id, brief_id, proposal_round)`, whereas LLMs routinely truncate UUIDs or
    // invent slugs in `report.brief_id` — which `panel-hub` would otherwise dead-letter.
    report.project_id = request.project_id.clone();
    report.brief_id = request.brief_id.clone();
    report.proposal_round = request.proposal_round;
    if report.domain_doc_draft.is_none() {
        report.domain_doc_draft = request.domain_doc_draft.clone();
    }
    WorkerEvent::Stage2CompareCompleted(Stage2CompareCompletedEvent {
        brief_id: request.brief_id.clone(),
        proposal_round: request.proposal_round,
        report,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use panel_protocol::{
        AdoptedIdea, AssumptionProvenance, ComparisonReport, ContractItemKind, EstimatedScope,
        LocalIpcRequest, ProposalAssumption, ProposalBody, PublicContractFact, RealityCheckItem,
        RealityVerdict, RejectedIdea, RiskMitigation, SanitizedRepoFacts, ScopeComplexity,
        Stage2CompareSubmitRequest, Stage2ExploreSubmitRequest, TicketDAGDraft, TicketDraftItem,
        STAGE2_SCHEMA_VERSION,
    };
    use tokio::sync::Notify;

    use super::*;
    use crate::hub_link::{HubLinkError, OutboundEventSink};
    use crate::local_ipc::{LocalIpcConfig, LocalIpcServer, IPC_TOKEN_FILE, IPC_TOKEN_HEADER};

    const BRIEF_ID: &str = "brief-42";
    const PROJECT_ID: &str = "project-7";

    /// The agent executable these tests point the driver at. The scripted driver never executes it,
    /// but the runner has no implicit default: production must name the resolved `pi` path.
    const TEST_AGENT_BINARY: &str = "/bin/true";

    // -- the real Git fixture ---------------------------------------------
    //
    // A deliberate copy of `worktree_mgr`'s fixture. Both modules keep `mod tests` private, which
    // is what every sibling module does, and a shared helper module would mean widening test
    // scaffolding to the crate.

    struct TempRepo {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl TempRepo {
        fn init() -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let root = dir.path().join("repo");
            std::fs::create_dir_all(&root).expect("repo dir");
            let repo = Self { _dir: dir, root };
            repo.git(&["init", "--initial-branch=main", "--quiet"]);
            repo.write("README.md", "baseline\n");
            repo.write("src/lib.rs", "pub fn baseline() -> u8 {\n    1\n}\n");
            repo.commit_all("initial commit");
            repo
        }

        fn root(&self) -> &Path {
            &self.root
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir");
            }
            std::fs::write(&path, contents).expect("write fixture file");
        }

        fn read(&self, relative: &str) -> String {
            std::fs::read_to_string(self.root.join(relative)).expect("read fixture file")
        }

        fn commit_all(&self, message: &str) -> String {
            self.git(&["add", "-A"]);
            self.git(&["commit", "--quiet", "-m", message]);
            self.head_sha()
        }

        fn head_sha(&self) -> String {
            self.git(&["rev-parse", "HEAD"])
        }

        fn git(&self, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.root)
                .args([
                    "-c",
                    "user.name=panel test",
                    "-c",
                    "user.email=panel@example.test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }

        fn worktrees(&self) -> String {
            self.git(&["worktree", "list"])
        }
    }

    // -- fixtures ---------------------------------------------------------

    fn sample_proposal() -> ProposalBody {
        ProposalBody {
            understanding: "Stage 2 must run in a read-only snapshot worktree.".to_string(),
            architecture_changes: vec!["add a worktree guard".to_string()],
            interface_and_data_flow: "explore_compare_runner -> local_ipc -> hub_link".to_string(),
            ux_or_interaction_design: "the agent repairs a 422 in the same turn".to_string(),
            assumptions: vec![ProposalAssumption {
                statement: "the snapshot is detached at HEAD".to_string(),
                provenance: AssumptionProvenance::VerifiedInRepo,
            }],
            risks_and_mitigations: vec![RiskMitigation {
                risk: "a read-only tree cannot be deleted".to_string(),
                mitigation: "restore the write bits before removing it".to_string(),
            }],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Small,
                modules_touched: vec!["crates/panel-worker/src/worktree_mgr.rs".to_string()],
                estimated_ticket_count: 1,
            },
        }
    }

    fn sample_report(brief_id: &str, round: u32, head: &str) -> ComparisonReport {
        ComparisonReport {
            degraded_single_proposal: false,
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: PROJECT_ID.to_string(),
            brief_id: brief_id.to_string(),
            proposal_round: round,
            parent_round: None,
            head_commit_sha: head.to_string(),
            fast_track: false,
            worker_proposal: sample_proposal(),
            // This fixture is a genuine, non-degraded 2.3 compare round — the Commander asked for a
            // comparison and `solution-mcp` answered — so it is held to the standard-mode report
            // rules and must carry the blind external half; `degraded_single_proposal: false` stays
            // because the external proposal never failed (`report.missing_mcp_proposal`).
            mcp_proposal: Some(sample_proposal()),
            reality_checks: vec![RealityCheckItem {
                assumption: "the snapshot is read-only".to_string(),
                verdict: RealityVerdict::Verified,
                code_reference: "<REPO_ROOT>/crates/panel-worker/src/worktree_mgr.rs:1".to_string(),
                note: "chmod -R a-w runs right after the checkout".to_string(),
            }],
            mcp_steelman_strengths: vec!["explicit teardown ordering".to_string()],
            adopted_from_mcp: vec![AdoptedIdea {
                idea: "reclaim a leaked worktree".to_string(),
                rationale: "the snapshot path is deterministic".to_string(),
            }],
            rejected_from_mcp: vec![RejectedIdea {
                idea: "explore in the developer's working tree".to_string(),
                code_reference: "<REPO_ROOT>/GLOSSARY.md:1".to_string(),
                reason: "Stage 2 must never race with uncommitted work".to_string(),
            }],
            synthesized_proposal: sample_proposal(),
            execution_plan: TicketDAGDraft {
                brief_id: brief_id.to_string(),
                tickets: vec![TicketDraftItem {
                    ticket_id: "T1".to_string(),
                    title: "own the snapshot lifecycle".to_string(),
                    objective: "keep Stage 2 off the main working tree".to_string(),
                    depends_on: Vec::new(),
                    owned_paths: vec!["crates/panel-worker/src/worktree_mgr.rs".to_string()],
                    shared_readonly_paths: Vec::new(),
                    verify_cmds: vec!["cargo test -p panel-worker worktree_mgr::".to_string()],
                    acceptance_criteria: vec!["the snapshot is removed".to_string()],
                }],
            },
            open_questions: Vec::new(),
            domain_doc_draft: None,
        }
    }

    // -- harness ----------------------------------------------------------

    /// The outbound seam, recorded instead of written to SQLite.
    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<WorkerEvent>>,
        assigned: AtomicU64,
    }

    impl RecordingSink {
        fn events(&self) -> Vec<WorkerEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl OutboundEventSink for RecordingSink {
        fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
            let seq_id = self.assigned.fetch_add(1, Ordering::SeqCst) + 1;
            self.events.lock().unwrap().push(event.clone());
            Ok(WorkerEventEnvelope {
                seq_id,
                worker_id: "worker-test".to_string(),
                emitted_at_ms: 1_732_000_000_000,
                event,
            })
        }
    }

    /// What the scripted agent did inside the snapshot, recorded for assertions.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Probe {
        cwd: PathBuf,
        tracked_file: Option<String>,
        write_error: Option<String>,
    }

    /// What the scripted agent does once its prompt arrives.
    enum Step {
        /// Observe the snapshot, then post `request` to `local_ipc`.
        Submit(Box<LocalIpcRequest>),
        /// Report the run as finished without submitting anything (a crash).
        EndWithoutSubmit,
        /// Answer the prompt the way `pi` does when it refuses it
        /// (`{"type":"response","success":false,…}`): the run never starts.
        RejectPrompt(&'static str),
        /// Wait until the test opens the gate, observe the snapshot, then submit.
        AwaitGateThenSubmit(Box<LocalIpcRequest>),
        /// Wait until the test opens the gate and then keep waiting: the timeout path.
        AwaitGateForEver,
    }

    /// The scripted session's shared memory: what it spawned with, saw, posted, and aborted.
    #[derive(Default)]
    struct Diary {
        spawns: Mutex<Vec<SpawnConfig>>,
        prompts: Mutex<Vec<String>>,
        feedback: Mutex<Vec<String>>,
        probes: Mutex<Vec<Probe>>,
        submissions: Mutex<Vec<(u16, serde_json::Value)>>,
        aborts: AtomicUsize,
        prompt_seen: Notify,
        gate: Notify,
    }

    impl Diary {
        fn spawn(&self) -> SpawnConfig {
            self.spawns
                .lock()
                .unwrap()
                .first()
                .cloned()
                .expect("a spawn")
        }

        fn probes(&self) -> Vec<Probe> {
            self.probes.lock().unwrap().clone()
        }

        fn submissions(&self) -> Vec<(u16, serde_json::Value)> {
            self.submissions.lock().unwrap().clone()
        }

        fn aborts(&self) -> usize {
            self.aborts.load(Ordering::SeqCst)
        }
    }

    struct ScriptedDriver {
        step: Arc<Step>,
        diary: Arc<Diary>,
        client: reqwest::Client,
    }

    impl ScriptedDriver {
        fn new(step: Step, diary: Arc<Diary>) -> Self {
            Self {
                step: Arc::new(step),
                diary,
                client: reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .expect("http client"),
            }
        }
    }

    #[async_trait]
    impl AgentDriver for ScriptedDriver {
        async fn spawn(
            &self,
            cfg: SpawnConfig,
        ) -> Result<Box<dyn crate::drivers::ManagedAgentSession>, DriverError> {
            self.diary.spawns.lock().unwrap().push(cfg.clone());
            Ok(Box::new(ScriptedSession {
                cfg,
                step: Arc::clone(&self.step),
                diary: Arc::clone(&self.diary),
                client: self.client.clone(),
                events: broadcast::channel(32).0,
            }))
        }
    }

    struct ScriptedSession {
        cfg: SpawnConfig,
        step: Arc<Step>,
        diary: Arc<Diary>,
        client: reqwest::Client,
        events: broadcast::Sender<AgentTelemetryEvent>,
    }

    impl ScriptedSession {
        /// Look at the snapshot the way a read-only agent would: read a tracked file, then try to
        /// write, which the OS must refuse.
        fn probe(&self) {
            let cwd = self.cfg.cwd.clone();
            let tracked_file = std::fs::read_to_string(cwd.join("src/lib.rs")).ok();
            let write_error = std::fs::write(cwd.join("probe-write.txt"), "mutation")
                .err()
                .map(|error| format!("{:?}", error.kind()));
            self.diary.probes.lock().unwrap().push(Probe {
                cwd,
                tracked_file,
                write_error,
            });
        }

        async fn submit(&self, request: &LocalIpcRequest) -> Result<(), DriverError> {
            let url = format!("{}{}", self.cfg.ipc_url, request.endpoint());
            let body = serde_json::to_vec(request).map_err(DriverError::Encode)?;
            let response = self
                .client
                .post(url)
                .header(IPC_TOKEN_HEADER, &self.cfg.ipc_token)
                .body(body)
                .send()
                .await
                .map_err(|error| DriverError::Io(io::Error::other(error.to_string())))?;
            let status = response.status().as_u16();
            let body = response
                .text()
                .await
                .map_err(|error| DriverError::Io(io::Error::other(error.to_string())))?;
            self.diary
                .submissions
                .lock()
                .unwrap()
                .push((status, serde_json::from_str(&body).unwrap_or_default()));
            if status != 200 {
                return Err(DriverError::Io(io::Error::other(format!(
                    "local_ipc rejected the submission with {status}: {body}"
                ))));
            }
            Ok(())
        }

        async fn run_step(&self) -> Result<(), DriverError> {
            match &*self.step {
                Step::Submit(request) => {
                    self.probe();
                    self.submit(request).await
                }
                Step::EndWithoutSubmit => {
                    let _ = self.events.send(AgentTelemetryEvent::SessionEnded {
                        session_id: self.cfg.session_id.clone(),
                        will_retry: false,
                        last_assistant_message: None,
                    });
                    Ok(())
                }
                Step::RejectPrompt(error) => {
                    let _ = self.events.send(AgentTelemetryEvent::CommandRejected {
                        session_id: self.cfg.session_id.clone(),
                        command_id: Some("cmd-1".to_string()),
                        error: error.to_string(),
                    });
                    Ok(())
                }
                Step::AwaitGateThenSubmit(request) => {
                    self.diary.prompt_seen.notify_one();
                    self.diary.gate.notified().await;
                    self.probe();
                    self.submit(request).await
                }
                Step::AwaitGateForEver => {
                    self.diary.prompt_seen.notify_one();
                    self.diary.gate.notified().await;
                    Ok(())
                }
            }
        }
    }

    #[async_trait]
    impl crate::drivers::ManagedAgentSession for ScriptedSession {
        async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError> {
            self.diary.prompts.lock().unwrap().push(message.to_string());
            let _ = self.events.send(AgentTelemetryEvent::SessionStarted {
                session_id: self.cfg.session_id.clone(),
            });
            self.run_step().await
        }

        async fn inject_feedback(&mut self, message: &str) -> Result<(), DriverError> {
            self.diary
                .feedback
                .lock()
                .unwrap()
                .push(message.to_string());
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            self.diary.aborts.fetch_add(1, Ordering::SeqCst);
            let _ = self.events.send(AgentTelemetryEvent::SessionEnded {
                session_id: self.cfg.session_id.clone(),
                will_retry: false,
                last_assistant_message: None,
            });
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
            self.events.subscribe()
        }
    }

    /// An IPC endpoint whose accepted-artifact channel no producer can ever publish to.
    struct ClosedPipelineIpc;

    impl Stage2IpcEndpoint for ClosedPipelineIpc {
        fn ipc_base_url(&self) -> String {
            "http://127.0.0.1:1".to_string()
        }

        fn ipc_token(&self) -> String {
            "unused-token".to_string()
        }

        fn subscribe_accepted(&self) -> broadcast::Receiver<AcceptedStage2Artifact> {
            let (sender, receiver) = broadcast::channel(1);
            drop(sender);
            receiver
        }
    }

    /// A sink whose WAL queue rejects every event.
    struct BrokenSink;

    impl OutboundEventSink for BrokenSink {
        fn enqueue_event(&self, _event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
            Err(HubLinkError::Io {
                path: PathBuf::from("worker-state.db"),
                source: io::Error::other("the WAL queue is closed"),
            })
        }
    }

    /// A real temp Git repository, a real `127.0.0.1` IPC server, and a recorded event sink.
    struct Harness {
        repo: TempRepo,
        ipc: Arc<RunningLocalIpc>,
        sink: Arc<RecordingSink>,
        worktrees_dir: PathBuf,
        _panel_dir: tempfile::TempDir,
    }

    impl Harness {
        async fn start() -> Self {
            let repo = TempRepo::init();
            let panel_dir = tempfile::tempdir().expect("panel dir");
            let home_dir = panel_dir.path().join("home");
            std::fs::create_dir_all(&home_dir).expect("home dir");

            let config = LocalIpcConfig::new(
                panel_dir.path().join(IPC_TOKEN_FILE),
                repo.root().to_path_buf(),
                home_dir,
            );
            let sink = Arc::new(RecordingSink::default());
            let ipc = Arc::new(
                LocalIpcServer::start(config, sink.clone())
                    .await
                    .expect("start the IPC server"),
            );
            let worktrees_dir = panel_dir.path().join("worktrees");
            Self {
                repo,
                ipc,
                sink,
                worktrees_dir,
                _panel_dir: panel_dir,
            }
        }

        fn manager(&self) -> WorktreeManager {
            WorktreeManager::with_worktrees_dir(self.repo.root(), self.worktrees_dir.clone())
        }

        fn runner(&self, driver: Arc<dyn AgentDriver>, timeout: Duration) -> ExploreCompareRunner {
            self.runner_with_sink(driver, self.sink.clone(), timeout)
        }

        fn runner_with_sink(
            &self,
            driver: Arc<dyn AgentDriver>,
            sink: Arc<dyn OutboundEventSink>,
            timeout: Duration,
        ) -> ExploreCompareRunner {
            ExploreCompareRunner::new(
                self.manager(),
                driver,
                self.ipc.clone(),
                sink,
                PathBuf::from(TEST_AGENT_BINARY),
            )
            .with_timeout(timeout)
        }

        fn snapshot_path(&self, round: u32) -> PathBuf {
            self.snapshot_path_for(BRIEF_ID, Stage2RoundKind::Explore, round)
        }

        fn snapshot_path_for(&self, brief_id: &str, kind: Stage2RoundKind, round: u32) -> PathBuf {
            self.worktrees_dir
                .join(PROJECT_ID)
                .join(format!("{brief_id}-stage2-{}-r{round}", kind.as_str()))
        }

        /// A Stage 2.1 submission that cites the repository the way an agent would, so the scrubbed
        /// event proves the `local_ipc` gate ran.
        fn explore_submission(&self, request: &Stage2RunRequest) -> LocalIpcRequest {
            let repo_root = self.repo.root().display().to_string();
            LocalIpcRequest::Stage2SubmitExplore(Stage2ExploreSubmitRequest {
                session_id: request.session_id(),
                brief_id: request.brief_id.clone(),
                proposal_round: request.proposal_round,
                head_commit_sha: request.head_commit_sha.clone(),
                repo_facts: SanitizedRepoFacts {
                    brief_id: request.brief_id.clone(),
                    head_commit_sha: request.head_commit_sha.clone(),
                    public_contracts: vec![PublicContractFact {
                        path: format!("{repo_root}/src/lib.rs"),
                        item_kind: ContractItemKind::Function,
                        signature: "pub fn baseline() -> u8".to_string(),
                    }],
                    constraints_and_debt: vec!["the snapshot is read-only".to_string()],
                },
                worker_proposal: sample_proposal(),
                grill_questions: vec![],
                exposed_files: vec![],
                domain_doc_draft: None,
            })
        }

        /// A Stage 2.3 submission carrying a complete, validated decision package.
        fn compare_submission(&self, request: &Stage2RunRequest) -> LocalIpcRequest {
            LocalIpcRequest::Stage2SubmitCompare(Stage2CompareSubmitRequest {
                session_id: request.session_id(),
                brief_id: request.brief_id.clone(),
                proposal_round: request.proposal_round,
                head_commit_sha: request.head_commit_sha.clone(),
                report: sample_report(
                    &request.brief_id,
                    request.proposal_round,
                    &request.head_commit_sha,
                ),
            })
        }
    }

    fn explore_request(head: &str) -> Stage2RunRequest {
        Stage2RunRequest::explore(
            PROJECT_ID,
            BRIEF_ID,
            1,
            head,
            "explore the snapshot and submit sanitized facts",
        )
    }

    // -- tests ------------------------------------------------------------

    #[tokio::test]
    async fn runs_stage2_explore_in_a_readonly_snapshot_and_enqueues_the_scrubbed_event() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::Submit(Box::new(harness.explore_submission(&request))),
            Arc::clone(&diary),
        ));
        let runner = harness.runner(driver, Duration::from_secs(30));

        let outcome = runner
            .run(request.clone())
            .await
            .expect("the round succeeds");

        // The agent was spawned for exactly this round, inside the snapshot, wired to local_ipc.
        let spawn = diary.spawn();
        assert_eq!(spawn.session_id, request.session_id());
        assert_eq!(
            spawn.profile,
            AgentSessionProfile::Stage2ReadOnly {
                round: 1,
                is_compare: false
            }
        );
        assert_eq!(spawn.cwd, harness.snapshot_path(1));
        assert_eq!(spawn.ipc_url, harness.ipc.base_url());
        assert_eq!(spawn.ipc_token, harness.ipc.token());
        assert_eq!(
            diary.prompts.lock().unwrap().as_slice(),
            std::slice::from_ref(&request.prompt)
        );

        // Inside the snapshot the agent could read the committed tree and could not write it.
        let probes = diary.probes();
        assert_eq!(probes.len(), 1);
        assert_eq!(
            probes[0].tracked_file.as_deref(),
            Some("pub fn baseline() -> u8 {\n    1\n}\n")
        );
        assert_eq!(
            probes[0].write_error.as_deref(),
            Some("PermissionDenied"),
            "the OS denied the write inside the snapshot"
        );

        // The submission passed the in-turn gate.
        let submissions = diary.submissions();
        assert_eq!(submissions.len(), 1);
        assert_eq!(submissions[0].0, 200, "body: {}", submissions[0].1);

        // The queued event carries the scrubbed artifact, not the agent's raw bytes.
        let events = harness.sink.events();
        assert_eq!(events.len(), 1, "exactly one completion event");
        let WorkerEvent::Stage2ExploreCompleted(event) = &events[0] else {
            panic!(
                "expected a Stage2ExploreCompleted event, got {:?}",
                events[0]
            );
        };
        assert_eq!(event.brief_id, BRIEF_ID);
        assert_eq!(event.proposal_round, 1);
        assert_eq!(
            event.repo_facts.public_contracts[0].path, "<REPO_ROOT>/src/lib.rs",
            "the local_ipc gate rewrote the repository root"
        );
        assert_eq!(outcome.event, events[0]);
        assert_eq!(outcome.envelope.seq_id, 1);
        assert_eq!(outcome.session_id, request.session_id());
        assert_eq!(outcome.snapshot_path, harness.snapshot_path(1));

        // Teardown: the snapshot is gone and no longer registered with Git.
        assert!(!harness.snapshot_path(1).exists());
        assert!(!harness
            .repo
            .worktrees()
            .contains(harness.snapshot_path(1).to_str().expect("utf-8")));
        assert_eq!(diary.aborts(), 1, "the session was stopped");
    }

    #[tokio::test]
    async fn runs_stage2_compare_in_a_readonly_snapshot_and_enqueues_the_report() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = Stage2RunRequest::compare(
            PROJECT_ID,
            BRIEF_ID,
            2,
            head,
            "compare the proposals and decompose the ticket DAG",
        );
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::Submit(Box::new(harness.compare_submission(&request))),
            Arc::clone(&diary),
        ));
        let runner = harness.runner(driver, Duration::from_secs(30));

        let outcome = runner
            .run(request.clone())
            .await
            .expect("the round succeeds");

        assert_eq!(
            diary.spawn().profile,
            AgentSessionProfile::Stage2ReadOnly {
                round: 2,
                is_compare: true
            }
        );
        assert_eq!(diary.submissions()[0].0, 200);
        let events = harness.sink.events();
        let WorkerEvent::Stage2CompareCompleted(event) = &events[0] else {
            panic!(
                "expected a Stage2CompareCompleted event, got {:?}",
                events[0]
            );
        };
        assert_eq!(event.brief_id, BRIEF_ID);
        assert_eq!(event.proposal_round, 2);
        assert_eq!(event.report.execution_plan.tickets.len(), 1);
        assert_eq!(
            event.report.rejected_from_mcp[0].code_reference,
            "<REPO_ROOT>/GLOSSARY.md:1"
        );
        assert_eq!(outcome.event, events[0]);
        assert!(!harness
            .snapshot_path_for(BRIEF_ID, Stage2RoundKind::Compare, 2)
            .exists());
    }

    #[tokio::test]
    async fn a_round_that_ends_without_submitting_fails_and_still_reclaims_the_snapshot() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::EndWithoutSubmit,
            Arc::clone(&diary),
        ));
        let runner = harness.runner(driver, Duration::from_secs(30));

        let error = runner
            .run(request)
            .await
            .expect_err("an agent that dies without submitting must fail the round");

        assert!(
            matches!(
                error,
                Stage2RunError::SessionEndedWithoutSubmission { ref session_id, kind: Stage2RoundKind::Explore }
                    if session_id == &explore_request(&head).session_id()
            ),
            "unexpected error: {error:?}"
        );
        assert!(diary.submissions().is_empty());
        assert!(
            matches!(
                harness.sink.events().as_slice(),
                [WorkerEvent::Stage2Failed(event)]
                    if event.brief_id == BRIEF_ID
                        && event.proposal_round == 1
                        && event.substate == Stage2SubState::WorkerExploring
                        && event.error.contains("ended without a validated submission")
            ),
            "a dead session reports Stage2Failed so the Hub can open its recovery card: {:?}",
            harness.sink.events()
        );
        assert!(
            !harness.snapshot_path(1).exists(),
            "the snapshot is reclaimed"
        );
        assert_eq!(diary.aborts(), 1);
    }

    /// (ticket 26 / #28 territory) A rejected prompt ends the round at once instead of waiting out the
    /// Stage 2 timeout for a session that never started.
    #[tokio::test]
    async fn a_rejected_prompt_fails_the_round_immediately() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::RejectPrompt("Agent is already processing. Specify streamingBehavior."),
            Arc::clone(&diary),
        ));
        // A timeout far longer than the test: only an immediate failure can pass.
        let runner = harness.runner(driver, Duration::from_secs(30));

        let started = std::time::Instant::now();
        let error = runner
            .run(request)
            .await
            .expect_err("a rejected prompt produces no submission");

        match error {
            Stage2RunError::RejectedPrompt { error, kind, .. } => {
                assert_eq!(kind, Stage2RoundKind::Explore);
                assert!(
                    error.contains("streamingBehavior"),
                    "pi's own message is surfaced: {error}"
                );
            }
            other => panic!("expected RejectedPrompt, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(diary.submissions().is_empty());
        assert!(
            matches!(
                harness.sink.events().as_slice(),
                [WorkerEvent::Stage2Failed(event)]
                    if event.error.contains("had its prompt rejected")
            ),
            "the Hub still gets a Stage2Failed so it can open its recovery card: {:?}",
            harness.sink.events()
        );
        assert!(
            !harness.snapshot_path(1).exists(),
            "the snapshot is reclaimed"
        );
        assert_eq!(diary.aborts(), 1);
    }

    #[tokio::test]
    async fn a_failed_comparison_round_reports_the_comparing_substate() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = Stage2RunRequest::compare(
            PROJECT_ID,
            BRIEF_ID,
            1,
            head,
            "compare the proposals and decompose the ticket DAG",
        );
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::EndWithoutSubmit,
            Arc::clone(&diary),
        ));
        // A failure summary that quotes the repository path must leave as `<REPO_ROOT>/…`: the report
        // is an outbound payload and earns the same L2 rewriting as every completion.
        let runner = harness
            .runner(driver, Duration::from_secs(30))
            .with_sanitizer(Sanitizer::new(
                crate::SanitizerConfig::new(&harness.repo.root, &harness.repo.root)
                    .with_enabled(true),
            ));

        runner
            .run(request)
            .await
            .expect_err("a comparison that dies without submitting fails the round");

        let events = harness.sink.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(
            matches!(
                &events[0],
                WorkerEvent::Stage2Failed(event)
                    if event.substate == Stage2SubState::WorkerComparing
                        && event.proposal_round == 1
                        && !event.error.contains(harness.repo.root.to_str().expect("utf-8"))
            ),
            "the comparison failure names `WorkerComparing` and carries no local path: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_timed_out_round_aborts_the_session_and_reclaims_the_snapshot() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::AwaitGateForEver,
            Arc::clone(&diary),
        ));
        let runner = harness.runner(driver, Duration::from_millis(150));

        let outcome = runner.run(request).await;

        let error = outcome.expect_err("a stalled round must time out");
        assert!(
            matches!(
                error,
                Stage2RunError::TimedOut {
                    kind: Stage2RoundKind::Explore,
                    ..
                }
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(diary.aborts(), 1, "the stalled session was aborted");
        assert!(
            !harness.snapshot_path(1).exists(),
            "the snapshot is reclaimed after a timeout"
        );
        assert!(!harness
            .repo
            .worktrees()
            .contains(harness.snapshot_path(1).to_str().expect("utf-8")));
        assert_eq!(harness.repo.read("README.md"), "baseline\n");
    }

    #[tokio::test]
    async fn concurrent_edits_in_the_main_working_tree_are_untouched_by_the_snapshot_run() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::AwaitGateThenSubmit(Box::new(harness.explore_submission(&request))),
            Arc::clone(&diary),
        ));
        let runner = Arc::new(harness.runner(driver, Duration::from_secs(30)));

        let run = tokio::spawn({
            let runner = Arc::clone(&runner);
            let request = request.clone();
            async move { runner.run(request).await }
        });

        // The agent is now working inside the snapshot; edit the developer's checkout meanwhile.
        diary.prompt_seen.notified().await;
        harness
            .repo
            .write("src/lib.rs", "pub fn in_progress() -> u8 {\n    9\n}\n");
        harness.repo.write("notes.md", "uncommitted scratch\n");
        diary.gate.notify_one();

        let outcome = run
            .await
            .expect("the run task joins")
            .expect("the round succeeds");

        // The exploration saw HEAD, not the developer's in-progress edit.
        let probes = diary.probes();
        assert_eq!(
            probes[0].tracked_file.as_deref(),
            Some("pub fn baseline() -> u8 {\n    1\n}\n"),
            "the snapshot is cut from the committed HEAD"
        );
        assert_eq!(probes[0].write_error.as_deref(), Some("PermissionDenied"));
        let WorkerEvent::Stage2ExploreCompleted(event) = &outcome.event else {
            panic!("expected a Stage2ExploreCompleted event");
        };
        assert_eq!(
            event.repo_facts.public_contracts[0].signature,
            "pub fn baseline() -> u8"
        );

        // The developer's uncommitted work is byte-for-byte intact.
        assert_eq!(
            harness.repo.read("src/lib.rs"),
            "pub fn in_progress() -> u8 {\n    9\n}\n"
        );
        assert_eq!(harness.repo.read("notes.md"), "uncommitted scratch\n");
        assert!(
            !harness.repo.root().join("probe-write.txt").exists(),
            "the agent's failed write never landed in the main working tree"
        );
        assert!(!harness.snapshot_path(1).exists());
    }

    /// A submission that arrives after the snapshot's parent directory was made unwritable: the
    /// round completed, so the event must still reach `hub_link`, and the leak must be reported.
    #[tokio::test]
    async fn a_teardown_failure_does_not_discard_the_validated_submission() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::AwaitGateThenSubmit(Box::new(harness.explore_submission(&request))),
            Arc::clone(&diary),
        ));
        let runner = Arc::new(harness.runner(driver, Duration::from_secs(30)));

        let run = tokio::spawn({
            let runner = Arc::clone(&runner);
            let request = request.clone();
            async move { runner.run(request).await }
        });

        diary.prompt_seen.notified().await;
        // Make the snapshot's parent directory undeletable, so `git worktree remove` and the
        // `remove_dir_all` fallback both fail after the round has already produced its artifact.
        let parent = harness.worktrees_dir.join(PROJECT_ID);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555))
            .expect("lock the snapshot parent");
        diary.gate.notify_one();

        let outcome = run
            .await
            .expect("the run task joins")
            .expect("the round completed");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))
            .expect("unlock the snapshot parent");

        assert!(
            outcome.snapshot_teardown_failure.is_some(),
            "the teardown failure is reported: {outcome:?}"
        );
        assert_eq!(
            harness.sink.events().len(),
            1,
            "the validated submission still reaches hub_link"
        );
        assert!(matches!(
            harness.sink.events()[0],
            WorkerEvent::Stage2ExploreCompleted(_)
        ));
        // The next round on the same deterministic path reclaims what the failed teardown left.
        let reclaimed = harness
            .manager()
            .create_readonly_snapshot(PROJECT_ID, BRIEF_ID, "explore", &head, 1)
            .await
            .expect("the leftover snapshot is reclaimed");
        reclaimed
            .release()
            .await
            .expect("release the reclaimed snapshot");
    }

    #[tokio::test]
    async fn a_closed_artifact_pipeline_fails_the_round_deterministically() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::EndWithoutSubmit,
            Arc::clone(&diary),
        ));
        // A server whose accepted-artifact channel is already closed: no submission can ever arrive,
        // and the deterministic `biased` ordering reports that rather than the session-ended race.
        let runner = ExploreCompareRunner::new(
            harness.manager(),
            driver,
            Arc::new(ClosedPipelineIpc),
            harness.sink.clone(),
            PathBuf::from(TEST_AGENT_BINARY),
        )
        .with_timeout(Duration::from_secs(30));

        let error = runner
            .run(request)
            .await
            .expect_err("no artifact can arrive");
        assert!(
            matches!(error, Stage2RunError::ArtifactPipelineClosed),
            "unexpected error: {error:?}"
        );
        assert!(
            !harness.snapshot_path(1).exists(),
            "the snapshot is reclaimed"
        );
        assert!(
            matches!(
                harness.sink.events().as_slice(),
                [WorkerEvent::Stage2Failed(event)]
                    if event.error.contains("accepted-artifact channel closed")
            ),
            "a closed pipeline is reported to the Hub too: {:?}",
            harness.sink.events()
        );
    }

    #[tokio::test]
    async fn an_outbound_queue_failure_is_reported_after_the_snapshot_is_reclaimed() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::Submit(Box::new(harness.explore_submission(&request))),
            Arc::clone(&diary),
        ));
        let runner =
            harness.runner_with_sink(driver, Arc::new(BrokenSink), Duration::from_secs(30));

        let error = runner
            .run(request)
            .await
            .expect_err("a failed enqueue must fail the round");
        assert!(
            matches!(error, Stage2RunError::Outbound(_)),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            diary.submissions()[0].0,
            200,
            "the submission itself was accepted"
        );
        assert!(
            !harness.snapshot_path(1).exists(),
            "the snapshot is reclaimed even when the queue refuses the event"
        );
    }

    #[tokio::test]
    async fn an_unusable_request_fails_before_any_snapshot_or_session_exists() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::EndWithoutSubmit,
            Arc::clone(&diary),
        ));
        let runner = harness.runner(driver, Duration::from_secs(30));

        let error = runner
            .run(Stage2RunRequest::explore(
                PROJECT_ID, BRIEF_ID, 1, &head, "  ",
            ))
            .await
            .expect_err("an empty prompt cannot run");
        assert!(
            matches!(error, Stage2RunError::InvalidRequest(_)),
            "unexpected error: {error:?}"
        );
        assert!(
            diary.spawns.lock().unwrap().is_empty(),
            "no session was spawned"
        );
        assert!(
            !harness.snapshot_path(1).exists(),
            "no snapshot was created"
        );
    }

    #[tokio::test]
    async fn stage2_spawn_forwards_extension_paths_and_brief_id() {
        let harness = Harness::start().await;
        let head = harness.repo.head_sha();
        let request = explore_request(&head);
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::Submit(Box::new(harness.explore_submission(&request))),
            Arc::clone(&diary),
        ));
        let extension = PathBuf::from("/opt/panel/pi-panel-bridge/src/index.ts");
        let runner = harness
            .runner(driver, Duration::from_secs(30))
            .with_extension_paths(vec![extension.clone()]);

        runner
            .run(request)
            .await
            .expect("the round succeeds with extension paths wired");

        let spawn = diary.spawn();
        assert_eq!(spawn.extension_paths, vec![extension]);
        assert_eq!(spawn.brief_id.as_deref(), Some(BRIEF_ID));
    }

    struct FailingSpawnDriver;

    #[async_trait]
    impl AgentDriver for FailingSpawnDriver {
        async fn spawn(
            &self,
            _cfg: SpawnConfig,
        ) -> Result<Box<dyn crate::drivers::ManagedAgentSession>, DriverError> {
            Err(DriverError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "pi binary missing",
            )))
        }
    }

    #[tokio::test]
    async fn worktree_and_spawn_failures_emit_stage2_failed() {
        let harness = Harness::start().await;

        // 1. Worktree failure (unknown commit) still emits Stage2Failed.
        let diary = Arc::new(Diary::default());
        let driver = Arc::new(ScriptedDriver::new(
            Step::EndWithoutSubmit,
            Arc::clone(&diary),
        ));
        let runner = harness.runner(driver, Duration::from_secs(30));
        let error = runner
            .run(explore_request("0123456789abcdef"))
            .await
            .expect_err("unknown commit fails");
        assert!(matches!(error, Stage2RunError::Worktree(_)), "{error:?}");
        assert!(
            matches!(
                harness.sink.events().last(),
                Some(WorkerEvent::Stage2Failed(event))
                    if event.brief_id == BRIEF_ID
                        && event.substate == Stage2SubState::WorkerExploring
                        && event.error.contains("read-only snapshot failed")
            ),
            "worktree creation failure must emit Stage2Failed: {:?}",
            harness.sink.events()
        );

        // 2. Driver spawn failure also emits Stage2Failed and reclaims the snapshot.
        let head = harness.repo.head_sha();
        let runner = harness.runner(Arc::new(FailingSpawnDriver), Duration::from_secs(30));
        let error = runner
            .run(explore_request(&head))
            .await
            .expect_err("missing binary fails");
        assert!(matches!(error, Stage2RunError::Driver(_)), "{error:?}");
        assert!(!harness.snapshot_path(1).exists());
        assert!(
            matches!(
                harness.sink.events().last(),
                Some(WorkerEvent::Stage2Failed(event))
                    if event.brief_id == BRIEF_ID
                        && event.error.contains("agent session failed")
            ),
            "driver.spawn failure must emit Stage2Failed: {:?}",
            harness.sink.events()
        );
    }

    #[test]
    fn completed_events_stamp_authoritative_request_metadata() {
        let head = "0123456789abcdef0123456789abcdef01234567";

        let explore_req = Stage2RunRequest::explore(PROJECT_ID, BRIEF_ID, 2, head, "explore");
        let drifted_facts = SanitizedRepoFacts {
            brief_id: "brief-short-slug".into(),
            head_commit_sha: head.into(),
            public_contracts: Vec::new(),
            constraints_and_debt: Vec::new(),
        };
        let explore_accepted = Stage2ExploreAccepted {
            session_id: "sess-explore".into(),
            scrubbed_repo_facts: drifted_facts,
            scrubbed_worker_proposal: sample_proposal(),
            scrubbed_grill_questions: vec![],
            scrubbed_exposed_files: vec![],
        };
        let draft = DomainDocDraft {
            glossary_updates: vec![panel_protocol::GlossaryEntryDraft {
                term: "Spec Query".into(),
                definition: "Read-only pi query".into(),
                section: None,
            }],
            adr_drafts: vec![],
        };
        let WorkerEvent::Stage2ExploreCompleted(explore_event) =
            explore_completed_event(&explore_req, &explore_accepted, Some(draft.clone()))
        else {
            panic!("expected Stage2ExploreCompleted");
        };
        assert_eq!(explore_event.brief_id, BRIEF_ID);
        assert_eq!(explore_event.proposal_round, 2);
        assert_eq!(explore_event.repo_facts.brief_id, BRIEF_ID);
        assert_eq!(explore_event.domain_doc_draft, Some(draft.clone()));

        let compare_req = Stage2RunRequest::compare(PROJECT_ID, BRIEF_ID, 3, head, "compare");
        let mut drifted_report = sample_report("wrong-brief", 99, head);
        drifted_report.project_id = "wrong-project".into();
        drifted_report.domain_doc_draft = Some(draft.clone());
        let compare_accepted = Stage2CompareAccepted {
            session_id: "sess-compare".into(),
            scrubbed_report: drifted_report,
        };
        let WorkerEvent::Stage2CompareCompleted(compare_event) =
            compare_completed_event(&compare_req, &compare_accepted)
        else {
            panic!("expected Stage2CompareCompleted");
        };
        assert_eq!(compare_event.brief_id, BRIEF_ID);
        assert_eq!(compare_event.proposal_round, 3);
        assert_eq!(compare_event.report.project_id, PROJECT_ID);
        assert_eq!(compare_event.report.brief_id, BRIEF_ID);
        assert_eq!(compare_event.report.proposal_round, 3);
        assert_eq!(compare_event.report.domain_doc_draft, Some(draft));
    }
}
