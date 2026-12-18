//! `panel-worker` — the Work PC daemon that talks to `panel-hub` and drives local agents.
//!
//! The crate is assembled ticket by ticket:
//!
//! * [`active_subagents`] — the [`ActiveSubagentProbe`](active_subagents::ActiveSubagentProbe)
//!   seam answering "does this Pi session still have live detached subagent runs?" per the
//!   pi-subagents host contract: the default [`FileActiveSubagentProbe`](active_subagents::FileActiveSubagentProbe)
//!   reads `status.json` lifecycle artifacts under `<temp_root>/async-subagent-runs`, matching
//!   both `sessionFile` and bare-id identities, preferring recorded runner `pid` liveness over
//!   file age, and keeping paused workflows with live steps alive. Shared by the managed Stage 3
//!   runner and the unmanaged heartbeat gate.
//! * [`sanitizer`] — the three-layer deterministic [`Sanitizer`](sanitizer::Sanitizer) that
//!   rewrites `<REPO_ROOT>`/`<HOME>` paths in place (L2 normalization), blocks credentials and
//!   high-entropy tokens (L1), blocks private network fingerprints (L2 blocking), and blocks
//!   `>15`-line control-flow implementation blocks while letting arbitrarily long public contract
//!   signatures through (L3).
//! * [`baseline_scanner`] — [`BaselineScanner`](baseline_scanner::BaselineScanner) builds a
//!   sanitized `RepoBaselineFacts` for a bound repository.
//! * [`hub_link`] — [`HubLink`](hub_link::HubLink) is the enterprise-proxy-friendly outbound link:
//!   system/custom CA trust, `HTTPS_PROXY` routing, a local SQLite WAL event buffer with monotonic
//!   `seq_id`, reconnect reconcile, and 25-second long-polling.
//! * [`local_ipc`] — [`LocalIpcServer`](local_ipc::LocalIpcServer) is the `127.0.0.1`-only server
//!   guarded by `~/.panel/ipc.token`, giving `pi-panel-bridge` synchronous in-turn validation
//!   (`422` self-repair), Tier 2 gate checks, human decision forwarding, and unmanaged heartbeats.
//! * [`drivers`] — the L2 managed agent driver layer: the generic
//!   [`drivers::AgentDriver`] trait plus the `pi --mode rpc` implementation
//!   [`drivers::PiDriver`]. A managed [`drivers::ManagedAgentSession`] is the single authoritative
//!   lifecycle and telemetry channel for a session `panel-worker` spawned; its `stdin`/`stdout`
//!   JSONL stream is the only lifecycle source for those sessions, so the L1 `pi-panel-bridge`
//!   extension stays silent for them (see `docs/specs/m6-agent-plugins.md` §1 and `GLOSSARY.md`).
//! * [`worktree_mgr`] — the Git worktree lifecycle: the WSL `/mnt/[a-z]` performance guard, the
//!   detached `chmod -R a-w` read-only snapshot Stage 2 runs in, and Stage 3 ticket worktrees.
//! * [`daemon`] — the composition root: [`DaemonConfig`](daemon::DaemonConfig) reads the Hub URL,
//!   the `Node Token` and the project/repository binding from the environment, and
//!   [`Daemon`](daemon::Daemon) assembles `hub_link`, `local_ipc`, `worktree_mgr`, the Stage 2 runner
//!   and the Stage 3/4 `implement_flow_runner` over one `Sanitizer` and dispatches every `HubCommand` variant.
//! * [`explore_compare_runner`] — executes Stage 2.1 (`Stage2RoundKind::Explore`) and Stage 2.3
//!   (`Stage2RoundKind::Compare`) inside such a snapshot and queues the scrubbed completion event.
//! * [`implement_flow_runner`] — Stage 3 and Stage 4: [`ImplementFlowRunner`](implement_flow_runner::ImplementFlowRunner)
//!   performs Stage 2→3 pre-flight branch preparation, drives session-mode `/pi-matt-implement-flow`
//!   with incremental ledger projection and two-channel human pause catching, runs `global_acceptance_cmds`,
//!   and handles Stage 4 `FinalizeAcceptance` and `ReworkStage4`.
//!
//! The read-only-exploration profile is a *process-level* guarantee: `Stage2ReadOnly` spawns `pi`
//! with `--tools read,grep,find,ls`, so `bash`, `edit`, and `write` do not exist inside the child
//! at all rather than being denied by a prompt. Inside a Stage 2 snapshot the checkout is `chmod -R
//! a-w` as well, so even a tool that does write hits the OS's `EACCES`.
//!
//! Vocabulary follows `GLOSSARY.md` §5: a payload leaving the workstation passes through
//! `Sanitizer::scrub_and_validate`, and repository paths travel as `<REPO_ROOT>/…`.
//!
//! # Where the sequence number lives
//!
//! `docs/architecture.md` describes the L2 stream as carrying a monotonic `seq_id`. This crate's
//! driver does not assign one: `panel-protocol`'s `WorkerEventEnvelope` owns `seq_id` (with
//! `worker_id` and `emitted_at_ms`) at the Hub-upload boundary, which is the layer that
//! deduplicates a retried batch. Adding a second counter here would give one event two competing
//! sequences, so [`drivers::AgentTelemetryEvent`] stays unsequenced and is consumed in stream
//! order.
//!
//! ```text
//! drivers::AgentDriver        trait: spawn a managed session from a SpawnConfig
//! drivers::PiDriver           `pi --mode rpc` command line, env, and supervision
//! drivers::ManagedAgentSession trait: prompt, feedback, abort, subscribe to telemetry
//! drivers::AgentTelemetryEvent typed stdout JSONL events broadcast to subscribers
//!
//! owned_paths::path_is_owned             the one `owned_paths` boundary check (L1 gate + Phase A)
//! worktree_mgr::WorktreeManager          where worktrees live (`worktrees_dir`, default `~/.panel/worktrees`)
//! worktree_mgr::ReadOnlyWorktreeGuard    one Stage 2 snapshot: `chmod -R a-w`, restore, remove
//! worktree_mgr::WslMountWarning          the structured `/mnt/<drive>` performance warning
//! explore_compare_runner::ExploreCompareRunner  Stage 2.1/2.3 execution loop
//! explore_compare_runner::Stage2RunRequest      one round: kind, brief, round, HEAD, prompt
//!
//! implement_flow_runner::ImplementFlowRunner    Stage 3 /pi-matt-implement-flow + Stage 4 acceptance
//! implement_flow_runner::Stage4Request          global acceptance commands for Stage 4 bundle
//! ```

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod active_subagents;
pub mod baseline_scanner;
pub mod bridge_installer;
pub mod daemon;
pub mod doctor;
pub mod drivers;
pub mod explore_compare_runner;
pub mod hub_link;
pub mod implement_flow_runner;
pub mod local_ipc;
pub mod sandbox;
pub mod sanitizer;
pub mod spec_materializer;
pub mod stage2_grill_runner;
pub mod unmanaged_supervisor;
pub mod worktree_mgr;

