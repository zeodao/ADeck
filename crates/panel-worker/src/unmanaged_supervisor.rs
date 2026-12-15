//! Workstation-side unmanaged session routing, durable ledger, and OS `pid` supervision.
//!
//! Implements `ADR-0018`:
//! - Resolves unmanaged `cwd` against bound `[[projects]]` (including manual Git worktrees via
//!   `.git` `commondir` lookup) or falls back to `AnonymousProject` (`anon:<worker_id>`).
//! - Normalizes `cwd` to `<REPO_ROOT>/...`, `<WORKTREES_DIR>/...`, `<HOME>/...`, or
//!   `<EXTERNAL>/<basename>` so raw host paths never leave the workstation.
//! - Persists active unmanaged sessions (`0600`) across `panel-worker` restarts and probes OS
//!   `pid` liveness (`panel_process::is_process_alive` + Linux `/proc/<pid>/stat` start-time
//!   guard) to distinguish live >1h tools / overnight `Idle` sessions from unexpected crashes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use panel_process::is_process_alive;
use panel_protocol::{
    anonymous_project_id, ActiveSessionReport, AgentRunState, AgentRuntimeKind, SessionScope,
    WorkerEvent,
};
use serde::{Deserialize, Serialize};

use crate::daemon::ProjectConfig;
use crate::sanitizer::{
    Sanitizer, SanitizerConfig, DEFAULT_MAX_IMPL_LINES, HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER,
    WORKTREES_DIR_PLACEHOLDER,
};

/// Default minimum turn duration (seconds) before `Running -> Idle` emits an inbox notice.
pub const DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS: u64 = 0;

/// Default single-tool elapsed duration (seconds) before emitting `UnmanagedLongToolDetected`.
pub const DEFAULT_LONG_TOOL_THRESHOLD_SECS: u64 = 3600;

/// Placeholder prefix for unmanaged directories outside `$HOME` and bound repositories.
pub const EXTERNAL_PLACEHOLDER: &str = "<EXTERNAL>";

/// Resolved project container, sanitizer, and normalized `cwd` for an unmanaged session.
#[derive(Debug, Clone)]
pub struct ResolvedUnmanagedTarget {
    /// Bound `project_id` or `anon:<worker_id>`.
    pub project_id: String,
    /// Project-scoped or `$HOME`-anchored sanitizer.
    pub sanitizer: Sanitizer,
    /// Normalized `<REPO_ROOT>/...`, `<HOME>/...`, or `<EXTERNAL>/...` path, if `cwd` was known.
    pub session_cwd: Option<String>,
}

