//! Active subagent probe: does a Pi session still have live detached subagent runs?
//!
//! Implements the pi-subagents host contract (see `pi-subagents` docs
//! `extension-api.md` §"Host session lifetime and completion wakes" and the Stage 3
//! host-session-liveness spec): a managed session that stopped its turn may still own
//! detached subagent work, so "the main run stopped" is never "the session ended".
//!
//! The probe reads pi-subagents' lifecycle artifacts from disk instead of event traffic:
//!
//! * root: `PI_SUBAGENTS_TEMP_ROOT` (trimmed, non-empty) else
//!   `<temp_dir>/pi-subagents-uid-<uid>`; the async runs directory is
//!   `<root>/async-subagent-runs`.
//! * only plain-file markers under `<runs>/.active-runs/` are scanned (the `tool-calls/`
//!   subdirectory is ignored); each marker names a run id whose
//!   `<runs>/<runId>/status.json` is read.
//! * `status.sessionId` must exactly match (trimmed) one of the caller's session
//!   identities — pi-subagents records `getSessionFile() ?? getSessionId()`, so callers
//!   pass both the session *file path* and the bare session id.
//! * `state ∈ {queued, running}` is live: with a positive `pid`, liveness is
//!   `panel_process::is_process_alive(pid)` (a dead pid is stale, never rescued by file
//!   age); without a `pid`, a fresh (`<24h`) `status.json` mtime keeps the run live.
//! * `state == paused` is live only for a `mode == "workflow"` run that still has a
//!   `pending`/`queued`/`running` step and passes the same pid/mtime liveness check
//!   (a paused workflow still has a live child until reconcile writes a terminal state);
//!   a paused single run is final.
//! * anything missing, unreadable, or malformed degrades to "no active runs" — the probe
//!   never blocks the flow on its own failure.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use panel_process::is_process_alive;
use serde::Deserialize;

/// Freshness window for `status.json` files whose run recorded no `pid`.
///
/// The runner only rewrites `status.json` when the activity classification changes, so
/// the window must be wide; a live run inside one long quiet tool call leaves a stale
/// file behind, which is exactly why `pid` is preferred when present.
pub const PID_LESS_FRESHNESS_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Async runs directory name below the pi-subagents temp root.
const ASYNC_RUNS_DIR: &str = "async-subagent-runs";

/// Active-run marker directory below the async runs directory.
const ACTIVE_RUNS_DIR: &str = ".active-runs";

/// States pi-subagents itself treats as live (`isActiveAsyncState`).
const LIVE_STATES: [&str; 2] = ["queued", "running"];

/// Workflow step states that keep a paused workflow alive.
const LIVE_STEP_STATES: [&str; 3] = ["pending", "queued", "running"];

/// Injectable seam for "does this session still have active background subagent runs?".
///
/// Implemented by [`FileActiveSubagentProbe`] (read pi-subagents lifecycle artifacts)
/// and [`NoActiveSubagents`] (always "no", for hosts that never detach subagents or for
/// tests). Shared by the managed Stage 3 runner and the unmanaged heartbeat gate.
pub trait ActiveSubagentProbe: Send + Sync {
    /// Whether any of `session_identities` (a session's `sessionFile` path and/or bare
    /// session id, both accepted) still has a live detached subagent run.
    ///
    /// An empty or all-whitespace identity set returns `false`.
    fn has_active_runs(&self, session_identities: &[String]) -> bool;

    /// Enumerate live detached subagent PIDs associated with any of `session_identities`
    /// or whose recorded `cwd` sits under any of `worktree_roots` (`ADR-0024`).
    fn active_run_pids(
        &self,
        _session_identities: &[String],
        _worktree_roots: &[PathBuf],
    ) -> Vec<u32> {
        Vec::new()
    }
}

/// Probe that always answers "no active subagent runs".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoActiveSubagents;

impl ActiveSubagentProbe for NoActiveSubagents {
    fn has_active_runs(&self, _session_identities: &[String]) -> bool {
        false
    }
}

/// Default probe: reads pi-subagents lifecycle artifacts from the async runs directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileActiveSubagentProbe {
    runs_dir: PathBuf,
}

impl FileActiveSubagentProbe {
    /// Probe rooted at the resolved pi-subagents async runs directory
    /// ([`pi_subagents_async_runs_dir`]).
    pub fn from_env() -> Self {
        Self::with_runs_dir(pi_subagents_async_runs_dir())
    }