pub use active_subagents::{
    pi_subagents_async_runs_dir, pi_subagents_temp_root, ActiveSubagentProbe,
    FileActiveSubagentProbe, NoActiveSubagents, PID_LESS_FRESHNESS_WINDOW,
};
pub use baseline_scanner::{BaselineHealthContext, BaselineScanError, BaselineScanner};
pub use bridge_installer::{
    bridges_status, install_bridges, BridgeInstallReport, BridgeStatusReport,
};
pub use daemon::{
    Daemon, DaemonConfig, DaemonError, LiveSessionGuard, LiveSessionHandle, ProjectConfig,
    SessionRegistry, WorkerConfigFile, DEFAULT_MAX_CONCURRENT_SESSIONS,
    IMPLEMENT_FLOW_TIMEOUT_SECS_ENV, WORKTREES_DIR_ENV,
};
pub use doctor::{
    format_doctor_report_json, format_doctor_report_text, inspect_project_health,
    is_executable_binary, DoctorConfig, MAX_AGENTS_DOC_BYTES, MAX_AGENTS_DOC_LINES,
};
pub use explore_compare_runner::{
    ExploreCompareRunner, Stage2IpcEndpoint, Stage2RoundKind, Stage2RunError, Stage2RunOutcome,
    Stage2RunRequest, DEFAULT_STAGE2_TIMEOUT,
};
pub use hub_link::{
    backoff_delay, EmitOutcome, HubLink, HubLinkConfig, HubLinkError, HubLinkState,
    OutboundEventQueue, OutboundEventSink, ProxyConfig, WorkerGatewayEndpoints,
};
pub use implement_flow_runner::{
    acceptance_tag, implement_flow_session_id, AgentSpawnDefaults, FinalizeOutcome,
    ImplementFlowError, ImplementFlowMode, ImplementFlowRunOutcome, ImplementFlowRunner,
    PreFlightOutcome, Stage4Acceptance, Stage4Request, DEFAULT_IMPLEMENT_FLOW_TIMEOUT,
    DEFAULT_LEDGER_POLL_INTERVAL, DEFAULT_LOG_TAIL_LINES, DEFAULT_VERIFY_CMD_TIMEOUT,
    TIMED_OUT_EXIT_CODE,
};
pub use local_ipc::{LocalIpcConfig, LocalIpcError, LocalIpcServer, RunningLocalIpc};
pub use sandbox::{
    run_sandbox_exec_from_args, wrap_command, wrap_command_with_probe, ManagedSandboxSpec,
    SandboxError, SandboxMode, SandboxProbeStatus, SANDBOX_EXEC_SUBCOMMAND,
};
pub use sanitizer::{
    Sanitizer, SanitizerConfig, SanitizerError, SanitizerViolation, DEFAULT_MAX_IMPL_LINES,
    HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER, WORKTREES_DIR_PLACEHOLDER,
};
pub use spec_materializer::{
    apply_domain_doc_draft, mark_scratch_spec_status, materialize_spec,
    materialize_stage2_artifacts, sync_ticket_dag, AppliedDomainDocs, MaterializeError,
    MaterializedStage2, SpecQueryError, SpecQueryRunner, DEFAULT_SPEC_QUERY_TIMEOUT,
};
pub use unmanaged_supervisor::{
    resolve_unmanaged_target, PendingUnmanagedAsk, ResolvedUnmanagedTarget,
    UnmanagedHeartbeatUpdate, UnmanagedSessionLedger, UnmanagedSessionRecord,
    DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS, DEFAULT_LONG_TOOL_THRESHOLD_SECS, EXTERNAL_PLACEHOLDER,
};
pub use worktree_mgr::{
    detect_wsl_mnt_path, is_wsl_mnt_path, ReadOnlyWorktreeGuard, TicketWorktreeGuard,
    WorktreeError, WorktreeManager, WslMountWarning,
};

/// The `~/.panel` directory the daemon owns (state database, IPC token, `state/` markers, default worktrees).
///
/// Returns `None` when the process has no `HOME`: without it the daemon has nowhere private to
/// keep the IPC token or the offline event buffer, so callers must treat that as fatal rather
/// than silently falling back to the current directory.
pub fn panel_home_dir() -> Option<PathBuf> {
    panel_home_dir_from(std::env::var_os("HOME"))
}

/// The `~/.panel` directory, resolved from an explicit `HOME` value.
pub fn panel_home_dir_from(home: Option<OsString>) -> Option<PathBuf> {
    let home = home?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".panel"))
}

/// The current wall clock in Unix milliseconds; `0` if the clock is before the epoch.
///
/// Wire timestamps (`emitted_at_ms`, `reported_at_ms`) are Unix milliseconds throughout
/// `panel-protocol`, so the daemon has exactly one place that reads the clock.
pub fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}