/// Resolve an unmanaged session's `cwd` against bound projects or `AnonymousProject`.
pub fn resolve_unmanaged_target(
    cwd: Option<&str>,
    projects: &[ProjectConfig],
    worker_id: &str,
    home_dir: &Path,
    worktrees_dir: Option<&Path>,
) -> ResolvedUnmanagedTarget {
    let anon_id = anonymous_project_id(worker_id);
    let anon_sanitizer = || {
        let mut cfg = SanitizerConfig::new(home_dir.join("__panel_anonymous_no_repo__"), home_dir)
            .with_max_impl_lines(DEFAULT_MAX_IMPL_LINES);
        if let Some(wt_dir) = worktrees_dir {
            cfg = cfg.with_worktrees_dir(wt_dir);
        }
        Sanitizer::new(cfg)
    };

    let Some(raw_cwd) = cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return ResolvedUnmanagedTarget {
            project_id: anon_id,
            sanitizer: anon_sanitizer(),
            session_cwd: None,
        };
    };

    // If the caller already sent a placeholder path (e.g. legacy tests or pre-scrubbed input),
    // preserve it and bind to the first project only for `<REPO_ROOT>` when unambiguous.
    if is_placeholder_path(raw_cwd) {
        if raw_cwd.starts_with(REPO_ROOT_PLACEHOLDER) && projects.len() == 1 {
            let project = &projects[0];
            let mut cfg = SanitizerConfig::new(&project.repo_root, home_dir);
            if let Some(wt_dir) = worktrees_dir {
                cfg = cfg.with_worktrees_dir(wt_dir);
            }
            return ResolvedUnmanagedTarget {
                project_id: project.project_id.clone(),
                sanitizer: Sanitizer::new(cfg),
                session_cwd: Some(raw_cwd.to_string()),
            };
        }
        return ResolvedUnmanagedTarget {
            project_id: anon_id,
            sanitizer: anon_sanitizer(),
            session_cwd: Some(raw_cwd.to_string()),
        };
    }

    let cwd_path = Path::new(raw_cwd);
    let canonical_cwd = cwd_path
        .canonicalize()
        .unwrap_or_else(|_| cwd_path.to_path_buf());

    for project in projects {
        let canonical_repo = project
            .repo_root
            .canonicalize()
            .unwrap_or_else(|_| project.repo_root.clone());
        if canonical_cwd.starts_with(&canonical_repo) || cwd_path.starts_with(&project.repo_root) {
            let mut cfg = SanitizerConfig::new(&project.repo_root, home_dir);
            if let Some(wt_dir) = worktrees_dir {
                cfg = cfg.with_worktrees_dir(wt_dir);
            }
            let sanitizer = Sanitizer::new(cfg);
            let normalized = normalize_cwd_with_sanitizer(&sanitizer, raw_cwd);
            return ResolvedUnmanagedTarget {
                project_id: project.project_id.clone(),
                sanitizer,
                session_cwd: Some(normalized),
            };
        }
    }

    // Check manual Git worktrees whose common git dir points back to a bound project's `.git`.
    if let Some((wt_root, common_git_dir)) = find_git_worktree_common_dir(&canonical_cwd) {
        let canonical_common = common_git_dir.canonicalize().unwrap_or(common_git_dir);
        for project in projects {
            let repo_git = project.repo_root.join(".git");
            let canonical_repo_git = repo_git.canonicalize().unwrap_or(repo_git);
            if canonical_common == canonical_repo_git {
                let mut cfg = SanitizerConfig::new(&project.repo_root, home_dir)
                    .with_active_worktree(&wt_root);
                if let Some(wt_dir) = worktrees_dir {
                    cfg = cfg.with_worktrees_dir(wt_dir);
                }
                let sanitizer = Sanitizer::new(cfg);
                let normalized = normalize_cwd_with_sanitizer(&sanitizer, raw_cwd);
                return ResolvedUnmanagedTarget {
                    project_id: project.project_id.clone(),
                    sanitizer,
                    session_cwd: Some(normalized),
                };
            }
        }
    }

    let sanitizer = anon_sanitizer();
    let normalized = normalize_cwd_with_sanitizer(&sanitizer, raw_cwd);
    ResolvedUnmanagedTarget {
        project_id: anon_id,
        sanitizer,
        session_cwd: Some(normalized),
    }
}

fn is_placeholder_path(path: &str) -> bool {
    path.starts_with(REPO_ROOT_PLACEHOLDER)
        || path.starts_with(WORKTREES_DIR_PLACEHOLDER)
        || path.starts_with(HOME_PLACEHOLDER)
        || path.starts_with(EXTERNAL_PLACEHOLDER)
}

fn normalize_cwd_with_sanitizer(sanitizer: &Sanitizer, raw_cwd: &str) -> String {
    let scrubbed = sanitizer.scrub_str(raw_cwd);
    if is_placeholder_path(&scrubbed) {
        return scrubbed;
    }
    let basename = Path::new(raw_cwd)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("root");
    format!("{EXTERNAL_PLACEHOLDER}/{basename}")
}