    /// Probe over an explicit async runs directory (tests and alternative roots).
    pub fn with_runs_dir(runs_dir: PathBuf) -> Self {
        Self { runs_dir }
    }

    /// The async runs directory this probe scans.
    pub fn runs_dir(&self) -> &Path {
        &self.runs_dir
    }
}

impl ActiveSubagentProbe for FileActiveSubagentProbe {
    fn has_active_runs(&self, session_identities: &[String]) -> bool {
        let identities: Vec<&str> = session_identities
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        if identities.is_empty() {
            return false;
        }

        let active_runs_dir = self.runs_dir.join(ACTIVE_RUNS_DIR);
        let entries = match fs::read_dir(&active_runs_dir) {
            Ok(entries) => entries,
            // Missing or unreadable `.active-runs` (or the root itself) degrades to
            // "no active runs": the probe must never block the flow on its own failure.
            Err(_) => return false,
        };

        entries.flatten().any(|entry| {
            let marker_path = entry.path();
            // Only plain-file markers name live runs; `tool-calls/` and other
            // subdirectories are not run ids.
            if !marker_path.is_file() {
                return false;
            }
            let Some(run_id) = entry
                .file_name()
                .into_string()
                .ok()
                .filter(|run_id| !run_id.is_empty())
            else {
                return false;
            };
            let status_path = self.runs_dir.join(run_id).join("status.json");
            is_active_status(&status_path, &identities)
        })
    }

    fn active_run_pids(
        &self,
        session_identities: &[String],
        worktree_roots: &[PathBuf],
    ) -> Vec<u32> {
        let identities: Vec<&str> = session_identities
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        let normalized_roots: Vec<PathBuf> = worktree_roots
            .iter()
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
            .collect();
        if identities.is_empty() && normalized_roots.is_empty() {
            return Vec::new();
        }

        let active_runs_dir = self.runs_dir.join(ACTIVE_RUNS_DIR);
        let entries = match fs::read_dir(&active_runs_dir) {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };

        let mut pids = std::collections::BTreeSet::new();
        for entry in entries.flatten() {
            let marker_path = entry.path();
            if !marker_path.is_file() {
                continue;
            }
            let Some(run_id) = entry
                .file_name()
                .into_string()
                .ok()
                .filter(|run_id| !run_id.is_empty())
            else {
                continue;
            };
            let status_path = self.runs_dir.join(run_id).join("status.json");
            if let Some(pid) = active_status_pid(&status_path, &identities, &normalized_roots) {
                pids.insert(pid);
            }
        }
        pids.into_iter().collect()
    }
}

/// The pi-subagents temp root: `$PI_SUBAGENTS_TEMP_ROOT` when trimmed non-empty, else
/// `<temp_dir>/pi-subagents-uid-<uid>`.
pub fn pi_subagents_temp_root() -> PathBuf {
    temp_root_from(
        std::env::var("PI_SUBAGENTS_TEMP_ROOT").ok().as_deref(),
        &temp_root_uid(),
    )
}

/// The pi-subagents async runs directory: `<temp_root>/async-subagent-runs`.
pub fn pi_subagents_async_runs_dir() -> PathBuf {
    pi_subagents_temp_root().join(ASYNC_RUNS_DIR)
}

/// Root resolution with injected env value and uid, so tests avoid mutating process env.
fn temp_root_from(env_value: Option<&str>, uid: &str) -> PathBuf {
    if let Some(root) = env_value.map(str::trim).filter(|root| !root.is_empty()) {
        return PathBuf::from(root);
    }
    std::env::temp_dir().join(format!("pi-subagents-uid-{uid}"))
}

/// The uid component of the default temp root: the real uid on Linux, else the current
/// user name (`USER`/`LOGNAME`), else `shared`.
fn temp_root_uid() -> String {
    #[cfg(target_os = "linux")]
    if let Some(uid) = real_uid_from_proc() {
        return uid;
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "shared".to_string())
}

/// Real uid from `/proc/self/status`'s `Uid:` line (first field).
#[cfg(target_os = "linux")]
fn real_uid_from_proc() -> Option<String> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let uid_line = status.lines().find_map(|line| {
        let value = line.strip_prefix("Uid:")?;
        value.split_whitespace().next().map(str::to_string)
    })?;
    if uid_line.is_empty() {
        None
    } else {
        Some(uid_line)
    }
}

