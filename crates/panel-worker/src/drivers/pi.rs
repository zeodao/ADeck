//! `PiDriver` — the `pi --mode rpc` subprocess supervisor.
//!
//! `pi` runs as a long-lived child process: JSONL commands go in on `stdin`, JSONL events come
//! back on `stdout`, and diagnostics on `stderr` (never parsed). This driver owns that child's
//! whole life: the command line that decides which tools even exist inside it, the `PANEL_*`
//! environment the L1 bridge reads, prompt and feedback injection, the telemetry broadcast, and
//! the process-group kill that guarantees nothing outlives an abort.
//!
//! ```text
//! panel-worker ──stdin JSONL──▶ pi --mode rpc ──stdout JSONL──▶ broadcast<AgentTelemetryEvent>
//!                prompt/feedback/abort              agent_start / tool_execution_* / turn_end …
//! ```
//!
//! # Tool unloading is physical, not advisory
//!
//! `Stage2ReadOnly` is spawned with
//! `--tools read,grep,find,ls,git_ro_query,submit_stage2_explore|compare`. `pi --tools` *replaces*
//! the whole selection, so `bash`, `edit`, and `write` do not exist in that process: a Stage 2 agent
//! cannot mutate the repository or execute a shell even if its prompt is subverted. Stage 2's
//! read-only Git access comes from the L1 `git_ro_query` tool instead — and the L1 tools have to be
//! named in `--tools` too, because the flag governs extension tools as well.
//!
//! # `Stage3Ticket` keeps the full tool set on purpose
//!
//! `--tools` also governs extension tools, so narrowing it for a Stage 3 session would silently
//! disable the L1 tools the session needs (`ask_human_decision`, …). A ticket is *meant* to edit
//! code; the boundary is `PANEL_OWNED_PATHS`, which the L1 `tool_call` hook enforces before a write
//! happens, plus Phase A's `git diff --name-only` check afterwards.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;

use super::process_group;
use super::rpc::RpcCommand;
use super::telemetry::{self, AgentTelemetryEvent};
use super::{
    AgentDiagnostic, AgentDriver, AgentSessionProfile, DriverError, ManagedAgentSession,
    PiSessionIdentity, SpawnConfig,
};

/// The environment variable carrying the managed session's unique id.
///
/// Its presence is also the L1 bridge's managed/unmanaged switch: with it set, the bridge stays
/// silent so this driver remains the single lifecycle reporter.
pub const PANEL_SESSION_ID: &str = "PANEL_SESSION_ID";

/// The environment variable naming the session's role profile (`stage2_explore`,
/// `stage2_compare`, or `implement_flow_orchestrator`).
pub const PANEL_PROFILE: &str = "PANEL_PROFILE";

/// The environment variable carrying the Worker's loopback IPC base URL.
pub const PANEL_IPC_URL: &str = "PANEL_IPC_URL";

/// The environment variable carrying the `0600` IPC token the L1 bridge sends back.
pub const PANEL_IPC_TOKEN: &str = "PANEL_IPC_TOKEN";

/// The environment variable naming the parent orchestrator's PID for `implement_flow_orchestrator`
/// sessions so `pi-subagents` child processes do not register `ask_human_decision` or hijack
/// session lifecycle (`ADR-0014`).
pub const PANEL_ORCHESTRATOR_PID: &str = "PANEL_ORCHESTRATOR_PID";
/// Comma-separated owned path globs injected for `stage2_grill` L1 write guard.
pub const PANEL_OWNED_PATHS: &str = "PANEL_OWNED_PATHS";

/// The environment variable naming the requirement brief a brief-scoped session works for.
pub const PANEL_BRIEF_ID: &str = "PANEL_BRIEF_ID";

/// The `pi` mode flag value that selects the JSONL RPC protocol.
const RPC_MODE: &str = "rpc";

/// How long a session may take to exit after a graceful abort before its group is killed.
pub const DEFAULT_ABORT_GRACE_PERIOD: Duration = Duration::from_secs(5);

/// Telemetry fan-out depth. A slow subscriber sees `RecvError::Lagged` rather than stalling the
/// child's stdout reader, because blocking the pipe would stall the agent itself.
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// How long `session_identity` waits for the child's `get_state` response before giving up.
///
/// Generous because a busy run delays protocol records, but bounded: a caller probing identity
/// while deciding whether to keep a hosted session alive must not hang on it.
const GET_STATE_TIMEOUT: Duration = Duration::from_secs(10);

/// `stderr` fan-out depth; diagnostics are far rarer than telemetry.
const DIAGNOSTIC_CHANNEL_CAPACITY: usize = 64;

/// The `pi --mode rpc` driver.
#[derive(Debug, Clone)]
pub struct PiDriver {
    abort_grace_period: Duration,
}

impl Default for PiDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl PiDriver {
    /// A driver with the default abort grace period.
    pub fn new() -> Self {
        Self {
            abort_grace_period: DEFAULT_ABORT_GRACE_PERIOD,
        }
    }

    /// Override how long `abort` waits for a cooperative exit before killing the process group.
    pub fn with_abort_grace_period(mut self, period: Duration) -> Self {
        self.abort_grace_period = period;
        self
    }