/// Walk ancestors of `dir` for a `.git` file (linked worktree) and resolve its `commondir`.
fn find_git_worktree_common_dir(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut current = Some(dir);
    while let Some(ancestor) = current {
        let dot_git = ancestor.join(".git");
        if dot_git.is_file() {
            let contents = fs::read_to_string(&dot_git).ok()?;
            let gitdir_line = contents
                .lines()
                .find_map(|line| line.trim().strip_prefix("gitdir:"))?
                .trim();
            let gitdir_path = {
                let p = PathBuf::from(gitdir_line);
                if p.is_absolute() {
                    p
                } else {
                    ancestor.join(p)
                }
            };
            let commondir_file = gitdir_path.join("commondir");
            if let Ok(common_rel) = fs::read_to_string(&commondir_file) {
                let common_rel = common_rel.trim();
                let common_path = PathBuf::from(common_rel);
                let resolved = if common_path.is_absolute() {
                    common_path
                } else {
                    gitdir_path.join(common_path)
                };
                return Some((ancestor.to_path_buf(), resolved));
            }
            return None;
        }
        if dot_git.is_dir() {
            return Some((ancestor.to_path_buf(), dot_git));
        }
        current = ancestor.parent();
    }
    None
}

/// Linux `/proc/<pid>/stat` start-time ticks (field 22) to guard against OS PID reuse.
#[cfg(target_os = "linux")]
pub fn process_start_time_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let comm_end = stat.rfind(')')?;
    // Field 3 is token 0 after `')'`; field 22 (`starttime`) is token 19.
    let token = stat[comm_end + 1..].split_whitespace().nth(19)?;
    token.parse::<u64>().ok()
}

#[cfg(not(target_os = "linux"))]
pub fn process_start_time_ticks(_pid: u32) -> Option<u64> {
    None
}

fn is_recorded_process_alive(pid: u32, expected_start_ticks: Option<u64>) -> bool {
    if !is_process_alive(pid) {
        return false;
    }
    if let (Some(expected), Some(actual)) = (expected_start_ticks, process_start_time_ticks(pid)) {
        return expected == actual;
    }
    true
}

/// Pending `ask_human_decision` metadata persisted for an unmanaged session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUnmanagedAsk {
    /// Worker-assigned ask id (`ask-000001`).
    pub ask_id: String,
    /// Client-assigned idempotent ask id, if provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ask_id: Option<String>,
    /// Sanitized question text, quoted on `UnmanagedUnexpectedStop` if the process crashes.
    pub question: String,
}

/// Durable record for one active `UnmanagedAgentSession`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmanagedSessionRecord {
    pub session_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start_time_ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    pub state: AgentRunState,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_started_at_ms: Option<i64>,
    pub last_seen_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_started_at_ms: Option<i64>,
    /// Next timestamp (Unix ms) at which `UnmanagedLongToolDetected` may fire (`None` = waiting for snooze or no active tool).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_tool_next_notify_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_ask: Option<PendingUnmanagedAsk>,
}

/// Input to [`UnmanagedSessionLedger::record_heartbeat`].
#[derive(Debug, Clone)]
pub struct UnmanagedHeartbeatUpdate {
    pub session_id: String,
    pub project_id: String,
    pub agent_kind: Option<AgentRuntimeKind>,
    pub pid: Option<u32>,
    pub session_cwd: Option<String>,
    pub session_label: Option<String>,
    pub state: AgentRunState,
    pub active_tool: Option<String>,
    pub tool_call_id: Option<String>,
    pub tool_started_at_ms: Option<i64>,
    pub last_turn_duration_ms: Option<u64>,
    pub turn_summary: Option<String>,
    pub reported_at_ms: i64,
}

/// Events produced by a heartbeat or supervisor poll.
#[derive(Debug, Default)]
pub struct SupervisionEvents {
    pub events: Vec<WorkerEvent>,
    pub cancel_asks_for_sessions: Vec<String>,
}

/// Durable `~/.panel/unmanaged-sessions.json` ledger + supervision evaluator.
#[derive(Debug)]
pub struct UnmanagedSessionLedger {
    path: Option<PathBuf>,
    sessions: BTreeMap<String, UnmanagedSessionRecord>,
}