/// The subset of pi-subagents `status.json` the probe judges liveness from. Unknown
/// fields are ignored, so upstream additions never corrupt the read.
#[derive(Debug, Deserialize)]
struct SubagentStatusFile {
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    pid: Option<serde_json::Value>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    steps: Option<Vec<WorkflowStep>>,
}

#[derive(Debug, Deserialize)]
struct WorkflowStep {
    #[serde(default)]
    state: Option<String>,
}

/// Whether one run's `status.json` describes a live run owned by one of `identities`.
fn is_active_status(status_path: &Path, identities: &[&str]) -> bool {
    let raw = match fs::read_to_string(status_path) {
        Ok(raw) => raw,
        Err(_) => return false,
    };
    let status: SubagentStatusFile = match serde_json::from_str(&raw) {
        Ok(status) => status,
        Err(_) => return false,
    };

    let Some(session_id) = status
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    if !identities.contains(&session_id) {
        return false;
    }

    let state = status.state.as_deref().unwrap_or_default();
    match state {
        state if LIVE_STATES.contains(&state) => run_liveness(status_path, status.pid.as_ref()),
        "paused" => {
            status.mode.as_deref() == Some("workflow")
                && has_live_workflow_step(&status)
                && run_liveness(status_path, status.pid.as_ref())
        }
        _ => false,
    }
}

/// Returns the live runner `pid` if `status_path` describes an active run matching either
/// `identities` (by `sessionId`) or `worktree_roots` (by `cwd` prefix).
fn active_status_pid(
    status_path: &Path,
    identities: &[&str],
    worktree_roots: &[PathBuf],
) -> Option<u32> {
    let raw = fs::read_to_string(status_path).ok()?;
    let status: SubagentStatusFile = serde_json::from_str(&raw).ok()?;

    let matches_identity = status
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .is_some_and(|id| identities.contains(&id));

    let matches_cwd = status
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .is_some_and(|raw_cwd| {
            let cwd_path = Path::new(raw_cwd);
            let cwd_norm = cwd_path
                .canonicalize()
                .unwrap_or_else(|_| cwd_path.to_path_buf());
            worktree_roots
                .iter()
                .any(|root| cwd_norm.starts_with(root) || cwd_path.starts_with(root))
        });

    if !matches_identity && !matches_cwd {
        return None;
    }

    let state = status.state.as_deref().unwrap_or_default();
    let state_is_live = match state {
        s if LIVE_STATES.contains(&s) => true,
        "paused" => status.mode.as_deref() == Some("workflow") && has_live_workflow_step(&status),
        _ => false,
    };
    if !state_is_live {
        return None;
    }

    let pid = parse_pid(status.pid.as_ref())?;
    is_process_alive(pid).then_some(pid)
}

/// Drain detached subagents owned by `session_identities` or running under `worktree_roots`.
///
/// When `wait_grace` is non-zero, polls until the subagents finish naturally or `wait_grace`
/// expires. Any still-alive PIDs are then terminated with `SIGTERM -> kill_grace -> SIGKILL`
/// and awaited until dead.
pub async fn drain_subagent_pids(
    probe: &dyn ActiveSubagentProbe,
    session_identities: &[String],
    worktree_roots: &[PathBuf],
    wait_grace: Duration,
    kill_grace: Duration,
) -> Vec<u32> {
    if !wait_grace.is_zero() {
        let deadline = tokio::time::Instant::now() + wait_grace;
        let poll_step = Duration::from_millis(50).min(wait_grace);
        loop {
            let pids = probe.active_run_pids(session_identities, worktree_roots);
            if pids.is_empty() || tokio::time::Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(poll_step.min(remaining)).await;
        }
    }

    let remaining_pids = probe.active_run_pids(session_identities, worktree_roots);
    if remaining_pids.is_empty() {
        return Vec::new();
    }

    let mut handles = Vec::with_capacity(remaining_pids.len());
    for pid in &remaining_pids {
        let pid = *pid;
        handles.push(tokio::task::spawn_blocking(move || {
            panel_process::terminate_pid_or_group_graceful(pid, kill_grace)
        }));
    }
    for handle in handles {
        let _ = handle.await;
    }
    remaining_pids
}