    /// Spawn a session and keep the concrete handle, for callers that need `pi`-specific detail.
    pub async fn spawn_session(&self, cfg: SpawnConfig) -> Result<PiManagedSession, DriverError> {
        let (raw_program, raw_args): (std::ffi::OsString, Vec<std::ffi::OsString>) = if cfg!(unix)
            && matches!(
                cfg.profile,
                AgentSessionProfile::ImplementFlowOrchestrator
                    | AgentSessionProfile::Stage2Grill { .. }
            ) {
            let mut args = vec![
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from("export PANEL_ORCHESTRATOR_PID=$$; exec \"$0\" \"$@\""),
                cfg.pi_binary_path.as_os_str().to_os_string(),
            ];
            args.extend(command_args(&cfg).into_iter().map(std::ffi::OsString::from));
            (std::ffi::OsString::from("/bin/sh"), args)
        } else {
            let args = command_args(&cfg)
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect();
            (cfg.pi_binary_path.as_os_str().to_os_string(), args)
        };
        let (program, args) =
            crate::sandbox::wrap_command(cfg.sandbox.as_ref(), &raw_program, &raw_args)?;
        let mut command = Command::new(program);
        command.args(args);
        command
            .current_dir(&cfg.cwd)
            .envs(panel_environment(&cfg))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // A new process group lets the supervisor kill the agent *and* everything it spawned.
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn()?;
        let pid = child
            .id()
            .ok_or(DriverError::MissingChildHandle("process id"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or(DriverError::MissingChildHandle("stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or(DriverError::MissingChildHandle("stdout"))?;
        let (diagnostics, _) = broadcast::channel(DIAGNOSTIC_CHANNEL_CAPACITY);
        if let Some(stderr) = child.stderr.take() {
            drain_stderr(cfg.session_id.clone(), stderr, diagnostics.clone());
        }

        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (exit_signal_tx, exit_signal_rx) = oneshot::channel();
        let pending_requests: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let reader = spawn_event_reader(
            cfg.session_id.clone(),
            stdout,
            events.clone(),
            pending_requests.clone(),
            exit_signal_tx,
        );

        Ok(PiManagedSession {
            session_id: cfg.session_id,
            child,
            pid,
            stdin: Some(stdin),
            events,
            diagnostics,
            reader,
            exit_signal: Some(exit_signal_rx),
            abort_grace_period: self.abort_grace_period,
            next_command_sequence: 0,
            pending_requests,
            cached_identity: None,
            reaped: false,
            #[cfg(test)]
            group_signals: 0,
        })
    }
}

#[async_trait]
impl AgentDriver for PiDriver {
    async fn spawn(&self, cfg: SpawnConfig) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
        Ok(Box::new(self.spawn_session(cfg).await?))
    }
}

/// The exact argument vector `pi` is spawned with for `cfg`.
///
/// `Stage2ReadOnly` gets `--mode rpc --extension … --tools read,grep,find,ls,git_ro_query,…`;
/// `Stage3Ticket` gets `--mode rpc --extension …` and keeps the full tool set (see the module docs
/// for why). Every configured extension is passed with its own `--extension <path>` pair, because
/// `pi` only registers the tools of the extensions it was told to load — a `pi` started without
/// `pi-panel-bridge` has no `tool_call` guard and no `submit_stage2_*` tool at all.
pub fn command_args(cfg: &SpawnConfig) -> Vec<String> {
    let mut args = vec!["--mode".to_owned(), RPC_MODE.to_owned()];
    for extension in &cfg.extension_paths {
        args.push("--extension".to_owned());
        args.push(extension.display().to_string());
    }
    if let Some(tools) = cfg.profile.tool_allowlist() {
        args.push("--tools".to_owned());
        args.push(tools);
    }
    args
}

/// The `PANEL_*` environment injected into the child.
///
/// `PANEL_ORCHESTRATOR_PID` is injected at `exec` time for `ImplementFlowOrchestrator` sessions so
/// `pi-subagents` child processes can distinguish themselves from the parent orchestrator.
pub fn panel_environment(cfg: &SpawnConfig) -> Vec<(String, String)> {
    let mut environment = vec![
        (PANEL_SESSION_ID.to_owned(), cfg.session_id.clone()),
        (
            PANEL_PROFILE.to_owned(),
            cfg.profile.panel_profile().to_owned(),
        ),
        (PANEL_IPC_URL.to_owned(), cfg.ipc_url.clone()),
        (PANEL_IPC_TOKEN.to_owned(), cfg.ipc_token.clone()),
    ];
    // A brief-scoped session owes the bridge its requirement brief (`docs/adr/0011-…`).
    if let Some(brief_id) = &cfg.brief_id {
        environment.push((PANEL_BRIEF_ID.to_owned(), brief_id.clone()));
    }
    if let AgentSessionProfile::Stage2Grill { brief_id } = &cfg.profile {
        if cfg.brief_id.is_none() {
            environment.push((PANEL_BRIEF_ID.to_owned(), brief_id.clone()));
        }
        environment.push((
            PANEL_OWNED_PATHS.to_owned(),
            format!("GLOSSARY.md,docs/adr/**,.scratch/{brief_id}/**"),
        ));
    }
    environment
}

/// Waiters for one outstanding RPC command, keyed by the command's correlation id.
type PendingRequests = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

/// One live `pi --mode rpc` session.
pub struct PiManagedSession {
    session_id: String,
    child: Child,
    pid: u32,
    stdin: Option<ChildStdin>,
    events: broadcast::Sender<AgentTelemetryEvent>,
    diagnostics: broadcast::Sender<AgentDiagnostic>,
    reader: JoinHandle<()>,
    /// Fires when the child's stdout closes, i.e. when the leader has exited but has not been
    /// reaped yet. That is the window in which its pid still reserves its process-group id.
    exit_signal: Option<oneshot::Receiver<()>>,
    abort_grace_period: Duration,
    next_command_sequence: u64,
    /// Outstanding RPC commands awaiting their `response`, shared with the stdout reader so it can
    /// hand each successful response to the command's waiter.
    pending_requests: PendingRequests,
    /// The identity answered by the first successful `get_state`, so repeated probes — e.g. one
    /// per subagent-liveness check — do not write another command per call.
    cached_identity: Option<PiSessionIdentity>,
    /// Set once this session has reaped its child. A reaped pid can be reused, so after that point
    /// the driver must never signal "its" process group again.
    reaped: bool,
    /// How many group signals this session has issued. Test instrumentation: it is the only way to
    /// observe that the `reaped` guard actually prevents a signal.
    #[cfg(test)]
    group_signals: u32,
}

impl PiManagedSession {
    /// The `PANEL_SESSION_ID` this session was spawned with.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The child's pid, which is also its process-group id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// How many process-group signals this session has issued so far (test instrumentation).
    #[cfg(test)]
    fn group_signals(&self) -> u32 {
        self.group_signals
    }

    async fn write_command(&mut self, command: &RpcCommand) -> Result<(), DriverError> {
        let frame = command.to_jsonl()?;
        let stdin = self.stdin.as_mut().ok_or(DriverError::StdinClosed)?;
        stdin.write_all(frame.as_bytes()).await?;
        // Flush now: a verification retry has to reach the agent immediately, not whenever the
        // pipe buffer happens to fill.
        stdin.flush().await?;
        Ok(())
    }

    fn next_command_id(&mut self) -> String {
        self.next_command_sequence += 1;
        format!("cmd-{}", self.next_command_sequence)
    }

    /// Kill the whole process group, unless this session already reaped its child.
    ///
    /// Every termination path — `abort` and `Drop` alike — goes through here so that the `reaped`
    /// guard cannot be bypassed: once this session has reaped its child, the pid may belong to
    /// someone else and must never be signalled again.
    fn terminate_group(&mut self) {
        if self.reaped {
            return;
        }
        #[cfg(test)]
        {
            self.group_signals += 1;
        }
        process_group::terminate_process_group(self.pid);
    }
}

#[async_trait]
impl ManagedAgentSession for PiManagedSession {
    async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError> {
        let command = RpcCommand::prompt(self.next_command_id(), message);
        self.write_command(&command).await
    }

    async fn inject_feedback(&mut self, message: &str) -> Result<(), DriverError> {
        let command = RpcCommand::feedback(self.next_command_id(), message);
        self.write_command(&command).await
    }

    async fn abort(&mut self) -> Result<(), DriverError> {
        let abort_command = RpcCommand::abort(self.next_command_id());
        // Best effort: a failed write means the child is already gone, which is the outcome the
        // caller wanted anyway, and the group signal below is what actually guarantees it.
        let _ = self.write_command(&abort_command).await;
        // Closing stdin is `pi`'s documented orderly-shutdown request.
        self.stdin.take();

        // Give the agent its grace period to exit on its own: closing stdout is how we observe
        // that without reaping it.
        if let Some(exit_signal) = self.exit_signal.take() {
            let _ = tokio::time::timeout(self.abort_grace_period, exit_signal).await;
        }

        // At this point the leader is either still running or an unreaped zombie, so its pid still
        // reserves its process-group id. Signalling the group can therefore only reach this
        // session's own processes, and it sweeps any descendant the agent left behind. The
        // `reaped` guard in `terminate_group` is what makes a *second* abort a no-op instead of a
        // SIGKILL aimed at a pid the OS may already have handed to an unrelated process group.
        self.terminate_group();
        let _ = self.child.wait().await;
        self.reaped = true;
        Ok(())
    }

    fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
        self.events.subscribe()
    }

    fn process_id(&self) -> Option<u32> {
        (!self.reaped).then_some(self.pid)
    }

    fn subscribe_diagnostics(&self) -> broadcast::Receiver<AgentDiagnostic> {
        self.diagnostics.subscribe()
    }

    async fn session_identity(&mut self) -> Result<Option<PiSessionIdentity>, DriverError> {
        // The identity is stable for the life of the process: never spend another command on it.
        if let Some(identity) = &self.cached_identity {
            return Ok(Some(identity.clone()));
        }

        let id = self.next_command_id();
        let (response_tx, response_rx) = oneshot::channel();
        self.pending_requests
            .lock()
            .expect("pending request map poisoned")
            .insert(id.clone(), response_tx);

        // A failed write means the child is gone; undo the registration so a stale entry cannot
        // hold the map, and surface the failure the caller can act on.
        let command = RpcCommand::get_state(&id);
        if let Err(error) = self.write_command(&command).await {
            self.pending_requests
                .lock()
                .expect("pending request map poisoned")
                .remove(&id);
            return Err(error);
        }

        let response = match tokio::time::timeout(GET_STATE_TIMEOUT, response_rx).await {
            Ok(Ok(response)) => Some(response),
            Ok(Err(_)) | Err(_) => None,
        };
        // Either the response arrived or the wait failed; in both cases the entry is spent.
        self.pending_requests
            .lock()
            .expect("pending request map poisoned")
            .remove(&id);

        let identity = response
            .as_ref()
            .and_then(PiSessionIdentity::from_get_state_data);
        match identity {
            Some(identity) => {
                self.cached_identity = Some(identity.clone());
                Ok(Some(identity))
            }
            None => {
                // "Unknown" is not "dead": the caller falls back to other liveness evidence.
                eprintln!(
                    "panel-worker: pi[{}] get_state answered without a usable session identity",
                    self.session_id
                );
                Ok(None)
            }
        }
    }
}

impl Drop for PiManagedSession {
    fn drop(&mut self) {
        // `kill_on_drop` reaps the leader; this takes its descendants too, so an aborted or
        // forgotten session leaves no orphan processes behind.
        self.terminate_group();
        self.reader.abort();
    }
}

fn spawn_event_reader(
    session_id: String,
    stdout: ChildStdout,
    events: broadcast::Sender<AgentTelemetryEvent>,
    pending_requests: PendingRequests,
    exit_signal: oneshot::Sender<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // `pi` frames records with LF only; a generic line reader would also split on U+2028.
        let mut lines = BufReader::new(stdout).lines();
        // Whether the most recent run was already closed by an `agent_end`. Starts `false` so a
        // child that dies before emitting anything is still reported as ended.
        let mut ended = false;
        let mut last_turn_message: Option<String> = None;
        while let Ok(Some(line)) = lines.next_line().await {
            // A successful `response` is command-channel traffic, not run telemetry: hand it to
            // the command's waiter and keep it off the telemetry broadcast entirely.
            if let Some((id, data)) = telemetry::parse_success_response(&line) {
                if let Some(waiter) = pending_requests
                    .lock()
                    .expect("pending request map poisoned")
                    .remove(&id)
                {
                    let _ = waiter.send(data);
                }
                continue;
            }
            if let Some(turn_msg) = telemetry::extract_turn_end_assistant_message(&line) {
                last_turn_message = Some(turn_msg);
            }
            if let Some(mut event) = telemetry::parse_stdout_line(&session_id, &line) {
                match &mut event {
                    // A fresh run re-opens the session: an earlier `agent_end` no longer means
                    // the process is finished.
                    AgentTelemetryEvent::SessionStarted { .. } => {
                        ended = false;
                        last_turn_message = None;
                    }
                    AgentTelemetryEvent::SessionEnded {
                        last_assistant_message,
                        ..
                    } => {
                        ended = true;
                        if last_assistant_message.is_none() {
                            *last_assistant_message = last_turn_message.take();
                        } else {
                            last_turn_message = None;
                        }
                    }
                    _ => {}
                }
                // No subscriber is not a failure, and a slow one must never stall the child.
                let _ = events.send(event);
            }
        }
        // Stdout closed. If no `agent_end` closed the run, the child crashed or was killed
        // mid-run; this stream is the sole authoritative lifecycle source, so it must still say
        // the session ended rather than leave subscribers unable to tell dead from running.
        if !ended {
            let _ = events.send(AgentTelemetryEvent::SessionEnded {
                session_id: session_id.clone(),
                will_retry: false,
                last_assistant_message: last_turn_message.take(),
            });
        }
        // No further run can ever start: say so unconditionally, whether or not the last run was
        // closed by `agent_end`. A hosted-session supervisor treats this — not `agent_end`, not
        // `agent_settled` — as the proof the process is gone.
        let _ = events.send(AgentTelemetryEvent::ProcessExited {
            session_id: session_id.clone(),
        });
        // The leader is gone (and, deliberately, still unreaped).
        let _ = exit_signal.send(());
    })
}