impl UnmanagedSessionLedger {
    /// Load from disk if `path` exists; otherwise start empty.
    pub fn load(path: Option<PathBuf>) -> Self {
        let sessions = path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Vec<UnmanagedSessionRecord>>(&raw).ok())
            .map(|list| {
                list.into_iter()
                    .map(|rec| (rec.session_id.clone(), rec))
                    .collect()
            })
            .unwrap_or_default();
        Self { path, sessions }
    }

    /// Persist active unmanaged sessions to disk with `0600` permissions on Unix.
    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let records: Vec<&UnmanagedSessionRecord> = self.sessions.values().collect();
        let Ok(json) = serde_json::to_string_pretty(&records) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            }
            let _ = fs::rename(&tmp, path);
        }
    }

    /// Look up a session record by id.
    pub fn get(&self, session_id: &str) -> Option<&UnmanagedSessionRecord> {
        self.sessions.get(session_id)
    }

    /// Snapshot all active unmanaged sessions for `ReconcileSnapshot`.
    pub fn active_session_reports(&self) -> Vec<ActiveSessionReport> {
        self.sessions
            .values()
            .map(|rec| ActiveSessionReport {
                session_id: rec.session_id.clone(),
                scope: SessionScope::Unmanaged,
                brief_id: None,
                proposal_round: None,
                ticket_id: None,
                state: rec.state,
                started_at_ms: rec.started_at_ms,
            })
            .collect()
    }

    /// Record an open `ask_human_decision` waiter so crashes can quote it and restarts can re-attach.
    #[allow(clippy::too_many_arguments)]
    pub fn set_pending_ask(
        &mut self,
        session_id: &str,
        project_id: &str,
        agent_kind: Option<AgentRuntimeKind>,
        session_cwd: Option<String>,
        session_label: Option<String>,
        ask: PendingUnmanagedAsk,
        now_ms: i64,
    ) {
        let rec = self
            .sessions
            .entry(session_id.to_string())
            .or_insert_with(|| UnmanagedSessionRecord {
                session_id: session_id.to_string(),
                project_id: project_id.to_string(),
                agent_kind,
                pid: None,
                pid_start_time_ticks: None,
                session_cwd: session_cwd.clone(),
                session_label: session_label.clone(),
                state: AgentRunState::AwaitingHuman,
                started_at_ms: now_ms,
                turn_started_at_ms: None,
                last_seen_ms: now_ms,
                active_tool: None,
                tool_call_id: None,
                tool_started_at_ms: None,
                long_tool_next_notify_at_ms: None,
                pending_ask: None,
            });
        rec.pending_ask = Some(ask);
        rec.last_seen_ms = now_ms;
        self.save();
    }

    /// Clear `pending_ask` once resolved or cancelled.
    pub fn clear_pending_ask(&mut self, session_id: &str, ask_id: Option<&str>) {
        let Some(rec) = self.sessions.get_mut(session_id) else {
            return;
        };
        let matches = match (ask_id, rec.pending_ask.as_ref()) {
            (Some(id), Some(pending)) => pending.ask_id == id,
            (None, Some(_)) => true,
            _ => false,
        };
        if matches {
            rec.pending_ask = None;
            self.save();
        }
    }

    /// Snooze an active long-running tool reminder by another `long_tool_threshold_secs`.
    pub fn snooze_long_tool(
        &mut self,
        session_id: &str,
        now_ms: i64,
        long_tool_threshold_secs: u64,
    ) -> bool {
        let Some(rec) = self.sessions.get_mut(session_id) else {
            return false;
        };
        if rec.active_tool.is_none() {
            return false;
        }
        let interval_ms =
            i64::try_from(long_tool_threshold_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        rec.long_tool_next_notify_at_ms = Some(now_ms.saturating_add(interval_ms));
        self.save();
        true
    }

    /// Apply a heartbeat update and return any derived `WorkerEvent`s.
    pub fn record_heartbeat(
        &mut self,
        update: UnmanagedHeartbeatUpdate,
        idle_notify_min_turn_secs: u64,
        long_tool_threshold_secs: u64,
    ) -> Vec<WorkerEvent> {
        let mut events = Vec::new();
        let prev = self.sessions.get(&update.session_id).cloned();

        // Detect tool completion when active_tool clears or changes.
        if let Some(prev_rec) = &prev {
            if let Some(prev_tool) = &prev_rec.active_tool {
                let tool_cleared = update.active_tool.is_none();
                let tool_changed = update
                    .active_tool
                    .as_ref()
                    .is_some_and(|next| next != prev_tool)
                    || (prev_rec.tool_call_id.is_some()
                        && update.tool_call_id.is_some()
                        && prev_rec.tool_call_id != update.tool_call_id);
                if tool_cleared || tool_changed {
                    events.push(WorkerEvent::UnmanagedToolCompleted(
                        panel_protocol::UnmanagedToolCompletedEvent {
                            session_id: update.session_id.clone(),
                            tool_call_id: prev_rec.tool_call_id.clone(),
                            tool_name: Some(prev_tool.clone()),
                            completed_at_ms: update.reported_at_ms,
                        },
                    ));
                }
            }
        }

        // Terminal states close the session and remove it from the active ledger.
        if matches!(
            update.state,
            AgentRunState::Completed | AgentRunState::Failed | AgentRunState::Aborted
        ) {
            events.push(WorkerEvent::SessionEnded(
                panel_protocol::SessionEndedEvent {
                    session_id: update.session_id.clone(),
                    managed: false,
                    final_state: update.state,
                },
            ));
            self.sessions.remove(&update.session_id);
            self.save();
            return events;
        }

        let prev_state = prev.as_ref().map(|r| r.state);
        let merged_agent_kind = update
            .agent_kind
            .or_else(|| prev.as_ref().and_then(|r| r.agent_kind));
        let merged_cwd = update
            .session_cwd
            .clone()
            .or_else(|| prev.as_ref().and_then(|r| r.session_cwd.clone()));
        let merged_label = update
            .session_label
            .clone()
            .or_else(|| prev.as_ref().and_then(|r| r.session_label.clone()));

        let effective_tool_started_at_ms = match (&update.active_tool, update.tool_started_at_ms) {
            (Some(_), Some(ts)) => Some(ts),
            (Some(tool), None) => prev
                .as_ref()
                .filter(|r| {
                    r.active_tool.as_deref() == Some(tool.as_str())
                        && r.tool_call_id == update.tool_call_id
                })
                .and_then(|r| r.tool_started_at_ms)
                .or(Some(update.reported_at_ms)),
            (None, _) => None,
        };

        let same_tool_as_prev = prev.as_ref().is_some_and(|r| {
            r.active_tool == update.active_tool
                && r.active_tool.is_some()
                && r.tool_call_id == update.tool_call_id
        });
        let interval_ms =
            i64::try_from(long_tool_threshold_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let long_tool_next_notify_at_ms = if same_tool_as_prev {
            prev.as_ref().and_then(|r| r.long_tool_next_notify_at_ms)
        } else {
            effective_tool_started_at_ms.map(|start| start.saturating_add(interval_ms))
        };

        let merged_pid = update.pid.or_else(|| prev.as_ref().and_then(|r| r.pid));
        let merged_start_ticks = match (merged_pid, prev.as_ref()) {
            (Some(pid), Some(prev_rec)) if prev_rec.pid == Some(pid) => prev_rec
                .pid_start_time_ticks
                .or_else(|| process_start_time_ticks(pid)),
            (Some(pid), _) => process_start_time_ticks(pid),
            (None, _) => None,
        };

        events.push(WorkerEvent::AgentHeartbeat(
            panel_protocol::AgentHeartbeatEvent {
                session_id: update.session_id.clone(),
                managed: false,
                agent_kind: merged_agent_kind,
                state: update.state,
                active_tool: update.active_tool.clone(),
                tool_started_at_ms: effective_tool_started_at_ms,
                cwd: merged_cwd.clone(),
                session_label: merged_label.clone(),
                reported_at_ms: update.reported_at_ms,
            },
        ));

        // Emit UnmanagedInteractiveIdleReported on Running/Starting -> Idle when turn >= threshold.
        if update.state == AgentRunState::Idle
            && matches!(
                prev_state,
                Some(AgentRunState::Running | AgentRunState::Starting) | None
            )
        {
            let computed_turn_ms = prev
                .as_ref()
                .and_then(|r| r.turn_started_at_ms)
                .map(|start| {
                    u64::try_from(update.reported_at_ms.saturating_sub(start).max(0)).unwrap_or(0)
                });
            let turn_ms = match update.last_turn_duration_ms {
                Some(ms) if ms > 0 => ms,
                _ => computed_turn_ms.unwrap_or(0),
            };
            let has_measured_duration =
                update.last_turn_duration_ms.is_some() || computed_turn_ms.is_some();
            let min_ms = idle_notify_min_turn_secs.saturating_mul(1000);
            if idle_notify_min_turn_secs == 0 || (has_measured_duration && turn_ms >= min_ms) {
                events.push(WorkerEvent::UnmanagedInteractiveIdleReported(
                    panel_protocol::UnmanagedInteractiveIdleReportedEvent {
                        session_id: update.session_id.clone(),
                        project_id: Some(update.project_id.clone()),
                        agent_kind: merged_agent_kind,
                        session_cwd: merged_cwd.clone(),
                        session_label: merged_label.clone(),
                        last_turn_duration_ms: turn_ms,
                        turn_summary: update.turn_summary.clone(),
                        reported_at_ms: update.reported_at_ms,
                    },
                ));
            }
        }

        let turn_started_at_ms = match update.state {
            AgentRunState::Running => prev
                .as_ref()
                .filter(|r| {
                    matches!(
                        r.state,
                        AgentRunState::Running | AgentRunState::AwaitingHuman
                    )
                })
                .and_then(|r| r.turn_started_at_ms)
                .or(Some(update.reported_at_ms)),
            AgentRunState::AwaitingHuman => prev.as_ref().and_then(|r| r.turn_started_at_ms),
            _ => None,
        };

        let record = UnmanagedSessionRecord {
            session_id: update.session_id.clone(),
            project_id: update.project_id,
            agent_kind: merged_agent_kind,
            pid: merged_pid,
            pid_start_time_ticks: merged_start_ticks,
            session_cwd: merged_cwd,
            session_label: merged_label,
            state: update.state,
            started_at_ms: prev
                .as_ref()
                .map(|r| r.started_at_ms)
                .unwrap_or(update.reported_at_ms),
            turn_started_at_ms,
            last_seen_ms: update.reported_at_ms,
            active_tool: update.active_tool,
            tool_call_id: update.tool_call_id,
            tool_started_at_ms: effective_tool_started_at_ms,
            long_tool_next_notify_at_ms,
            pending_ask: prev.and_then(|r| r.pending_ask),
        };
        self.sessions.insert(update.session_id, record);
        self.save();
        events
    }

    /// Probe OS `pid` liveness and check `long_tool_threshold_secs` across all active sessions.
    pub fn poll_supervision(&mut self, now_ms: i64) -> SupervisionEvents {
        let mut out = SupervisionEvents::default();
        let mut dead_sessions = Vec::new();
        let mut changed = false;

        for (session_id, rec) in &mut self.sessions {
            if let Some(pid) = rec.pid {
                if !is_recorded_process_alive(pid, rec.pid_start_time_ticks) {
                    dead_sessions.push(session_id.clone());
                    continue;
                }
            }

            if let (Some(tool_name), Some(tool_started_at_ms), Some(next_notify_at_ms)) = (
                rec.active_tool.as_ref(),
                rec.tool_started_at_ms,
                rec.long_tool_next_notify_at_ms,
            ) {
                if now_ms >= next_notify_at_ms {
                    let elapsed_secs =
                        u64::try_from(now_ms.saturating_sub(tool_started_at_ms).max(0) / 1000)
                            .unwrap_or(0);
                    out.events.push(WorkerEvent::UnmanagedLongToolDetected(
                        panel_protocol::UnmanagedLongToolDetectedEvent {
                            session_id: session_id.clone(),
                            project_id: Some(rec.project_id.clone()),
                            agent_kind: rec.agent_kind,
                            session_cwd: rec.session_cwd.clone(),
                            session_label: rec.session_label.clone(),
                            tool_name: tool_name.clone(),
                            tool_call_id: rec.tool_call_id.clone(),
                            tool_started_at_ms,
                            elapsed_secs,
                            detected_at_ms: now_ms,
                        },
                    ));
                    // Wait for Commander snooze before emitting another reminder for this tool.
                    rec.long_tool_next_notify_at_ms = None;
                    changed = true;
                }
            }
        }

        for session_id in dead_sessions {
            if let Some(rec) = self.sessions.remove(&session_id) {
                if rec.pending_ask.is_some() {
                    out.cancel_asks_for_sessions.push(session_id.clone());
                }
                out.events
                    .push(WorkerEvent::UnmanagedUnexpectedStopDetected(
                        panel_protocol::UnmanagedUnexpectedStopDetectedEvent {
                            session_id: session_id.clone(),
                            project_id: Some(rec.project_id),
                            agent_kind: rec.agent_kind,
                            session_cwd: rec.session_cwd,
                            session_label: rec.session_label,
                            pending_ask_id: rec.pending_ask.as_ref().map(|a| a.ask_id.clone()),
                            pending_question: rec.pending_ask.as_ref().map(|a| a.question.clone()),
                            detected_at_ms: now_ms,
                        },
                    ));
                out.events.push(WorkerEvent::SessionEnded(
                    panel_protocol::SessionEndedEvent {
                        session_id,
                        managed: false,
                        final_state: AgentRunState::Failed,
                    },
                ));
                changed = true;
            }
        }

        if changed {
            self.save();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn resolves_bound_repo_subdir_and_manual_git_worktree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let repo = home.join("code/ADeck");
        let subdir = repo.join("crates/panel-worker");
        let worktree = tmp.path().join("manual-wt");
        fs::create_dir_all(repo.join(".git/worktrees/manual-wt")).expect("create git dir");
        fs::create_dir_all(&subdir).expect("create subdir");
        fs::create_dir_all(&worktree).expect("create worktree");
        fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}\n",
                repo.join(".git/worktrees/manual-wt").display()
            ),
        )
        .expect("write .git file");
        fs::write(repo.join(".git/worktrees/manual-wt/commondir"), "../..\n")
            .expect("write commondir");

        let projects = vec![ProjectConfig::new("proj-adeck", "ADeck", &repo)];

        let sub_res = resolve_unmanaged_target(
            Some(&subdir.to_string_lossy()),
            &projects,
            "worker-1",
            &home,
            None,
        );
        assert_eq!(sub_res.project_id, "proj-adeck");
        assert_eq!(
            sub_res.session_cwd.as_deref(),
            Some("<REPO_ROOT>/crates/panel-worker")
        );

        let wt_res = resolve_unmanaged_target(
            Some(&worktree.to_string_lossy()),
            &projects,
            "worker-1",
            &home,
            None,
        );
        assert_eq!(wt_res.project_id, "proj-adeck");
        assert_eq!(wt_res.session_cwd.as_deref(), Some("<REPO_ROOT>"));
    }

    #[test]
    fn resolves_unbound_home_and_external_paths_to_anonymous_project() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let scratch = home.join("scratch-demo");
        let external = tmp.path().join("opt-project");
        fs::create_dir_all(&scratch).expect("scratch");
        fs::create_dir_all(&external).expect("external");

        let projects = vec![ProjectConfig::new("proj-1", "Bound", home.join("bound"))];

        let home_res = resolve_unmanaged_target(
            Some(&scratch.to_string_lossy()),
            &projects,
            "wrk-a",
            &home,
            None,
        );
        assert_eq!(home_res.project_id, "anon:wrk-a");
        assert_eq!(home_res.session_cwd.as_deref(), Some("<HOME>/scratch-demo"));

        let ext_res = resolve_unmanaged_target(
            Some(&external.to_string_lossy()),
            &projects,
            "wrk-a",
            &home,
            None,
        );
        assert_eq!(ext_res.project_id, "anon:wrk-a");
        assert_eq!(
            ext_res.session_cwd.as_deref(),
            Some("<EXTERNAL>/opt-project")
        );
    }

    #[test]
    fn ledger_tracks_idle_threshold_long_tool_snooze_and_dead_pid_crash() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ledger_path = tmp.path().join("unmanaged-sessions.json");
        let mut ledger = UnmanagedSessionLedger::load(Some(ledger_path.clone()));

        // Spawn a sleeping child process we can kill cleanly.
        let mut child = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();

        // Start running with a tool.
        let evs = ledger.record_heartbeat(
            UnmanagedHeartbeatUpdate {
                session_id: "unm-1".to_string(),
                project_id: "anon:w1".to_string(),
                agent_kind: Some(AgentRuntimeKind::Pi),
                pid: Some(pid),
                session_cwd: Some("<HOME>/demo".to_string()),
                session_label: Some("demo".to_string()),
                state: AgentRunState::Running,
                active_tool: Some("bash".to_string()),
                tool_call_id: Some("tc-1".to_string()),
                tool_started_at_ms: Some(1_000),
                last_turn_duration_ms: None,
                turn_summary: None,
                reported_at_ms: 1_000,
            },
            30,
            60,
        );
        assert_eq!(evs.len(), 1);
        assert!(matches!(evs[0], WorkerEvent::AgentHeartbeat(_)));

        // Before 60s threshold: no long tool event, live pid not flagged crashed.
        let poll1 = ledger.poll_supervision(30_000);
        assert!(poll1.events.is_empty());

        // Past 60s threshold while pid alive: emits UnmanagedLongToolDetected once.
        let poll2 = ledger.poll_supervision(62_000);
        assert_eq!(poll2.events.len(), 1);
        assert!(matches!(
            poll2.events[0],
            WorkerEvent::UnmanagedLongToolDetected(_)
        ));
        let poll3 = ledger.poll_supervision(65_000);
        assert!(poll3.events.is_empty());

        // Snooze advances next notification by 60s.
        assert!(ledger.snooze_long_tool("unm-1", 65_000, 60));
        assert!(ledger.poll_supervision(100_000).events.is_empty());
        assert_eq!(ledger.poll_supervision(126_000).events.len(), 1);

        // Transition to Idle after 45s turn (>= 30s) completes tool and emits InteractiveIdle.
        let evs2 = ledger.record_heartbeat(
            UnmanagedHeartbeatUpdate {
                session_id: "unm-1".to_string(),
                project_id: "anon:w1".to_string(),
                agent_kind: Some(AgentRuntimeKind::Pi),
                pid: Some(pid),
                session_cwd: Some("<HOME>/demo".to_string()),
                session_label: Some("demo".to_string()),
                state: AgentRunState::Idle,
                active_tool: None,
                tool_call_id: None,
                tool_started_at_ms: None,
                last_turn_duration_ms: Some(45_000),
                turn_summary: Some("Refactored tests".to_string()),
                reported_at_ms: 130_000,
            },
            30,
            60,
        );
        assert!(evs2
            .iter()
            .any(|e| matches!(e, WorkerEvent::UnmanagedToolCompleted(_))));
        assert!(evs2
            .iter()
            .any(|e| matches!(e, WorkerEvent::UnmanagedInteractiveIdleReported(_))));

        // Record a pending ask and kill the child; reload ledger to test persistence across restart.
        ledger.set_pending_ask(
            "unm-1",
            "anon:w1",
            Some(AgentRuntimeKind::Pi),
            Some("<HOME>/demo".to_string()),
            Some("demo".to_string()),
            PendingUnmanagedAsk {
                ask_id: "ask-000001".to_string(),
                client_ask_id: Some("c-1".to_string()),
                question: "Continue?".to_string(),
            },
            131_000,
        );
        let _ = child.kill();
        let _ = child.wait();

        let mut reloaded = UnmanagedSessionLedger::load(Some(ledger_path));
        let crash_poll = reloaded.poll_supervision(135_000);
        assert_eq!(
            crash_poll.cancel_asks_for_sessions,
            vec!["unm-1".to_string()]
        );
        assert!(crash_poll.events.iter().any(|e| matches!(
            e,
            WorkerEvent::UnmanagedUnexpectedStopDetected(ev)
            if ev.pending_question.as_deref() == Some("Continue?")
        )));
        assert!(crash_poll.events.iter().any(|e| matches!(
            e,
            WorkerEvent::SessionEnded(ev) if ev.final_state == AgentRunState::Failed
        )));
        assert!(reloaded.active_session_reports().is_empty());
    }
}