/// Whether a paused workflow still has a `pending`/`queued`/`running` step.
fn has_live_workflow_step(status: &SubagentStatusFile) -> bool {
    status
        .steps
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|step| {
            step.state
                .as_deref()
                .map(|state| LIVE_STEP_STATES.contains(&state))
                .unwrap_or(false)
        })
}

/// Liveness of a live-state run: the recorded runner `pid` when present (dead pid =
/// stale, never rescued by file age), else a wide file-freshness window.
fn run_liveness(status_path: &Path, pid: Option<&serde_json::Value>) -> bool {
    match parse_pid(pid) {
        Some(pid) => is_process_alive(pid),
        None => status_file_is_recent(status_path),
    }
}

/// Parse a positive-integer `pid` (number or numeric string); anything else counts as
/// "no pid recorded".
fn parse_pid(pid: Option<&serde_json::Value>) -> Option<u32> {
    let raw = pid?;
    let value = raw
        .as_u64()
        .or_else(|| raw.as_str().and_then(|s| s.trim().parse::<u64>().ok()))?;
    if value == 0 {
        return None;
    }
    u32::try_from(value).ok()
}

/// Whether the status file's mtime is inside the pid-less freshness window.
fn status_file_is_recent(status_path: &Path) -> bool {
    let modified = fs::metadata(status_path)
        .and_then(|metadata| metadata.modified())
        .ok();
    match modified {
        Some(modified) => match modified.elapsed() {
            Ok(age) => age <= PID_LESS_FRESHNESS_WINDOW,
            // A future clock on the file is at least not provably stale.
            Err(_) => true,
        },
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration as StdDuration, SystemTime};

    use tempfile::TempDir;

    /// The probe's default fixture: a temp root with `async-subagent-runs/` and a
    /// `.active-runs/` marker directory below it.
    struct Fixture {
        _root: TempDir,
        runs_dir: PathBuf,
        active_runs_dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = TempDir::new().expect("temp root");
            let runs_dir = root.path().join(ASYNC_RUNS_DIR);
            let active_runs_dir = runs_dir.join(ACTIVE_RUNS_DIR);
            fs::create_dir_all(&active_runs_dir).expect("active-runs dir");
            Self {
                _root: root,
                runs_dir,
                active_runs_dir,
            }
        }

        /// Add a run: an `.active-runs/<run_id>` marker plus a `status.json` body.
        fn add_run(&self, run_id: &str, status_json: &str) -> PathBuf {
            fs::write(self.active_runs_dir.join(run_id), "marker").expect("marker");
            let run_dir = self.runs_dir.join(run_id);
            fs::create_dir_all(&run_dir).expect("run dir");
            let status_path = run_dir.join("status.json");
            fs::write(&status_path, status_json).expect("status.json");
            status_path
        }

        fn probe(&self) -> FileActiveSubagentProbe {
            FileActiveSubagentProbe::with_runs_dir(self.runs_dir.clone())
        }

        fn active(&self, identities: &[&str]) -> bool {
            let owned: Vec<String> = identities.iter().map(|id| (*id).to_string()).collect();
            self.probe().has_active_runs(&owned)
        }
    }

    /// Backdate a status file's mtime so the pid-less freshness window has expired.
    fn backdate(status_path: &Path) {
        let stale = SystemTime::now() - StdDuration::from_secs(25 * 60 * 60);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(status_path)
            .expect("open for backdating");
        file.set_times(std::fs::FileTimes::new().set_modified(stale))
            .expect("set mtime");
    }

    const SESSION_FILE: &str = "/home/dev/.pi/agent/sessions/abc123.jsonl";
    const BARE_SESSION_ID: &str = "3f9d2c1e-0000-4000-8000-000000000001";

    #[test]
    fn running_run_with_live_pid_and_session_file_identity_is_active() {
        let fixture = Fixture::new();
        fixture.add_run(
            "run-live",
            &format!(
                r#"{{"sessionId":"{SESSION_FILE}","state":"running","mode":"single","pid":{}}}"#,
                std::process::id()
            ),
        );
        assert!(fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn queued_run_with_bare_session_id_and_no_pid_relies_on_fresh_file() {
        let fixture = Fixture::new();
        fixture.add_run(
            "run-queued",
            &format!(r#"{{"sessionId":"{BARE_SESSION_ID}","state":"queued","mode":"single"}}"#),
        );
        assert!(fixture.active(&[BARE_SESSION_ID]));
        // Both identity forms work; the other session alone does not.
        assert!(!fixture.active(&["/some/other/session.jsonl"]));
    }

    #[test]
    fn stale_pid_less_file_is_not_active() {
        let fixture = Fixture::new();
        let status_path = fixture.add_run(
            "run-stale",
            &format!(r#"{{"sessionId":"{SESSION_FILE}","state":"running","mode":"single"}}"#),
        );
        backdate(&status_path);
        assert!(!fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn dead_pid_is_stale_even_when_file_is_fresh() {
        let fixture = Fixture::new();
        fixture.add_run(
            "run-dead-pid",
            &format!(
                r#"{{"sessionId":"{SESSION_FILE}","state":"running","mode":"single","pid":{}}}"#,
                u32::MAX
            ),
        );
        assert!(!fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn terminal_states_are_not_active() {
        let fixture = Fixture::new();
        for (run_id, state) in [
            ("run-complete", "complete"),
            ("run-failed", "failed"),
            ("run-stopped", "stopped"),
            ("run-partial", "partial"),
            ("run-rejected", "rejected"),
        ] {
            fixture.add_run(
                run_id,
                &format!(
                    r#"{{"sessionId":"{SESSION_FILE}","state":"{state}","mode":"single","pid":{}}}"#,
                    std::process::id()
                ),
            );
        }
        assert!(!fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn other_sessions_runs_are_not_active() {
        let fixture = Fixture::new();
        fixture.add_run(
            "run-other",
            &format!(
                r#"{{"sessionId":"{BARE_SESSION_ID}","state":"running","mode":"single","pid":{}}}"#,
                std::process::id()
            ),
        );
        assert!(!fixture.active(&[SESSION_FILE, "another-session"]));
    }

    #[test]
    fn paused_workflow_with_live_step_and_pid_is_active_but_paused_single_is_not() {
        let fixture = Fixture::new();
        fixture.add_run(
            "run-paused-workflow",
            &format!(
                r#"{{"sessionId":"{SESSION_FILE}","state":"paused","mode":"workflow","pid":{},"steps":[{{"state":"completed"}},{{"state":"running"}}]}}"#,
                std::process::id()
            ),
        );
        fixture.add_run(
            "run-paused-single",
            &format!(
                r#"{{"sessionId":"{SESSION_FILE}","state":"paused","mode":"single","pid":{},"steps":[{{"state":"running"}}]}}"#,
                std::process::id()
            ),
        );
        fixture.add_run(
            "run-paused-workflow-settled",
            &format!(
                r#"{{"sessionId":"{SESSION_FILE}","state":"paused","mode":"workflow","pid":{},"steps":[{{"state":"completed"}},{{"state":"failed"}}]}}"#,
                std::process::id()
            ),
        );
        assert!(fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn paused_workflow_with_dead_pid_is_not_active() {
        let fixture = Fixture::new();
        fixture.add_run(
            "run-paused-dead",
            &format!(
                r#"{{"sessionId":"{SESSION_FILE}","state":"paused","mode":"workflow","pid":{},"steps":[{{"state":"pending"}}]}}"#,
                u32::MAX
            ),
        );
        assert!(!fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn corrupted_or_missing_status_files_are_ignored() {
        let fixture = Fixture::new();
        fs::write(
            fixture.active_runs_dir.join("run-corrupt"),
            "marker".as_bytes(),
        )
        .expect("marker");
        let run_dir = fixture.runs_dir.join("run-corrupt");
        fs::create_dir_all(&run_dir).expect("run dir");
        fs::write(run_dir.join("status.json"), "{not json").expect("corrupt status");

        fs::write(fixture.active_runs_dir.join("run-no-status"), "marker").expect("marker");
        fs::create_dir_all(fixture.runs_dir.join("run-no-status")).expect("run dir");

        assert!(!fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn missing_directories_degrade_to_no_active_runs() {
        let root = TempDir::new().expect("temp root");
        // No `async-subagent-runs` at all.
        assert!(
            !FileActiveSubagentProbe::with_runs_dir(root.path().join("nowhere"))
                .has_active_runs(&[SESSION_FILE.to_string()])
        );
        // Runs dir exists but `.active-runs` is missing.
        let runs_dir = root.path().join(ASYNC_RUNS_DIR);
        fs::create_dir_all(&runs_dir).expect("runs dir");
        assert!(!FileActiveSubagentProbe::with_runs_dir(runs_dir)
            .has_active_runs(&[SESSION_FILE.to_string()]));
    }

    #[test]
    fn empty_identity_set_and_empty_active_runs_dir_are_not_active() {
        let fixture = Fixture::new();
        assert!(!fixture.active(&[]));
        assert!(!fixture.active(&["   "]));
        assert!(!fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn non_file_markers_such_as_tool_calls_are_ignored() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.active_runs_dir.join("tool-calls")).expect("tool-calls dir");
        fs::write(
            fixture.active_runs_dir.join("tool-calls").join("run-x"),
            "marker",
        )
        .expect("marker");
        assert!(!fixture.active(&[SESSION_FILE]));
    }

    #[test]
    fn no_active_subagents_probe_always_answers_false() {
        assert!(!NoActiveSubagents.has_active_runs(&[SESSION_FILE.to_string()]));
    }

    #[test]
    fn temp_root_prefers_non_empty_env_value() {
        let root = temp_root_from(Some("  /tmp/custom-root  "), "1000");
        assert_eq!(root, PathBuf::from("/tmp/custom-root"));
    }

    #[test]
    fn temp_root_falls_back_to_uid_directory() {
        let root = temp_root_from(Some("   "), "1000");
        assert_eq!(root, std::env::temp_dir().join("pi-subagents-uid-1000"));
        let root = temp_root_from(None, "shared");
        assert_eq!(root, std::env::temp_dir().join("pi-subagents-uid-shared"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_temp_root_uses_real_uid_and_runs_dir_sits_below_it() {
        let root = pi_subagents_temp_root();
        let uid_line = fs::read_to_string("/proc/self/status")
            .expect("proc status")
            .lines()
            .find_map(|line| line.strip_prefix("Uid:").map(str::to_string))
            .expect("Uid line");
        let real_uid = uid_line.split_whitespace().next().expect("real uid");
        assert_eq!(
            root,
            std::env::temp_dir().join(format!("pi-subagents-uid-{real_uid}"))
        );
        assert_eq!(pi_subagents_async_runs_dir(), root.join(ASYNC_RUNS_DIR));
    }

    #[test]
    fn runs_dir_accessor_exposes_the_scanned_directory() {
        let fixture = Fixture::new();
        assert_eq!(fixture.probe().runs_dir(), fixture.runs_dir.as_path());
    }

    #[test]
    fn active_run_pids_matches_by_session_identity_and_cwd_root() {
        let fixture = Fixture::new();
        let wt_root = fixture._root.path().join("brief-1-subagents");
        let child_cwd = wt_root.join("pi-worktree-1");
        fs::create_dir_all(&child_cwd).unwrap();

        let my_pid = std::process::id();
        fixture.add_run(
            "run-by-cwd",
            &format!(
                r#"{{"sessionId":"other-session","state":"running","mode":"single","pid":{my_pid},"cwd":"{}"}}"#,
                child_cwd.display()
            ),
        );
        fixture.add_run(
            "run-dead",
            &format!(
                r#"{{"sessionId":"{SESSION_FILE}","state":"running","mode":"single","pid":{}}}"#,
                u32::MAX
            ),
        );

        let pids = fixture
            .probe()
            .active_run_pids(&[], std::slice::from_ref(&wt_root));
        assert_eq!(pids, vec![my_pid]);

        let pids_by_wrong = fixture.probe().active_run_pids(&["nope".to_string()], &[]);
        assert!(pids_by_wrong.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drain_subagent_pids_kills_detached_process_group() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let fixture = Fixture::new();
        let wt_root = fixture._root.path().join("brief-drain-subagents");
        fs::create_dir_all(&wt_root).unwrap();

        let mut child = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn detached sleep");
        let pid = child.id();

        fixture.add_run(
            "run-drain",
            &format!(
                r#"{{"sessionId":"sess-drain","state":"running","mode":"single","pid":{pid},"cwd":"{}"}}"#,
                wt_root.display()
            ),
        );

        let killed = drain_subagent_pids(
            &fixture.probe(),
            &["sess-drain".to_string()],
            &[wt_root],
            Duration::from_millis(50),
            Duration::from_millis(100),
        )
        .await;
        assert_eq!(killed, vec![pid]);
        let _ = child.wait();
        assert!(panel_process::wait_until_process_dead(
            pid,
            Duration::from_secs(2)
        ));
    }
}