/// Consumes the child's `stderr` and forwards every line instead of discarding it.
///
/// Stdout is the protocol; `stderr` is diagnostics. It still has to be read, or a chatty child would
/// block on a full pipe — but reading it and throwing it away hides the one class of failure the
/// protocol never reports: a rejected command, a missing extension, an authentication error. Each
/// line is therefore echoed to this process's `stderr` (the daemon log) and broadcast to any
/// subscriber.
fn drain_stderr(
    session_id: String,
    stderr: ChildStderr,
    diagnostics: broadcast::Sender<AgentDiagnostic>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("panel-worker: pi[{session_id}] stderr: {line}");
            // No subscriber is not an error, and a slow one must never stall the child.
            let _ = diagnostics.send(AgentDiagnostic {
                session_id: session_id.clone(),
                line,
            });
        }
    });
}

// These tests drive real Unix subprocesses (executable bits, process-group isolation,
// `/proc/<pid>` liveness), so the module is gated exactly like `process_group`'s tests: the
// production code keeps its non-Unix fallback, the tests do not pretend to be portable.
#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::{json, Value};
    use tempfile::TempDir;
    use tokio::sync::broadcast::Receiver;

    use super::*;
    use crate::drivers::profile::{AgentSessionProfile, STAGE2_READ_ONLY_TOOLS};

    const MOCK_PI: &str = include_str!("testdata/mock_pi.sh");
    const SESSION_ID: &str = "sess-42";
    const BRIEF_ID: &str = "brief_9f3a1c2b7d4e5f60";
    /// `ETXTBSY`: the file being exec'd still has a write descriptor open somewhere.
    const TEXT_FILE_BUSY: i32 = 26;

    /// How the mock `pi` should behave; the three failures the driver must survive.
    #[derive(Debug, Clone, Copy, Default)]
    struct MockBehavior {
        /// Exit cleanly when the `abort` record arrives.
        exit_on_abort: bool,
        /// Leave a long-running descendant behind in the session's process group.
        background_child: bool,
        /// Die mid-run after `agent_start`, without ever emitting `agent_end`.
        crash_without_end: bool,
    }

    impl MockBehavior {
        /// A well-behaved agent that honours `abort`.
        fn cooperative() -> Self {
            Self {
                exit_on_abort: true,
                ..Self::default()
            }
        }

        /// An agent that ignores `abort` and leaves a descendant running.
        fn stubborn_with_descendant() -> Self {
            Self {
                background_child: true,
                ..Self::default()
            }
        }
    }

    /// A deterministic stand-in for `pi --mode rpc`, installed as an executable in a temp dir.
    struct MockPi {
        dir: TempDir,
        exe: PathBuf,
    }

    impl MockPi {
        fn install(behavior: MockBehavior) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let flag = |enabled: bool| if enabled { "1" } else { "0" };
            let script = MOCK_PI
                .replace("@DIR@", &dir.path().display().to_string())
                .replace("@EXIT_ON_ABORT@", flag(behavior.exit_on_abort))
                .replace("@BACKGROUND_CHILD@", flag(behavior.background_child))
                .replace("@CRASH_WITHOUT_END@", flag(behavior.crash_without_end));
            let exe = dir.path().join("pi");
            std::fs::write(&exe, script).expect("write mock pi");
            let mut permissions = std::fs::metadata(&exe).expect("stat").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&exe, permissions).expect("chmod mock pi");
            MockPi { dir, exe }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// Wait until `name` holds at least `count` complete lines, then return them.
        async fn wait_for_lines(&self, name: &str, count: usize) -> Vec<String> {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(text) = std::fs::read_to_string(self.path(name)) {
                    if text.ends_with('\n') {
                        let lines: Vec<String> = text
                            .lines()
                            .map(str::to_owned)
                            .filter(|l| !l.is_empty())
                            .collect();
                        if lines.len() >= count {
                            return lines;
                        }
                    }
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {count} line(s) in {name}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        async fn wait_for_line(&self, name: &str) -> String {
            self.wait_for_lines(name, 1).await.remove(0)
        }

        /// Spawn a session against this mock and keep the concrete handle.
        ///
        /// `exec` can fail with `ETXTBSY` when another test thread happens to fork while this
        /// thread's mock-script write is still referenced by the forked child, so the spawn is
        /// retried instead of flaking. It is an artefact of tests running in threads of one
        /// process; production never re-execs a file it just wrote.
        async fn spawn_session(
            &self,
            driver: &PiDriver,
            profile: AgentSessionProfile,
        ) -> PiManagedSession {
            for _ in 0..50 {
                match driver.spawn_session(self.config(profile.clone())).await {
                    Ok(session) => return session,
                    Err(DriverError::Io(error)) if error.raw_os_error() == Some(TEXT_FILE_BUSY) => {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Err(error) => panic!("spawn: {error}"),
                }
            }
            panic!("spawn: the mock pi stayed busy ({TEXT_FILE_BUSY}) after retries");
        }

        /// Spawn a session and hand it back as the trait object the scheduler sees.
        async fn spawn_boxed(
            &self,
            driver: &PiDriver,
            profile: AgentSessionProfile,
        ) -> Box<dyn ManagedAgentSession> {
            for _ in 0..50 {
                match driver.spawn(self.config(profile.clone())).await {
                    Ok(session) => return session,
                    Err(DriverError::Io(error)) if error.raw_os_error() == Some(TEXT_FILE_BUSY) => {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Err(error) => panic!("spawn: {error}"),
                }
            }
            panic!("spawn: the mock pi stayed busy ({TEXT_FILE_BUSY}) after retries");
        }

        fn config(&self, profile: AgentSessionProfile) -> SpawnConfig {
            SpawnConfig {
                session_id: SESSION_ID.to_owned(),
                cwd: self.dir.path().to_path_buf(),
                profile,
                ipc_url: "http://127.0.0.1:43117".to_owned(),
                ipc_token: "ipc-token-abc123".to_owned(),
                pi_binary_path: self.exe.clone(),
                extension_paths: vec![self.path("panel-bridge")],
                brief_id: Some(BRIEF_ID.to_owned()),
                sandbox: None,
            }
        }
    }

    fn stage2(round: u32) -> AgentSessionProfile {
        AgentSessionProfile::Stage2ReadOnly {
            round,
            is_compare: false,
        }
    }

    fn stage3() -> AgentSessionProfile {
        AgentSessionProfile::ImplementFlowOrchestrator
    }

    /// A config that needs no real process, for the pure command-line and environment tests.
    fn probe_config(profile: AgentSessionProfile) -> SpawnConfig {
        SpawnConfig {
            session_id: SESSION_ID.to_owned(),
            cwd: PathBuf::from("/tmp/worktree"),
            profile,
            ipc_url: "http://127.0.0.1:43117".to_owned(),
            ipc_token: "ipc-token-abc123".to_owned(),
            pi_binary_path: PathBuf::from("/usr/local/bin/pi"),
            extension_paths: Vec::new(),
            brief_id: Some(BRIEF_ID.to_owned()),
            sandbox: None,
        }
    }

    fn env_map(cfg: &SpawnConfig) -> BTreeMap<String, String> {
        panel_environment(cfg).into_iter().collect()
    }

    async fn next_event(rx: &mut Receiver<AgentTelemetryEvent>) -> AgentTelemetryEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for telemetry")
            .expect("telemetry channel closed")
    }

    /// Liveness comes from `panel-process`, not from `/proc/{pid}` alone: a killed descendant is a
    /// **zombie** under a container PID 1 that never reaps, and a bare `/proc` existence check would
    /// call it alive until the test timed out (`docs/specs/production-hardening-and-fixes.md` #22).
    fn alive(pid: u32) -> bool {
        panel_process::is_process_alive(pid)
    }

    async fn wait_until_dead(pid: u32) -> bool {
        panel_process::wait_until_process_dead(pid, Duration::from_secs(10))
    }

    async fn pid_from(mock: &MockPi, name: &str) -> u32 {
        mock.wait_for_line(name).await.trim().parse().expect("pid")
    }

    // ----- command line & environment -------------------------------------------------------

    #[test]
    fn stage2_read_only_command_line_unloads_bash_edit_and_write() {
        for is_compare in [false, true] {
            let cfg = probe_config(AgentSessionProfile::Stage2ReadOnly {
                round: 2,
                is_compare,
            });
            let args = command_args(&cfg);
            assert_eq!(args.len(), 4, "{args:?}");
            assert_eq!(args[0], "--mode");
            assert_eq!(args[1], "rpc");
            assert_eq!(args[2], "--tools");
            let tools: Vec<&str> = args[3].split(',').collect();
            for built_in in STAGE2_READ_ONLY_TOOLS {
                assert!(tools.contains(&built_in), "{built_in} must stay: {tools:?}");
            }
            for unloaded in ["bash", "edit", "write"] {
                assert!(
                    !tools.contains(&unloaded),
                    "{unloaded} must not exist in a Stage 2 process"
                );
            }
        }
    }

    /// `pi --tools` replaces the whole selection — extension tools included — so a Stage 2 session
    /// that lists only the built-ins gets a `pi@1.7.0` with no `git_ro_query` and no submit tool:
    /// it can neither read Git nor hand its artifact back, and the round dies (P0-2).
    #[test]
    fn stage2_command_line_keeps_the_l1_extension_tools_in_the_allowlist() {
        for (is_compare, submit) in [
            (false, "submit_stage2_explore"),
            (true, "submit_stage2_compare"),
        ] {
            let cfg = probe_config(AgentSessionProfile::Stage2ReadOnly {
                round: 1,
                is_compare,
            });
            let args = command_args(&cfg);
            let tools: Vec<&str> = args[3].split(',').collect();
            assert!(
                tools.contains(&"git_ro_query"),
                "Stage 2 reads Git through the L1 tool: {tools:?}"
            );
            assert!(
                tools.contains(&submit),
                "the {submit} tool is how the round submits: {tools:?}"
            );
            let other = if is_compare {
                "submit_stage2_explore"
            } else {
                "submit_stage2_compare"
            };
            assert!(
                !tools.contains(&other),
                "a round only offers its own submit tool: {tools:?}"
            );
        }
    }

    /// The bridge is what enforces the `tool_call` guard, so the session cannot be spawned without
    /// it (P0-1): every configured extension becomes one `--extension <path>` pair.
    #[test]
    fn every_configured_extension_is_passed_to_pi_as_an_extension_flag() {
        let mut cfg = probe_config(stage3());
        cfg.extension_paths = vec![
            PathBuf::from("/opt/panel/pi-panel-bridge"),
            PathBuf::from("/opt/panel/pi-git-ro"),
        ];
        assert_eq!(
            command_args(&cfg),
            vec![
                "--mode",
                "rpc",
                "--extension",
                "/opt/panel/pi-panel-bridge",
                "--extension",
                "/opt/panel/pi-git-ro",
            ]
        );

        // With no extension configured nothing is emitted: the flag is not decoration.
        let bare = probe_config(stage3());
        assert_eq!(command_args(&bare), vec!["--mode", "rpc"]);
    }

    #[test]
    fn a_brief_scoped_session_tells_the_bridge_which_brief_it_works_for() {
        let env = env_map(&probe_config(stage3()));
        assert_eq!(env.get(PANEL_BRIEF_ID).map(String::as_str), Some(BRIEF_ID));

        // A session with no brief scope claims none.
        let mut unscoped = probe_config(stage3());
        unscoped.brief_id = None;
        assert!(
            !env_map(&unscoped).contains_key(PANEL_BRIEF_ID),
            "a session that names no brief must not claim one"
        );
    }

    /// `stderr` is where `pi` reports what the protocol stream never will. Forwarding it is what makes
    /// a stuck session diagnosable (P2-8).
    #[tokio::test]
    async fn pi_stderr_lines_are_forwarded_to_diagnostics_subscribers() {
        let mock = MockPi::install(MockBehavior::default());
        let mut session = mock.spawn_session(&PiDriver::new(), stage3()).await;
        let mut diagnostics = session.subscribe_diagnostics();

        session.send_prompt("ticket 14").await.expect("prompt");

        let diagnostic = tokio::time::timeout(Duration::from_secs(10), diagnostics.recv())
            .await
            .expect("timed out waiting for a diagnostic")
            .expect("diagnostic channel closed");
        assert_eq!(diagnostic.session_id, SESSION_ID);
        assert!(
            diagnostic.line.contains("diagnostics belong on stderr"),
            "the child's own line is forwarded verbatim: {diagnostic:?}"
        );
    }

    #[test]
    fn stage2_read_only_injects_the_panel_environment_without_owned_paths() {
        let env = env_map(&probe_config(stage2(2)));
        assert_eq!(
            env.get(PANEL_SESSION_ID).map(String::as_str),
            Some(SESSION_ID)
        );
        assert_eq!(
            env.get(PANEL_PROFILE).map(String::as_str),
            Some("stage2_explore")
        );
        assert_eq!(
            env.get(PANEL_IPC_URL).map(String::as_str),
            Some("http://127.0.0.1:43117")
        );
        assert_eq!(
            env.get(PANEL_IPC_TOKEN).map(String::as_str),
            Some("ipc-token-abc123")
        );
    }

    #[test]
    fn the_comparison_round_reports_the_stage2_compare_profile() {
        let env = env_map(&probe_config(AgentSessionProfile::Stage2ReadOnly {
            round: 3,
            is_compare: true,
        }));
        assert_eq!(
            env.get(PANEL_PROFILE).map(String::as_str),
            Some("stage2_compare")
        );
    }

    #[test]
    fn implement_flow_orchestrator_injects_its_profile_and_keeps_full_tools() {
        let cfg = probe_config(stage3());
        let env = env_map(&cfg);
        assert_eq!(
            env.get(PANEL_PROFILE).map(String::as_str),
            Some("implement_flow_orchestrator")
        );
        assert_eq!(
            command_args(&cfg),
            vec!["--mode", "rpc"],
            "an implement_flow_orchestrator session keeps the full tool set, extension tools included"
        );
    }

    // ----- real child process ----------------------------------------------------------------

    #[tokio::test]
    async fn spawning_stage2_starts_pi_with_the_read_only_flags_and_panel_env() {
        let mock = MockPi::install(MockBehavior::default());
        let session = mock.spawn_session(&PiDriver::new(), stage2(1)).await;
        assert_eq!(session.session_id(), SESSION_ID);

        let argv = mock.wait_for_lines("argv.txt", 1).await;
        // One `--extension` pair for the L1 bridge, then the Stage 2 allowlist: the extension tools
        // are named in `--tools` because that flag replaces the whole selection.
        assert_eq!(
            argv,
            vec![
                "--mode",
                "rpc",
                "--extension",
                mock.path("panel-bridge").display().to_string().as_str(),
                "--tools",
                "read,grep,find,ls,git_ro_query,submit_stage2_explore",
            ]
        );

        let env = mock.wait_for_lines("env.txt", 1).await;
        for expected in [
            format!("{PANEL_SESSION_ID}={SESSION_ID}"),
            format!("{PANEL_BRIEF_ID}={BRIEF_ID}"),
            format!("{PANEL_PROFILE}=stage2_explore"),
            format!("{PANEL_IPC_URL}=http://127.0.0.1:43117"),
            format!("{PANEL_IPC_TOKEN}=ipc-token-abc123"),
        ] {
            assert!(
                env.iter().any(|line| line == &expected),
                "missing child environment entry {expected}"
            );
        }
        assert!(
            !env.iter()
                .any(|line| line.starts_with("PANEL_OWNED_PATHS=")),
            "Stage 2 must not declare a write boundary"
        );

        drop(session);
    }

    #[tokio::test]
    async fn spawning_implement_flow_orchestrator_injects_profile_and_orchestrator_pid() {
        let mock = MockPi::install(MockBehavior::default());
        let session = mock.spawn_session(&PiDriver::new(), stage3()).await;
        let child_pid = session.pid();

        let argv = mock.wait_for_lines("argv.txt", 1).await;
        assert_eq!(
            argv,
            vec![
                "--mode",
                "rpc",
                "--extension",
                mock.path("panel-bridge").display().to_string().as_str(),
            ]
        );

        let env = mock.wait_for_lines("env.txt", 1).await;
        assert!(env
            .iter()
            .any(|line| line == &format!("{PANEL_PROFILE}=implement_flow_orchestrator")));
        assert!(
            env.iter()
                .any(|line| line == &format!("{PANEL_ORCHESTRATOR_PID}={child_pid}")),
            "the orchestrator child must receive its own pid in {PANEL_ORCHESTRATOR_PID}: {env:?}"
        );

        drop(session);
    }

    #[tokio::test]
    async fn send_prompt_writes_one_jsonl_record_and_flushes_it_immediately() {
        let mock = MockPi::install(MockBehavior::default());
        let mut session = mock.spawn_session(&PiDriver::new(), stage2(1)).await;
        let mut events = session.subscribe_events();

        session
            .send_prompt("explore the repo")
            .await
            .expect("prompt");

        let records = mock.wait_for_lines("stdin.jsonl", 1).await;
        assert_eq!(
            serde_json::from_str::<Value>(&records[0]).expect("json"),
            json!({"id": "cmd-1", "type": "prompt", "message": "explore the repo"})
        );
        // The flush proof: the child answers without the parent ever closing stdin.
        assert_eq!(
            next_event(&mut events).await,
            AgentTelemetryEvent::SessionStarted {
                session_id: SESSION_ID.to_owned()
            }
        );

        drop(session);
    }

    #[tokio::test]
    async fn inject_feedback_writes_a_steering_prompt_record() {
        let mock = MockPi::install(MockBehavior::default());
        let mut session = mock.spawn_session(&PiDriver::new(), stage3()).await;

        session.send_prompt("ticket 14").await.expect("prompt");
        session
            .inject_feedback("Phase A failed: cargo test drivers::")
            .await
            .expect("feedback");

        let records = mock.wait_for_lines("stdin.jsonl", 2).await;
        assert_eq!(
            serde_json::from_str::<Value>(&records[1]).expect("json"),
            json!({
                "id": "cmd-2",
                "type": "prompt",
                "message": "Phase A failed: cargo test drivers::",
                "streamingBehavior": "steer"
            })
        );

        drop(session);
    }

    #[tokio::test]
    async fn stdout_jsonl_events_are_broadcast_as_typed_telemetry() {
        let mock = MockPi::install(MockBehavior::default());
        let mut session: Box<dyn ManagedAgentSession> = mock
            .spawn_boxed(
                &PiDriver::new().with_abort_grace_period(Duration::from_millis(300)),
                stage2(1),
            )
            .await;
        let mut events = session.subscribe_events();

        session.send_prompt("explore").await.expect("prompt");

        let received = vec![
            next_event(&mut events).await,
            next_event(&mut events).await,
            next_event(&mut events).await,
            next_event(&mut events).await,
            next_event(&mut events).await,
            next_event(&mut events).await,
        ];
        assert_eq!(
            received,
            vec![
                AgentTelemetryEvent::SessionStarted {
                    session_id: SESSION_ID.to_owned()
                },
                AgentTelemetryEvent::ToolExecutionStart {
                    session_id: SESSION_ID.to_owned(),
                    tool_call_id: "call-1".to_owned(),
                    tool_name: "read".to_owned(),
                    args: json!({"path": "src/lib.rs"}),
                },
                AgentTelemetryEvent::ToolExecutionEnd {
                    session_id: SESSION_ID.to_owned(),
                    tool_call_id: "call-1".to_owned(),
                    tool_name: "read".to_owned(),
                    is_error: false,
                },
                AgentTelemetryEvent::TurnCompleted {
                    session_id: SESSION_ID.to_owned(),
                    tool_result_count: 1,
                },
                AgentTelemetryEvent::SessionEnded {
                    session_id: SESSION_ID.to_owned(),
                    will_retry: false,
                    last_assistant_message: None,
                },
                // The mock's `agent_settled` is now modelled: it says the agent will not act again
                // this turn, but not that the process is gone.
                AgentTelemetryEvent::SessionSettled {
                    session_id: SESSION_ID.to_owned(),
                    aborted: false,
                },
            ]
        );

        // A fresh prompt re-opens the run: the next event must be that turn's `SessionStarted`,
        // proving the settle did not close the session.
        session.send_prompt("explore again").await.expect("prompt");
        assert_eq!(
            next_event(&mut events).await,
            AgentTelemetryEvent::SessionStarted {
                session_id: SESSION_ID.to_owned()
            }
        );

        session.abort().await.expect("abort");
    }

    /// `session_identity` must answer from the child's `get_state` without starting a run, and
    /// cache the answer: a hosted-session supervisor probes once per liveness check, and every
    /// probe writing a command would be a fresh protocol round-trip for a stable fact.
    #[tokio::test]
    async fn session_identity_reads_the_mock_get_state_once_and_caches_it() {
        let mock = MockPi::install(MockBehavior::default());
        let mut session = mock.spawn_session(&PiDriver::new(), stage3()).await;

        let identity = session
            .session_identity()
            .await
            .expect("the command was written")
            .expect("the mock answers get_state with both identity forms");
        assert_eq!(
            identity,
            PiSessionIdentity {
                session_file: Some(mock.path("mock-session.jsonl").display().to_string()),
                session_id: Some("mock-session-uuid".to_owned()),
            }
        );

        // The second probe is served from cache: still exactly one command on the wire.
        assert_eq!(
            session
                .session_identity()
                .await
                .expect("write")
                .expect("cached"),
            identity
        );
        let records = mock.wait_for_lines("stdin.jsonl", 1).await;
        assert_eq!(
            records.len(),
            1,
            "the cached identity must not write a second get_state"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&records[0]).expect("json"),
            json!({"id": "cmd-1", "type": "get_state"})
        );

        drop(session);
    }

    #[tokio::test]
    async fn a_child_that_dies_without_agent_end_still_ends_the_session() {
        let mock = MockPi::install(MockBehavior {
            crash_without_end: true,
            ..MockBehavior::default()
        });
        let mut session = mock.spawn_session(&PiDriver::new(), stage2(1)).await;
        let mut events = session.subscribe_events();

        session.send_prompt("explore").await.expect("prompt");

        assert_eq!(
            next_event(&mut events).await,
            AgentTelemetryEvent::SessionStarted {
                session_id: SESSION_ID.to_owned()
            }
        );
        // The child died mid-run without `agent_end`; the driver must close the session itself
        // rather than leave a subscriber unable to tell a crash from a live session…
        assert_eq!(
            next_event(&mut events).await,
            AgentTelemetryEvent::SessionEnded {
                session_id: SESSION_ID.to_owned(),
                will_retry: false,
                last_assistant_message: None,
            }
        );
        // …and then say the process itself is gone: the event a cold-resume path keys on.
        assert_eq!(
            next_event(&mut events).await,
            AgentTelemetryEvent::ProcessExited {
                session_id: SESSION_ID.to_owned(),
            }
        );
    }

    // ----- abort & process-group hygiene -----------------------------------------------------

    #[tokio::test]
    async fn abort_sends_the_command_and_lets_a_cooperative_child_exit() {
        let mock = MockPi::install(MockBehavior::cooperative());
        let mut session = mock
            .spawn_session(
                &PiDriver::new().with_abort_grace_period(Duration::from_secs(10)),
                stage3(),
            )
            .await;
        session.send_prompt("ticket 14").await.expect("prompt");
        let pid = pid_from(&mock, "pid.txt").await;
        assert!(alive(pid), "the agent is running before the abort");

        session.abort().await.expect("abort");

        assert!(!alive(pid), "the child is gone once abort returns");
        let records = mock.wait_for_lines("stdin.jsonl", 2).await;
        assert_eq!(
            serde_json::from_str::<Value>(&records[1]).expect("json"),
            json!({"id": "cmd-2", "type": "abort"})
        );
    }

    #[tokio::test]
    async fn a_second_abort_never_signals_the_already_reaped_process_group() {
        let mock = MockPi::install(MockBehavior::cooperative());
        let mut session = mock
            .spawn_session(
                &PiDriver::new().with_abort_grace_period(Duration::from_secs(10)),
                stage3(),
            )
            .await;
        session.send_prompt("ticket 14").await.expect("prompt");

        session.abort().await.expect("first abort");
        assert_eq!(
            session.group_signals(),
            1,
            "the first abort sweeps the group"
        );

        // A supervisor can abort twice (timeout abort, then shutdown abort). The pid is reaped by
        // then, so the second abort must not aim a SIGKILL at a possibly recycled process group.
        session.abort().await.expect("second abort is a no-op");
        assert_eq!(
            session.group_signals(),
            1,
            "a reaped session must never signal its process-group id again"
        );
    }

    #[tokio::test]
    async fn abort_force_kills_the_process_group_when_the_child_ignores_it() {
        let mock = MockPi::install(MockBehavior::stubborn_with_descendant());
        let mut session = mock
            .spawn_session(
                &PiDriver::new().with_abort_grace_period(Duration::from_millis(300)),
                stage3(),
            )
            .await;
        session.send_prompt("ticket 14").await.expect("prompt");
        let pid = pid_from(&mock, "pid.txt").await;
        let grandchild = pid_from(&mock, "grandchild.txt").await;
        assert!(alive(pid) && alive(grandchild));

        session.abort().await.expect("abort");

        assert!(wait_until_dead(pid).await, "the agent itself is killed");
        assert!(
            wait_until_dead(grandchild).await,
            "no descendant of the agent outlives the abort"
        );
    }

    #[tokio::test]
    async fn abort_sweeps_descendants_left_behind_by_a_cooperative_exit() {
        let mock = MockPi::install(MockBehavior {
            exit_on_abort: true,
            ..MockBehavior::stubborn_with_descendant()
        });
        let mut session = mock
            .spawn_session(
                &PiDriver::new().with_abort_grace_period(Duration::from_secs(10)),
                stage3(),
            )
            .await;
        session.send_prompt("ticket 14").await.expect("prompt");
        let pid = pid_from(&mock, "pid.txt").await;
        let grandchild = pid_from(&mock, "grandchild.txt").await;

        session.abort().await.expect("abort");

        assert!(wait_until_dead(pid).await, "the agent exited on its own");
        assert!(
            wait_until_dead(grandchild).await,
            "a descendant of a cooperative exit is still swept"
        );
    }

    #[tokio::test]
    async fn dropping_a_session_kills_its_process_group() {
        let mock = MockPi::install(MockBehavior::stubborn_with_descendant());
        let session = mock.spawn_session(&PiDriver::new(), stage3()).await;
        let pid = pid_from(&mock, "pid.txt").await;
        let grandchild = pid_from(&mock, "grandchild.txt").await;

        drop(session);

        assert!(wait_until_dead(pid).await, "the agent is reaped");
        assert!(
            wait_until_dead(grandchild).await,
            "a dropped session leaves no orphans"
        );
    }

    #[tokio::test]
    async fn a_session_whose_child_exited_rejects_further_commands() {
        let mock = MockPi::install(MockBehavior::cooperative());
        let mut session = mock.spawn_session(&PiDriver::new(), stage3()).await;
        session.abort().await.expect("abort");
        assert!(matches!(
            session.send_prompt("too late").await,
            Err(DriverError::StdinClosed)
        ));
    }
}
