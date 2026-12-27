//! The `panel-worker` daemon: the composition root that turns the crate's modules into the M4
//! process the specs describe.
//!
//! `docs/specs/m4-panel-worker.md` §"Solution" and `docs/specs/production-hardening-and-fixes.md`
//! (D-H3, D-H6, D-H7, D-H8) describe one long-lived binary on the developer's work PC that can
//! serve one or many local repositories simultaneously:
//!
//! 1. **Configuration** — [`DaemonConfig::from_env`] loads `~/.panel/worker.toml` (or the path
//!    from `PANEL_WORKER_CONFIG`, supporting both zero-dependency TOML and `.json` via
//!    `serde_json`), declaring `max_concurrent_sessions` (default `4`, overridable via
//!    `PANEL_MAX_CONCURRENT_SESSIONS`), optional `PANEL_BRIDGE_EXTENSION`, and multiple
//!    `[[projects]]`. Single-project env vars (`PANEL_PROJECT_ID`, `PANEL_REPO_ROOT`,
//!    `PANEL_TARGET_BRANCH`, `PANEL_ACCEPTANCE_CMDS`) remain supported as backwards-compatible
//!    fallback when no config file is specified.
//! 2. **Assembly** — [`Daemon::start`] builds one [`HubLink`], one [`LocalIpcServer`], one shared
//!    global concurrency semaphore, and a per-project registry of [`Sanitizer`] (using real
//!    `$HOME` and canonicalized `repo_root`), [`WorktreeManager`], [`BaselineScanner`],
//!    [`ExploreCompareRunner`] (wired with `extension_paths` and live session tracking), and
//!    [`VerifyLoop`].
//! 3. **Dispatch** — [`Daemon::dispatch`] routes every [`HubCommand`] by `project_id` (or
//!    brief/commit resolution for `DispatchTicket`), deduplicates in-flight Stage 2 rounds by
//!    `(brief_id, round, kind)` and Stage 3 tickets by session id, enforces the global concurrency
//!    cap via `tokio::sync::Semaphore`, delivers `InjectFeedback` directly to live managed
//!    sessions via `RpcCommand::feedback` (`streamingBehavior: "steer"`), and wakes blocked Tier 2
//!    `gate-check` waiters in place on `DecisionReply` (`gate_id`) while retaining ADR-0009's
//!    one-shot `Tier2Approvals::grant` fallback.
//! 4. **Lifecycle** — [`Daemon::run`] emits `WorkerEvent::ProjectSync`, scans all project
//!    baselines, reconciles pending Stage 4 sign-offs, drives [`HubLink::run`], tracks every live
//!    managed session via `HubLink::track_session` / `untrack_session`, consumes every
//!    `ReconcileDirective`, reloads `worker.toml` on `SIGHUP`, and shuts down cleanly by aborting
//!    every active session and stopping the loopback IPC listener.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use panel_protocol::{
    AcceptanceFinalizeFailedEvent, ActiveSessionReport, AgentHeartbeatEvent, AgentRunState,
    AttentionResolution, DomainDocDraft, FinalizeAcceptanceCommand, FinalizeAcceptanceMode,
    HubCommand, HubCommandEnvelope, ImplementFlowFailedEvent, ProjectSyncEvent, ProposalBody,
    ReconcileDirective, RepoBaselineFacts, RequirementBrief, SessionEndedEvent, SessionScope,
    SpecQueryAnsweredEvent, Stage2FailedEvent, Stage2GrillLedger, Stage2SubState, WorkerEvent,
    WorkerProjectDescriptor, WslMountWarningEvent,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, Semaphore};
use tokio::task::JoinHandle;

use crate::baseline_scanner::{BaselineHealthContext, BaselineScanError, BaselineScanner};
use crate::drivers::{AgentDriver, DriverError, ManagedAgentSession, PiDriver};
use crate::explore_compare_runner::{
    ExploreCompareRunner, Stage2IpcEndpoint, Stage2RoundKind, Stage2RunRequest,
};
use crate::hub_link::{HubLink, HubLinkConfig, HubLinkError, OutboundEventSink};
use crate::implement_flow_runner::{
    implement_flow_session_id, AgentSpawnDefaults, ImplementFlowError, ImplementFlowMode,
    ImplementFlowRunOutcome, ImplementFlowRunner, PreFlightOutcome,
};
use crate::local_ipc::{AcceptedStage2Artifact, LocalIpcConfig, LocalIpcError, RunningLocalIpc};
use crate::sandbox::{SandboxMode, SandboxProbeStatus};
use crate::sanitizer::{Sanitizer, SanitizerConfig};
use crate::spec_materializer::{self, SpecQueryRunner};
use crate::stage2_grill_runner::{stage2_grill_session_id, Stage2GrillRunner};
use crate::worktree_mgr::{WorktreeError, WorktreeManager, WslMountWarning};
use crate::{now_unix_millis, panel_home_dir, panel_home_dir_from};

/// The Hub base URL, e.g. `https://hub.example.com`.
pub const HUB_URL_ENV: &str = "PANEL_HUB_URL";
/// The Worker identity the Hub deduplicates `(worker_id, seq_id)` by.
pub const WORKER_ID_ENV: &str = "PANEL_WORKER_ID";
/// The Worker `Node Token` the Hub issued (stored only as a SHA-256 digest on the Hub).
pub const NODE_TOKEN_ENV: &str = "PANEL_NODE_TOKEN";
/// The bound repository the daemon scans, snapshots and merges (single-project fallback).
pub const REPO_ROOT_ENV: &str = "PANEL_REPO_ROOT";
/// The `project_id` this Worker's repository is bound to on the Hub (single-project fallback).
pub const PROJECT_ID_ENV: &str = "PANEL_PROJECT_ID";
/// The resolved absolute path of the `pi` executable the drivers spawn.
pub const PI_BINARY_ENV: &str = "PANEL_PI_BINARY";
/// Optional PEM file with the corporate root CA that terminates the enterprise TLS proxy.
pub const HUB_CA_CERT_ENV: &str = "PANEL_HUB_CA_CERT";
/// Optional loopback port for the IPC server; `0` (the default) picks an ephemeral one.
pub const IPC_PORT_ENV: &str = "PANEL_IPC_PORT";
/// Optional local branch a Stage 4 sign-off merges into (single-project fallback).
pub const TARGET_BRANCH_ENV: &str = "PANEL_TARGET_BRANCH";
/// Optional Stage 4 `global_acceptance_cmds` (JSON array, `;;`-delimited, newline-delimited, or
/// legacy comma-separated).
pub const ACCEPTANCE_CMDS_ENV: &str = "PANEL_ACCEPTANCE_CMDS";
/// Optional path to `worker.toml` / `worker.json` multi-project configuration file.
pub const WORKER_CONFIG_ENV: &str = "PANEL_WORKER_CONFIG";
/// Optional worktree storage root (`worktrees_dir` in `worker.toml`, default `~/.panel/worktrees`).
pub const WORKTREES_DIR_ENV: &str = "PANEL_WORKTREES_DIR";
/// Optional Stage 3 `/pi-matt-implement-flow` timeout in seconds (`0` or unset = unbounded).
pub const IMPLEMENT_FLOW_TIMEOUT_SECS_ENV: &str = "PANEL_IMPLEMENT_FLOW_TIMEOUT_SECS";
/// Optional global concurrency cap for Stage 2 / Stage 3 managed sessions (default `4`).
pub const MAX_CONCURRENT_SESSIONS_ENV: &str = "PANEL_MAX_CONCURRENT_SESSIONS";
/// Optional path to the L1 `pi-panel-bridge` extension entry point passed as `--extension <path>`.
pub const BRIDGE_EXTENSION_ENV: &str = "PANEL_BRIDGE_EXTENSION";
/// Optional Landlock sandbox mode (`auto`, `required`, `off`; default `auto`).
pub const SANDBOX_MODE_ENV: &str = "PANEL_SANDBOX_MODE";
/// Optional Stage 3 global acceptance self-repair retry limit (default `2`).
pub const MAX_ACCEPTANCE_FIX_ATTEMPTS_ENV: &str = "PANEL_MAX_ACCEPTANCE_FIX_ATTEMPTS";
/// Default Stage 3 global acceptance self-repair retry limit.
pub const DEFAULT_MAX_ACCEPTANCE_FIX_ATTEMPTS: u32 = 2;

/// Default global concurrency cap for Stage 2 / Stage 3 managed sessions (ADR-0011).
pub const DEFAULT_MAX_CONCURRENT_SESSIONS: usize = 4;

/// Default multi-project configuration file name inside `~/.panel`.
pub const WORKER_CONFIG_FILE: &str = "worker.toml";

/// Default relative path probed for the L1 bridge extension when `PANEL_BRIDGE_EXTENSION` is unset.
pub const DEFAULT_BRIDGE_EXTENSION_REL: &str = "packages/pi-panel-bridge/src/index.ts";

/// Process-wide mpsc depth for delivered Hub directives.
const COMMAND_CHANNEL_CAPACITY: usize = 64;

/// A live managed agent session shared between its executor and [`SessionRegistry`] so
/// `HubCommand::InjectFeedback` can deliver `RpcCommand::feedback` (`streamingBehavior: "steer"`)
/// directly into the running `pi` process.
pub type LiveSessionHandle = Arc<tokio::sync::Mutex<Box<dyn ManagedAgentSession>>>;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

fn default_target_branch() -> String {
    "main".to_string()
}

/// One locally bound project declared in `worker.toml` / `worker.json` or single-project env vars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// The Hub's project identifier.
    pub project_id: String,
    /// Human-facing display name synced to the Hub in `WorkerEvent::ProjectSync`.
    #[serde(default)]
    pub name: String,
    /// Local repository path on this workstation (never uploaded to the Hub).
    pub repo_root: PathBuf,
    /// Default local target branch for Stage 4 sign-off merges (default `"main"`).
    #[serde(default = "default_target_branch")]
    pub target_branch: String,
    /// Global Stage 4 acceptance commands run on `panel/<brief_id>/integration`.
    #[serde(default, alias = "global_acceptance_cmds")]
    pub acceptance_cmds: Vec<String>,
    /// Additional writable paths for this project's Landlock sandbox (unioned with top-level).
    #[serde(default)]
    pub sandbox_writable_paths: Vec<PathBuf>,
    /// Optional project-level override for Stage 3 global acceptance self-repair attempts.
    #[serde(default)]
    pub max_acceptance_fix_attempts: Option<u32>,
}

impl ProjectConfig {
    /// Construct a project config with default target branch `"main"` and no acceptance commands.
    pub fn new(
        project_id: impl Into<String>,
        name: impl Into<String>,
        repo_root: impl Into<PathBuf>,
    ) -> Self {
        let project_id = project_id.into();
        let name = name.into();
        let name = if name.trim().is_empty() {
            project_id.clone()
        } else {
            name
        };
        Self {
            project_id,
            name,
            repo_root: repo_root.into(),
            target_branch: default_target_branch(),
            acceptance_cmds: Vec::new(),
            sandbox_writable_paths: Vec::new(),
            max_acceptance_fix_attempts: None,
        }
    }

    /// Convert to the strictly sanitized wire descriptor (never carries `repo_root`).
    pub fn to_descriptor(&self) -> WorkerProjectDescriptor {
        WorkerProjectDescriptor {
            project_id: self.project_id.clone(),
            name: if self.name.trim().is_empty() {
                self.project_id.clone()
            } else {
                self.name.clone()
            },
            default_target_branch: if self.target_branch.trim().is_empty() {
                default_target_branch()
            } else {
                self.target_branch.clone()
            },
            is_anonymous: false,
        }
    }

    fn normalized(mut self, home_dir: &Path) -> Result<Self, String> {
        self.project_id = self.project_id.trim().to_string();
        if self.project_id.is_empty() {
            return Err("a [[projects]] entry is missing a non-empty `project_id`".to_string());
        }
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            self.name = self.project_id.clone();
        }
        let raw_repo = self.repo_root.to_string_lossy().trim().to_string();
        if raw_repo.is_empty() {
            return Err(format!(
                "project `{}` is missing a non-empty `repo_root`",
                self.project_id
            ));
        }
        self.repo_root = expand_tilde(&raw_repo, home_dir);
        self.target_branch = self.target_branch.trim().to_string();
        if self.target_branch.is_empty() {
            self.target_branch = default_target_branch();
        }
        self.acceptance_cmds = self
            .acceptance_cmds
            .into_iter()
            .map(|cmd| cmd.trim().to_string())
            .filter(|cmd| !cmd.is_empty())
            .collect();
        Ok(self)
    }
}

/// Optional `[sanitizer]` section in `worker.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizerTomlConfig {
    /// Whether L1/L2/L3 sanitization and path redaction are enabled (`false` by default).
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Parsed shape of `~/.panel/worker.toml` or `worker.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerConfigFile {
    /// Optional Hub base URL (overridden by `PANEL_HUB_URL`).
    #[serde(default, alias = "hub_url")]
    pub hub_base_url: Option<String>,
    /// Optional Worker id (overridden by `PANEL_WORKER_ID`).
    #[serde(default)]
    pub worker_id: Option<String>,
    /// Optional Node Token (overridden by `PANEL_NODE_TOKEN`).
    #[serde(default)]
    pub node_token: Option<String>,
    /// Optional `pi` executable path (overridden by `PANEL_PI_BINARY`).
    #[serde(default, alias = "pi_binary")]
    pub pi_binary_path: Option<PathBuf>,
    /// Optional corporate CA PEM path (overridden by `PANEL_HUB_CA_CERT`).
    #[serde(default, alias = "hub_ca_cert")]
    pub custom_ca_cert_path: Option<PathBuf>,
    /// Optional loopback IPC port (overridden by `PANEL_IPC_PORT`).
    #[serde(default)]
    pub ipc_port: Option<u16>,
    /// Optional L1 bridge extension path (overridden by `PANEL_BRIDGE_EXTENSION`).
    #[serde(default, alias = "bridge_extension")]
    pub bridge_extension_path: Option<PathBuf>,
    /// Optional global concurrent-session cap (overridden by `PANEL_MAX_CONCURRENT_SESSIONS`).
    #[serde(default)]
    pub max_concurrent_sessions: Option<usize>,
    /// Optional worktrees storage root (`alias = "worktree_dir"`, overridden by `PANEL_WORKTREES_DIR`).
    #[serde(default, alias = "worktree_dir")]
    pub worktrees_dir: Option<PathBuf>,
    /// Optional Stage 3 orchestrator timeout in seconds (`0` or unset = unbounded; overridden by
    /// `PANEL_IMPLEMENT_FLOW_TIMEOUT_SECS`).
    #[serde(default)]
    pub implement_flow_timeout_secs: Option<u64>,
    /// Optional Landlock sandbox mode (`auto`, `required`, `off`; overridden by `PANEL_SANDBOX_MODE`).
    #[serde(default)]
    pub sandbox_mode: Option<SandboxMode>,
    /// Additional writable paths for Landlock sandbox (`~/` expanded).
    #[serde(default)]
    pub sandbox_writable_paths: Vec<PathBuf>,
    /// Optional Stage 3 global acceptance self-repair retry limit (`PANEL_MAX_ACCEPTANCE_FIX_ATTEMPTS`).
    #[serde(default)]
    pub max_acceptance_fix_attempts: Option<u32>,
    /// Minimum turn duration in seconds before `Running -> Idle` emits an inbox notice (default `30`, `0` = all turns).
    #[serde(default)]
    pub idle_notify_min_turn_secs: Option<u64>,
    /// Single-tool elapsed duration in seconds before emitting `UnmanagedLongToolDetected` (default `3600`).
    #[serde(default)]
    pub long_tool_threshold_secs: Option<u64>,
    /// Global sanitizer toggle (`false` by default per `ADR-0020` D-S2-4).
    #[serde(default)]
    pub sanitizer_enabled: Option<bool>,
    /// Optional `[sanitizer]` table (`enabled = false` by default).
    #[serde(default)]
    pub sanitizer: Option<SanitizerTomlConfig>,
    /// Top-level gitignored entry names excluded from worktree symlink mounting (default `["target"]`).
    #[serde(default)]
    pub worktree_exclude_symlinks: Option<Vec<String>>,
    /// Bound projects served by this single Worker process.
    #[serde(default)]
    pub projects: Vec<ProjectConfig>,
}

/// Everything the daemon needs, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    /// The Hub base URL.
    pub hub_base_url: String,
    /// This Worker's identity.
    pub worker_id: String,
    /// This Worker's `Node Token`.
    pub node_token: String,
    /// Primary bound repository (mirrors `projects[0].repo_root` for backwards compatibility).
    pub repo_root: PathBuf,
    /// Primary bound project id (mirrors `projects[0].project_id` for backwards compatibility).
    pub project_id: String,
    /// The `pi` executable every managed session is spawned from.
    pub pi_binary_path: PathBuf,
    /// `~/.panel` — where the offline queue, the IPC token and the worktrees live.
    pub panel_dir: PathBuf,
    /// Optional corporate root CA PEM.
    pub custom_ca_cert_path: Option<PathBuf>,
    /// Loopback port for the IPC server; `0` means ephemeral.
    pub ipc_port: u16,
    /// Primary target branch (mirrors `projects[0].target_branch` for backwards compatibility).
    pub target_branch: String,
    /// Primary acceptance commands (mirrors `projects[0].acceptance_cmds`).
    pub global_acceptance_cmds: Vec<String>,
    /// All configured projects served by this Worker process.
    pub projects: Vec<ProjectConfig>,
    /// Global concurrency cap across Stage 2 and Stage 3 managed sessions.
    pub max_concurrent_sessions: usize,
    /// Optional resolved L1 bridge extension path passed as `--extension <path>` to `pi`.
    pub bridge_extension_path: Option<PathBuf>,
    /// Optional path to the config file (`worker.toml` / `.json`) reloaded on `SIGHUP`.
    pub worker_config_path: Option<PathBuf>,
    /// Optional configured worktrees root (`None` defaults to `<panel_dir>/worktrees`).
    pub worktrees_dir: Option<PathBuf>,
    /// Optional Stage 3 orchestrator turn timeout (`None` = unbounded `>24h`).
    pub implement_flow_timeout: Option<Duration>,
    /// Minimum turn duration (secs) before `Running -> Idle` emits an inbox notice.
    pub idle_notify_min_turn_secs: Option<u64>,
    /// Single-tool elapsed duration (secs) before emitting `UnmanagedLongToolDetected`.
    pub long_tool_threshold_secs: Option<u64>,
    /// Global sanitizer toggle (`false` by default).
    pub sanitizer_enabled: bool,
    /// Top-level gitignored entry names excluded from worktree symlink mounting.
    pub worktree_exclude_symlinks: Vec<String>,
    /// Unified Linux Landlock sandbox mode (`auto`, `required`, `off`).
    pub sandbox_mode: SandboxMode,
    /// Top-level extra writable paths for Landlock sandbox.
    pub sandbox_writable_paths: Vec<PathBuf>,
    /// Top-level Stage 3 global acceptance self-repair retry limit.
    pub max_acceptance_fix_attempts: u32,
}

/// Why the daemon could not be configured or started.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// A required environment variable is missing, empty, or invalid.
    #[error("`{variable}` must be valid: {why}")]
    Config {
        /// The variable that is missing or invalid.
        variable: &'static str,
        /// Why the daemon cannot proceed without it.
        why: &'static str,
    },
    /// The `worker.toml` / `worker.json` file could not be read or parsed.
    #[error("worker config file {path} is invalid: {detail}")]
    ConfigFile {
        /// The config file path that failed.
        path: PathBuf,
        /// Human-readable parse or validation failure.
        detail: String,
    },
    /// An explicit `PANEL_BRIDGE_EXTENSION` path does not exist.
    #[error("configured bridge extension {path} does not exist")]
    BridgeExtensionMissing {
        /// The configured path that could not be found.
        path: PathBuf,
    },
    /// A blocking worker task panicked or was cancelled unexpectedly.
    #[error("background {task} task failed to join: {source}")]
    TaskJoin {
        /// Which background task failed.
        task: &'static str,
        /// The underlying join error.
        #[source]
        source: tokio::task::JoinError,
    },
    /// The offline queue, the TLS client or the IPC server refused to start.
    #[error(transparent)]
    HubLink(#[from] HubLinkError),
    /// The loopback IPC server refused to bind or write its token.
    #[error(transparent)]
    Ipc(#[from] LocalIpcError),
    /// The worktree manager could not resolve `~/.panel` or the repository.
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
    /// The bound repository could not be scanned.
    #[error(transparent)]
    Baseline(#[from] BaselineScanError),
    /// A Stage 3/4 implement-flow step failed.
    #[error(transparent)]
    ImplementFlow(#[from] ImplementFlowError),
}

impl DaemonConfig {
    /// Read the configuration from the process environment (and `~/.panel/worker.toml` or
    /// `PANEL_WORKER_CONFIG` when present).
    pub fn from_env() -> Result<Self, DaemonError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// [`Self::from_env`] against an injected environment, so the parsing is testable.
    pub fn from_lookup<F>(lookup: F) -> Result<Self, DaemonError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let panel_dir = lookup("HOME")
            .and_then(|home| panel_home_dir_from(Some(OsString::from(home))))
            .or_else(panel_home_dir)
            .ok_or(DaemonError::Config {
                variable: "HOME",
                why: "the daemon keeps its offline event queue, its IPC token and its worktrees \
                      under ~/.panel, and refuses to fall back to the working directory",
            })?;
        Self::from_lookup_in(panel_dir, lookup)
    }

    /// [`Self::from_lookup`] against an explicit `~/.panel` directory, keeping tests hermetic.
    pub fn from_lookup_in<F>(panel_dir: PathBuf, lookup: F) -> Result<Self, DaemonError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let home_dir = resolve_home_dir_with(
            &panel_dir,
            lookup("HOME")
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from),
        );

        let explicit_config_path =
            optional(&lookup, WORKER_CONFIG_ENV).map(|raw| expand_tilde(&raw, &home_dir));
        let default_config_path = panel_dir.join(WORKER_CONFIG_FILE);
        let has_single_project_env = optional(&lookup, REPO_ROOT_ENV).is_some()
            || optional(&lookup, PROJECT_ID_ENV).is_some();

        let (worker_config_path, file_cfg) = match explicit_config_path {
            Some(path) => {
                let loaded = load_worker_config_file(&path, &home_dir)?;
                (Some(path), Some(loaded))
            }
            None if !has_single_project_env && default_config_path.is_file() => {
                let loaded = load_worker_config_file(&default_config_path, &home_dir)?;
                (Some(default_config_path), Some(loaded))
            }
            None => (None, None),
        };

        let projects = match file_cfg.as_ref().filter(|cfg| !cfg.projects.is_empty()) {
            Some(cfg) => cfg.projects.clone(),
            None => {
                let repo_root =
                    PathBuf::from(required(&lookup, REPO_ROOT_ENV, "the bound repository")?);
                let project_id = required(
                    &lookup,
                    PROJECT_ID_ENV,
                    "events are attributed to a project",
                )?;
                let target_branch =
                    optional(&lookup, TARGET_BRANCH_ENV).unwrap_or_else(default_target_branch);
                let acceptance_cmds = match optional(&lookup, ACCEPTANCE_CMDS_ENV) {
                    Some(raw) => parse_acceptance_cmds(&raw)?,
                    None => Vec::new(),
                };
                vec![ProjectConfig {
                    name: project_id.clone(),
                    project_id,
                    repo_root: expand_tilde(&repo_root.to_string_lossy(), &home_dir),
                    target_branch,
                    acceptance_cmds,
                    sandbox_writable_paths: Vec::new(),
                    max_acceptance_fix_attempts: None,
                }]
            }
        };

        let primary = projects[0].clone();

        let hub_base_url = optional(&lookup, HUB_URL_ENV)
            .or_else(|| {
                file_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.hub_base_url.clone())
                    .filter(|value| !value.trim().is_empty())
            })
            .ok_or(DaemonError::Config {
                variable: HUB_URL_ENV,
                why: "the Hub this Worker reports to",
            })?;

        let worker_id = optional(&lookup, WORKER_ID_ENV)
            .or_else(|| {
                file_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.worker_id.clone())
                    .filter(|value| !value.trim().is_empty())
            })
            .ok_or(DaemonError::Config {
                variable: WORKER_ID_ENV,
                why: "the Hub deduplicates by this id",
            })?;

        let node_token = optional(&lookup, NODE_TOKEN_ENV)
            .or_else(|| {
                file_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.node_token.clone())
                    .filter(|value| !value.trim().is_empty())
            })
            .ok_or(DaemonError::Config {
                variable: NODE_TOKEN_ENV,
                why: "every Worker route authenticates by it",
            })?;

        let pi_binary_path = optional(&lookup, PI_BINARY_ENV)
            .map(|raw| expand_tilde(&raw, &home_dir))
            .or_else(|| {
                file_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.pi_binary_path.clone())
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(|path| expand_tilde(&path.to_string_lossy(), &home_dir))
            })
            .ok_or(DaemonError::Config {
                variable: PI_BINARY_ENV,
                why: "every managed session spawns it, and there is deliberately no PATH default",
            })?;

        let custom_ca_cert_path = optional(&lookup, HUB_CA_CERT_ENV)
            .map(|raw| expand_tilde(&raw, &home_dir))
            .or_else(|| {
                file_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.custom_ca_cert_path.clone())
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(|path| expand_tilde(&path.to_string_lossy(), &home_dir))
            });

        let ipc_port = match optional(&lookup, IPC_PORT_ENV) {
            Some(raw) => raw.parse::<u16>().map_err(|_| DaemonError::Config {
                variable: IPC_PORT_ENV,
                why: "must be a valid TCP port number (0..=65535)",
            })?,
            None => file_cfg.as_ref().and_then(|cfg| cfg.ipc_port).unwrap_or(0),
        };

        let max_concurrent_sessions = match optional(&lookup, MAX_CONCURRENT_SESSIONS_ENV) {
            Some(raw) => {
                let parsed = raw.parse::<usize>().map_err(|_| DaemonError::Config {
                    variable: MAX_CONCURRENT_SESSIONS_ENV,
                    why: "must be a positive integer (>= 1)",
                })?;
                if parsed == 0 {
                    return Err(DaemonError::Config {
                        variable: MAX_CONCURRENT_SESSIONS_ENV,
                        why: "must be at least 1",
                    });
                }
                parsed
            }
            None => {
                let configured = file_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.max_concurrent_sessions)
                    .unwrap_or(DEFAULT_MAX_CONCURRENT_SESSIONS);
                if configured == 0 {
                    return Err(DaemonError::Config {
                        variable: MAX_CONCURRENT_SESSIONS_ENV,
                        why: "must be at least 1",
                    });
                }
                configured
            }
        };

        let explicit_bridge = optional(&lookup, BRIDGE_EXTENSION_ENV)
            .map(|raw| expand_tilde(&raw, &home_dir))
            .or_else(|| {
                file_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.bridge_extension_path.clone())
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(|path| expand_tilde(&path.to_string_lossy(), &home_dir))
            });
        let bridge_extension_path = resolve_bridge_extension(explicit_bridge)?;
        let worktrees_dir =
            resolve_worktrees_dir(&panel_dir, &home_dir, file_cfg.as_ref(), &lookup);
        let implement_flow_timeout = resolve_implement_flow_timeout(file_cfg.as_ref(), &lookup)?;

        let sanitizer_enabled = file_cfg
            .as_ref()
            .and_then(|cfg| {
                cfg.sanitizer_enabled
                    .or_else(|| cfg.sanitizer.as_ref().and_then(|s| s.enabled))
            })
            .unwrap_or(false);
        let worktree_exclude_symlinks = file_cfg
            .as_ref()
            .and_then(|cfg| cfg.worktree_exclude_symlinks.clone())
            .unwrap_or_else(|| vec!["target".to_string()]);

        let sandbox_mode = resolve_sandbox_mode(file_cfg.as_ref(), &lookup)?;
        let sandbox_writable_paths = file_cfg
            .as_ref()
            .map(|cfg| cfg.sandbox_writable_paths.clone())
            .unwrap_or_default();
        let max_acceptance_fix_attempts =
            resolve_max_acceptance_fix_attempts(file_cfg.as_ref(), &lookup)?;

        Ok(Self {
            hub_base_url,
            worker_id,
            node_token,
            repo_root: primary.repo_root.clone(),
            project_id: primary.project_id.clone(),
            pi_binary_path,
            panel_dir,
            custom_ca_cert_path,
            ipc_port,
            target_branch: primary.target_branch.clone(),
            global_acceptance_cmds: primary.acceptance_cmds.clone(),
            projects,
            max_concurrent_sessions,
            bridge_extension_path,
            worker_config_path,
            worktrees_dir: Some(worktrees_dir),
            implement_flow_timeout,
            idle_notify_min_turn_secs: file_cfg
                .as_ref()
                .and_then(|cfg| cfg.idle_notify_min_turn_secs),
            long_tool_threshold_secs: file_cfg
                .as_ref()
                .and_then(|cfg| cfg.long_tool_threshold_secs),
            sanitizer_enabled,
            worktree_exclude_symlinks,
            sandbox_mode,
            sandbox_writable_paths,
            max_acceptance_fix_attempts,
        })
    }

    /// All projects this daemon serves, falling back to the legacy single-project fields when
    /// `self.projects` was left empty by a struct-literal caller.
    pub fn effective_projects(&self) -> Vec<ProjectConfig> {
        if !self.projects.is_empty() {
            return self.projects.clone();
        }
        vec![ProjectConfig {
            project_id: self.project_id.clone(),
            name: self.project_id.clone(),
            repo_root: self.repo_root.clone(),
            target_branch: if self.target_branch.trim().is_empty() {
                default_target_branch()
            } else {
                self.target_branch.clone()
            },
            acceptance_cmds: self.global_acceptance_cmds.clone(),
            sandbox_writable_paths: Vec::new(),
            max_acceptance_fix_attempts: None,
        }]
    }

    /// The `~/.panel/worker-state.db` WAL queue path.
    pub fn state_db_path(&self) -> PathBuf {
        self.panel_dir.join("worker-state.db")
    }

    /// The `~/.panel/ipc.token` path.
    pub fn ipc_token_path(&self) -> PathBuf {
        self.panel_dir.join("ipc.token")
    }

    /// The durable state directory (`~/.panel/state`) for `stage4-offered` markers.
    pub fn state_dir(&self) -> PathBuf {
        self.panel_dir.join("state")
    }

    /// The configured worktrees root (`worktrees_dir` / `PANEL_WORKTREES_DIR`, default
    /// `~/.panel/worktrees`) every Stage 2 snapshot and Stage 3 worktree lives under.
    pub fn worktrees_dir(&self) -> PathBuf {
        self.worktrees_dir
            .clone()
            .unwrap_or_else(|| self.panel_dir.join("worktrees"))
    }

    /// The real home directory used for `<HOME>` normalization.
    ///
    /// Uses `HOME` when set and non-empty, falling back to `panel_dir.parent()` (which is `$HOME`
    /// for the standard `~/.panel` layout) rather than `repo_root.parent()`.
    pub fn home_dir(&self) -> PathBuf {
        resolve_home_dir(&self.panel_dir)
    }

    /// The `HubLinkConfig` this daemon runs with.
    pub fn hub_link_config(&self) -> HubLinkConfig {
        let mut config = HubLinkConfig::new(
            self.hub_base_url.clone(),
            self.worker_id.clone(),
            self.node_token.clone(),
            self.state_db_path(),
        );
        if let Some(ca) = &self.custom_ca_cert_path {
            config = config.with_custom_ca_cert(ca.clone());
        }
        config
    }

    /// The `LocalIpcConfig` this daemon serves on.
    pub fn ipc_config(&self) -> Option<LocalIpcConfig> {
        let sanitizer = self.sanitizer();
        let cfg = sanitizer.config();
        Some(
            LocalIpcConfig::new(
                self.ipc_token_path(),
                cfg.repo_root.clone(),
                cfg.home_dir.clone(),
            )
            .with_sanitizer(sanitizer)
            .with_bind_addr(std::net::SocketAddr::from((
                std::net::Ipv4Addr::LOCALHOST,
                self.ipc_port,
            )))
            .with_unmanaged_supervision(
                self.worker_id.clone(),
                self.home_dir(),
                self.effective_projects(),
                Some(self.worktrees_dir()),
                self.idle_notify_min_turn_secs
                    .unwrap_or(crate::DEFAULT_IDLE_NOTIFY_MIN_TURN_SECS),
                self.long_tool_threshold_secs
                    .unwrap_or(crate::DEFAULT_LONG_TOOL_THRESHOLD_SECS),
                Some(self.panel_dir.join("unmanaged-sessions.json")),
            ),
        )
    }

    /// The sanitizer for one project's `repo_root`: canonicalizes `repo_root` when it exists on
    /// disk, maps `worktrees_dir` -> `<WORKTREES_DIR>`, and uses the real `$HOME`.
    pub fn sanitizer_for_repo(&self, repo_root: &Path) -> Sanitizer {
        self.sanitizer_for_repo_with_worktrees(repo_root, self.worktrees_dir())
    }

    /// Like [`Self::sanitizer_for_repo`] with an explicit active `worktrees_dir` (e.g. post-SIGHUP).
    pub fn sanitizer_for_repo_with_worktrees(
        &self,
        repo_root: &Path,
        worktrees_dir: PathBuf,
    ) -> Sanitizer {
        let canonical_repo =
            std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let home_dir = self.home_dir();
        Sanitizer::new(
            SanitizerConfig::new(canonical_repo, home_dir)
                .with_worktrees_dir(worktrees_dir)
                .with_enabled(self.sanitizer_enabled),
        )
    }

    /// The sanitizer for the primary bound repository.
    pub fn sanitizer(&self) -> Sanitizer {
        self.sanitizer_for_repo(&self.repo_root)
    }

    /// The L1 extension paths forwarded to `SpawnConfig::extension_paths`.
    pub fn extension_paths(&self) -> Vec<PathBuf> {
        self.bridge_extension_path.iter().cloned().collect()
    }
}

/// Resolve the real home directory from `HOME` env or `panel_dir.parent()`.
fn resolve_home_dir(panel_dir: &Path) -> PathBuf {
    let env_home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    resolve_home_dir_with(panel_dir, env_home)
}

fn resolve_home_dir_with(panel_dir: &Path, env_home: Option<PathBuf>) -> PathBuf {
    env_home
        .or_else(|| panel_dir.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| panel_dir.to_path_buf())
}

fn expand_tilde(raw: &str, home_dir: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_dir.to_path_buf();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir.join(rest);
    }
    PathBuf::from(trimmed)
}

fn resolve_bridge_extension(explicit: Option<PathBuf>) -> Result<Option<PathBuf>, DaemonError> {
    if let Some(path) = explicit {
        if !path.exists() {
            return Err(DaemonError::BridgeExtensionMissing { path });
        }
        return Ok(Some(std::fs::canonicalize(&path).unwrap_or(path)));
    }
    Ok(probe_default_bridge_extension())
}

fn probe_default_bridge_extension() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let installed =
            PathBuf::from(home).join(".pi/agent/extensions/pi-panel-bridge/src/index.ts");
        if installed.exists() {
            return Some(std::fs::canonicalize(&installed).unwrap_or(installed));
        }
    }
    let relative = Path::new(DEFAULT_BRIDGE_EXTENSION_REL);
    if relative.exists() {
        return Some(std::fs::canonicalize(relative).unwrap_or_else(|_| relative.to_path_buf()));
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(5) {
            let candidate = ancestor.join(DEFAULT_BRIDGE_EXTENSION_REL);
            if candidate.exists() {
                return Some(std::fs::canonicalize(&candidate).unwrap_or(candidate));
            }
        }
    }
    None
}

fn resolve_worktrees_dir<F>(
    panel_dir: &Path,
    home_dir: &Path,
    file_cfg: Option<&WorkerConfigFile>,
    lookup: &F,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    optional(lookup, WORKTREES_DIR_ENV)
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| expand_tilde(&raw, home_dir))
        .or_else(|| {
            file_cfg
                .and_then(|cfg| cfg.worktrees_dir.as_ref())
                .filter(|path| !path.as_os_str().is_empty())
                .map(|path| expand_tilde(&path.to_string_lossy(), home_dir))
        })
        .unwrap_or_else(|| panel_dir.join("worktrees"))
}

fn resolve_implement_flow_timeout<F>(
    file_cfg: Option<&WorkerConfigFile>,
    lookup: &F,
) -> Result<Option<Duration>, DaemonError>
where
    F: Fn(&str) -> Option<String>,
{
    let secs = match optional(lookup, IMPLEMENT_FLOW_TIMEOUT_SECS_ENV) {
        Some(raw) => Some(raw.trim().parse::<u64>().map_err(|_| DaemonError::Config {
            variable: IMPLEMENT_FLOW_TIMEOUT_SECS_ENV,
            why: "must be a non-negative integer number of seconds (0 = unbounded)",
        })?),
        None => file_cfg.and_then(|cfg| cfg.implement_flow_timeout_secs),
    };
    Ok(secs.filter(|&n| n > 0).map(Duration::from_secs))
}

fn resolve_sandbox_mode<F>(
    file_cfg: Option<&WorkerConfigFile>,
    lookup: &F,
) -> Result<SandboxMode, DaemonError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(raw) = optional(lookup, SANDBOX_MODE_ENV) {
        return raw
            .parse::<SandboxMode>()
            .map_err(|why| DaemonError::Config {
                variable: SANDBOX_MODE_ENV,
                why: Box::leak(why.into_boxed_str()),
            });
    }
    Ok(file_cfg
        .and_then(|cfg| cfg.sandbox_mode)
        .unwrap_or(SandboxMode::Auto))
}

fn resolve_max_acceptance_fix_attempts<F>(
    file_cfg: Option<&WorkerConfigFile>,
    lookup: &F,
) -> Result<u32, DaemonError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(raw) = optional(lookup, MAX_ACCEPTANCE_FIX_ATTEMPTS_ENV) {
        return raw.trim().parse::<u32>().map_err(|_| DaemonError::Config {
            variable: MAX_ACCEPTANCE_FIX_ATTEMPTS_ENV,
            why: "must be a non-negative integer",
        });
    }
    Ok(file_cfg
        .and_then(|cfg| cfg.max_acceptance_fix_attempts)
        .unwrap_or(DEFAULT_MAX_ACCEPTANCE_FIX_ATTEMPTS))
}

/// Parse `PANEL_ACCEPTANCE_CMDS` as a JSON string array, `;;`/newline-delimited list, or legacy
/// comma-separated list.
pub fn parse_acceptance_cmds(raw: &str) -> Result<Vec<String>, DaemonError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        let parsed: Vec<String> =
            serde_json::from_str(trimmed).map_err(|_| DaemonError::Config {
                variable: ACCEPTANCE_CMDS_ENV,
                why: "JSON array syntax must be a valid JSON array of command strings",
            })?;
        return Ok(parsed
            .into_iter()
            .map(|cmd| cmd.trim().to_string())
            .filter(|cmd| !cmd.is_empty())
            .collect());
    }
    if trimmed.contains(";;") || trimmed.contains('\n') {
        return Ok(trimmed
            .lines()
            .flat_map(|line| line.split(";;"))
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
            .map(str::to_string)
            .collect());
    }
    Ok(trimmed
        .split(',')
        .map(str::trim)
        .filter(|cmd| !cmd.is_empty())
        .map(str::to_string)
        .collect())
}

/// One required environment value.
fn required<F>(lookup: &F, variable: &'static str, why: &'static str) -> Result<String, DaemonError>
where
    F: Fn(&str) -> Option<String>,
{
    match optional(lookup, variable) {
        Some(value) => Ok(value),
        None => Err(DaemonError::Config { variable, why }),
    }
}

/// One optional environment value, ignoring empty or whitespace-only values.
fn optional<F>(lookup: &F, variable: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(variable).and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

// ---------------------------------------------------------------------------
// Zero-external-dependency `worker.toml` / `.json` loader
// ---------------------------------------------------------------------------

/// Load and validate a `worker.toml` (via zero-dependency TOML parser) or `.json` (via
/// `serde_json`) configuration file.
pub fn load_worker_config_file(
    path: &Path,
    home_dir: &Path,
) -> Result<WorkerConfigFile, DaemonError> {
    let raw = std::fs::read_to_string(path).map_err(|source| DaemonError::ConfigFile {
        path: path.to_path_buf(),
        detail: format!("could not read file: {source}"),
    })?;
    let is_json = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        || raw
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with('{');

    let mut parsed = if is_json {
        serde_json::from_str::<WorkerConfigFile>(raw.trim_start_matches('\u{feff}')).map_err(
            |error| DaemonError::ConfigFile {
                path: path.to_path_buf(),
                detail: format!("JSON parse error: {error}"),
            },
        )?
    } else {
        parse_worker_config_toml(&raw).map_err(|detail| DaemonError::ConfigFile {
            path: path.to_path_buf(),
            detail,
        })?
    };

    if parsed.max_concurrent_sessions == Some(0) {
        return Err(DaemonError::ConfigFile {
            path: path.to_path_buf(),
            detail: "`max_concurrent_sessions` must be at least 1".to_string(),
        });
    }

    let mut seen_ids = HashSet::new();
    let mut normalized = Vec::with_capacity(parsed.projects.len());
    for project in parsed.projects {
        let project = project
            .normalized(home_dir)
            .map_err(|detail| DaemonError::ConfigFile {
                path: path.to_path_buf(),
                detail,
            })?;
        if !seen_ids.insert(project.project_id.clone()) {
            return Err(DaemonError::ConfigFile {
                path: path.to_path_buf(),
                detail: format!("duplicate project_id `{}` in config", project.project_id),
            });
        }
        normalized.push(project);
    }
    parsed.projects = normalized;
    Ok(parsed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TomlSection {
    Root,
    Project,
}

/// Parse `worker.toml` without external TOML crate dependencies.
///
/// Supports comments (`#`), blank lines, `[worker]`/`[daemon]` headers, `[[projects]]`
/// array-of-tables entries, quoted/escaped (`"..."`) and literal (`'...'`) strings, integers, and
/// single-line or multi-line string arrays.
pub fn parse_worker_config_toml(input: &str) -> Result<WorkerConfigFile, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut config = WorkerConfigFile::default();
    let mut section = TomlSection::Root;

    let lines: Vec<&str> = input.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let line_no = idx + 1;
        let line = strip_toml_comment(lines[idx]).trim();
        idx += 1;
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            let header = line[2..line.len() - 2].trim();
            if header == "projects" {
                config.projects.push(ProjectConfig {
                    project_id: String::new(),
                    name: String::new(),
                    repo_root: PathBuf::new(),
                    target_branch: default_target_branch(),
                    acceptance_cmds: Vec::new(),
                    sandbox_writable_paths: Vec::new(),
                    max_acceptance_fix_attempts: None,
                });
                section = TomlSection::Project;
                continue;
            }
            return Err(format!(
                "line {line_no}: unsupported array table `[[{header}]]`"
            ));
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim();
            if matches!(header, "worker" | "daemon") {
                section = TomlSection::Root;
                continue;
            }
            return Err(format!("line {line_no}: unsupported table `[{header}]`"));
        }

        let Some((raw_key, raw_value)) = line.split_once('=') else {
            return Err(format!("line {line_no}: expected `key = value`"));
        };
        let key = raw_key.trim();
        if key.is_empty() {
            return Err(format!("line {line_no}: empty key"));
        }
        let mut value_buf = raw_value.trim().to_string();
        if value_buf.starts_with('[') && !array_is_balanced(&value_buf) {
            while idx < lines.len() {
                let continuation = strip_toml_comment(lines[idx]).trim();
                idx += 1;
                if !continuation.is_empty() {
                    value_buf.push(' ');
                    value_buf.push_str(continuation);
                }
                if array_is_balanced(&value_buf) {
                    break;
                }
            }
            if !array_is_balanced(&value_buf) {
                return Err(format!("line {line_no}: unterminated array for `{key}`"));
            }
        }

        match section {
            TomlSection::Root => apply_root_key(&mut config, key, &value_buf, line_no)?,
            TomlSection::Project => {
                let project = config
                    .projects
                    .last_mut()
                    .ok_or_else(|| format!("line {line_no}: missing `[[projects]]` header"))?;
                apply_project_key(project, key, &value_buf, line_no)?;
            }
        }
    }

    Ok(config)
}

fn apply_root_key(
    config: &mut WorkerConfigFile,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "hub_base_url" | "hub_url" => {
            config.hub_base_url = Some(parse_toml_string(value, line_no)?);
        }
        "worker_id" => {
            config.worker_id = Some(parse_toml_string(value, line_no)?);
        }
        "node_token" => {
            config.node_token = Some(parse_toml_string(value, line_no)?);
        }
        "pi_binary_path" | "pi_binary" => {
            config.pi_binary_path = Some(PathBuf::from(parse_toml_string(value, line_no)?));
        }
        "custom_ca_cert_path" | "hub_ca_cert" => {
            config.custom_ca_cert_path = Some(PathBuf::from(parse_toml_string(value, line_no)?));
        }
        "bridge_extension_path" | "bridge_extension" => {
            config.bridge_extension_path = Some(PathBuf::from(parse_toml_string(value, line_no)?));
        }
        "ipc_port" => {
            let port = parse_toml_u64(value, line_no)?;
            let port = u16::try_from(port).map_err(|_| {
                format!("line {line_no}: `ipc_port` {port} out of range (0..=65535)")
            })?;
            config.ipc_port = Some(port);
        }
        "max_concurrent_sessions" => {
            let cap = parse_toml_u64(value, line_no)?;
            let cap = usize::try_from(cap)
                .map_err(|_| format!("line {line_no}: `max_concurrent_sessions` overflow"))?;
            config.max_concurrent_sessions = Some(cap);
        }
        "worktrees_dir" | "worktree_dir" => {
            config.worktrees_dir = Some(PathBuf::from(parse_toml_string(value, line_no)?));
        }
        "implement_flow_timeout_secs" => {
            config.implement_flow_timeout_secs = Some(parse_toml_u64(value, line_no)?);
        }
        "sandbox_mode" => {
            let raw = parse_toml_string(value, line_no)?;
            let mode = raw
                .parse::<SandboxMode>()
                .map_err(|err| format!("line {line_no}: {err}"))?;
            config.sandbox_mode = Some(mode);
        }
        "sandbox_writable_paths" => {
            config.sandbox_writable_paths = parse_toml_string_array(value, line_no)?
                .into_iter()
                .map(PathBuf::from)
                .collect();
        }
        "max_acceptance_fix_attempts" => {
            let v = parse_toml_u64(value, line_no)?;
            let v = u32::try_from(v)
                .map_err(|_| format!("line {line_no}: `max_acceptance_fix_attempts` overflow"))?;
            config.max_acceptance_fix_attempts = Some(v);
        }
        other => {
            return Err(format!("line {line_no}: unknown top-level key `{other}`"));
        }
    }
    Ok(())
}

fn apply_project_key(
    project: &mut ProjectConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "project_id" => project.project_id = parse_toml_string(value, line_no)?,
        "name" => project.name = parse_toml_string(value, line_no)?,
        "repo_root" => project.repo_root = PathBuf::from(parse_toml_string(value, line_no)?),
        "target_branch" => project.target_branch = parse_toml_string(value, line_no)?,
        "acceptance_cmds" | "global_acceptance_cmds" => {
            project.acceptance_cmds = parse_toml_string_array(value, line_no)?;
        }
        "sandbox_writable_paths" => {
            project.sandbox_writable_paths = parse_toml_string_array(value, line_no)?
                .into_iter()
                .map(PathBuf::from)
                .collect();
        }
        "max_acceptance_fix_attempts" => {
            let v = parse_toml_u64(value, line_no)?;
            let v = u32::try_from(v)
                .map_err(|_| format!("line {line_no}: `max_acceptance_fix_attempts` overflow"))?;
            project.max_acceptance_fix_attempts = Some(v);
        }
        other => {
            return Err(format!(
                "line {line_no}: unknown `[[projects]]` key `{other}`"
            ));
        }
    }
    Ok(())
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn array_is_balanced(text: &str) -> bool {
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => {}
        }
    }
    !in_double && !in_single && depth == 0
}

fn parse_toml_u64(raw: &str, line_no: usize) -> Result<u64, String> {
    let cleaned: String = raw.trim().chars().filter(|ch| *ch != '_').collect();
    cleaned
        .parse::<u64>()
        .map_err(|_| format!("line {line_no}: expected integer, got `{raw}`"))
}

fn parse_toml_string(raw: &str, line_no: usize) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return Ok(inner.to_string());
    }
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Err(format!(
            "line {line_no}: expected quoted string, got `{raw}`"
        ));
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => {
                return Err(format!(
                    "line {line_no}: unsupported escape sequence `\\{other}`"
                ));
            }
            None => return Err(format!("line {line_no}: trailing backslash in string")),
        }
    }
    Ok(out)
}

fn parse_toml_string_array(raw: &str, line_no: usize) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(format!(
            "line {line_no}: expected array `[...]`, got `{raw}`"
        ));
    };
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for ch in inner.chars() {
        if in_double {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_double = true;
                current.push(ch);
            }
            '\'' => {
                in_single = true;
                current.push(ch);
            }
            ',' => {
                let piece = current.trim();
                if !piece.is_empty() {
                    items.push(parse_toml_string(piece, line_no)?);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if in_double || in_single {
        return Err(format!("line {line_no}: unterminated string inside array"));
    }
    let tail = current.trim();
    if !tail.is_empty() {
        items.push(parse_toml_string(tail, line_no)?);
    }
    Ok(items)
}

// ---------------------------------------------------------------------------
// Session registry (task lifecycle + live steering handles)
// ---------------------------------------------------------------------------

struct SessionEntry {
    handle: Option<JoinHandle<()>>,
    live: Option<LiveSessionHandle>,
    ack_cmd_id: Option<String>,
}

impl std::fmt::Debug for SessionEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEntry")
            .field("has_handle", &self.handle.is_some())
            .field("has_live_session", &self.live.is_some())
            .finish()
    }
}

/// The in-flight managed sessions: owns both task abort handles (`AbortSession` / shutdown) and
/// live `ManagedAgentSession` handles (`InjectFeedback` live RPC steering).
///
/// Keyed by `PANEL_SESSION_ID`, which already uniquely identifies `(brief_id, round, kind)` for
/// Stage 2 (`stage2-<kind>-<brief_id>-r<round>`) and `(brief_id, ticket_id)` for Stage 3
/// (`stage3-<brief_id>-<ticket_id>`).
#[derive(Debug, Default)]
pub struct SessionRegistry {
    running: Mutex<HashMap<String, SessionEntry>>,
    cancelled: Mutex<HashSet<String>>,
}

impl SessionRegistry {
    /// Register the task serving `session_id`, replacing a stale entry.
    pub fn track(&self, session_id: impl Into<String>, handle: JoinHandle<()>) {
        let session_id = session_id.into();
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&session_id);
        let mut running = self.lock();
        let entry = running.entry(session_id).or_insert(SessionEntry {
            handle: None,
            live: None,
            ack_cmd_id: None,
        });
        if let Some(previous) = entry.handle.replace(handle) {
            previous.abort();
        }
        entry.ack_cmd_id = None;
    }

    /// Atomically register `handle` only if `session_id` does not already have a live task.
    ///
    /// Returns `true` when registered, or `false` when a live session is already running (leaving
    /// it untouched and aborting the redundant `handle`).
    pub fn try_track(&self, session_id: impl Into<String>, handle: JoinHandle<()>) -> bool {
        self.try_track_with_cmd(session_id, handle, None)
    }

    /// Atomically register `handle` and its originating `ack_cmd_id` if no live task serves `session_id`.
    pub fn try_track_with_cmd(
        &self,
        session_id: impl Into<String>,
        handle: JoinHandle<()>,
        ack_cmd_id: Option<String>,
    ) -> bool {
        let session_id = session_id.into();
        let mut running = self.lock();
        if running
            .get(&session_id)
            .and_then(|entry| entry.handle.as_ref())
            .is_some_and(|existing| !existing.is_finished())
        {
            handle.abort();
            return false;
        }
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&session_id);
        let entry = running.entry(session_id).or_insert(SessionEntry {
            handle: None,
            live: None,
            ack_cmd_id: None,
        });
        entry.handle = Some(handle);
        entry.ack_cmd_id = ack_cmd_id;
        true
    }

    /// Attach a live [`ManagedAgentSession`] handle for `session_id` so `InjectFeedback` can steer
    /// it via `RpcCommand::feedback` (`streamingBehavior: "steer"`).
    pub fn attach_live_session(&self, session_id: &str, session: LiveSessionHandle) {
        let mut running = self.lock();
        let entry = running
            .entry(session_id.to_string())
            .or_insert(SessionEntry {
                handle: None,
                live: None,
                ack_cmd_id: None,
            });
        entry.live = Some(session);
    }

    /// Detach the live [`ManagedAgentSession`] handle when its turn/run ends.
    pub fn detach_live_session(&self, session_id: &str) {
        let mut running = self.lock();
        if let Some(entry) = running.get_mut(session_id) {
            entry.live = None;
            if entry
                .handle
                .as_ref()
                .is_none_or(|handle| handle.is_finished())
            {
                running.remove(session_id);
            }
        }
    }

    /// Gracefully stop a live managed session handle and wait for its OS process to exit before
    /// returning (`ADR-0024`). Returns any session identity candidates queried before shutdown so
    /// the caller can also drain detached subagents belonging to that session.
    pub async fn stop_live_session_and_wait(
        &self,
        session_id: &str,
        grace: Duration,
    ) -> Option<Vec<String>> {
        let live = {
            let mut running = self.lock();
            if let Some(entry) = running.get_mut(session_id) {
                let live = entry.live.take();
                if entry
                    .handle
                    .as_ref()
                    .is_none_or(|handle| handle.is_finished())
                {
                    running.remove(session_id);
                }
                live
            } else {
                None
            }
        }?;

        let mut session = live.lock().await;
        let identities = session
            .session_identity()
            .await
            .ok()
            .flatten()
            .map(|id| id.candidates())
            .unwrap_or_default();
        let pid = session.process_id();
        let _ = tokio::time::timeout(grace, session.abort()).await;
        drop(session);
        if let Some(pid) = pid {
            let _ = tokio::task::spawn_blocking(move || {
                panel_process::terminate_pid_or_group_graceful(pid, Duration::from_secs(1))
            })
            .await;
        }
        Some(identities)
    }

    /// Deliver live steering feedback (`RpcCommand::feedback`, `streamingBehavior: "steer"`) to
    /// the running managed session `session_id`.
    ///
    /// Returns `Ok(true)` if delivered, `Ok(false)` if no live session is currently attached
    /// (already exited or unknown), or `Err(DriverError)` if writing to the child's stdin failed.
    pub async fn inject_feedback(
        &self,
        session_id: &str,
        message: &str,
    ) -> Result<bool, DriverError> {
        let live = {
            self.lock()
                .get(session_id)
                .and_then(|entry| entry.live.as_ref().map(Arc::clone))
        };
        let Some(live) = live else {
            return Ok(false);
        };
        let mut session = live.lock().await;
        session.inject_feedback(message).await?;
        Ok(true)
    }

    /// Deliver a fresh prompt (a new turn) to the live managed session `session_id`.
    ///
    /// Unlike [`Self::inject_feedback`] — which steers an in-flight run — this starts a new turn
    /// on an idle-but-alive orchestrator session (the `DecisionReply` in-place wake for a kept
    /// alive Stage 3 session). Returns `Ok(true)` if delivered, `Ok(false)` if no live session
    /// is currently attached (already exited or unknown), or `Err(DriverError)` if writing to
    /// the child's stdin failed.
    pub async fn send_prompt(&self, session_id: &str, message: &str) -> Result<bool, DriverError> {
        let live = {
            self.lock()
                .get(session_id)
                .and_then(|entry| entry.live.as_ref().map(Arc::clone))
        };
        let Some(live) = live else {
            return Ok(false);
        };
        let mut session = live.lock().await;
        session.send_prompt(message).await?;
        Ok(true)
    }

    /// Forget `session_id` once its task finished on its own.
    pub fn forget(&self, session_id: &str) {
        self.lock().remove(session_id);
    }

    /// Drop the finished task handle for `session_id` but keep a live session handle registered
    /// (the Stage 3 completion path keeps the session alive until sign-off drops it). If no live
    /// handle exists the whole entry is forgotten, matching [`Self::forget`].
    pub fn forget_task_keep_live(&self, session_id: &str) {
        let mut running = self.lock();
        if let Some(entry) = running.get_mut(session_id) {
            entry.handle = None;
            entry.ack_cmd_id = None;
            if entry.live.is_none() {
                running.remove(session_id);
            }
        }
    }

    /// Whether `session_id` was explicitly aborted or cancelled via [`Self::abort`]/[`Self::abort_with_cmd`].
    pub fn was_cancelled(&self, session_id: &str) -> bool {
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(session_id)
    }

    /// Abort the session the Hub asked to stop, returning `(handle, ack_cmd_id)` so callers can
    /// await task unwind and optionally retire its originating command.
    pub fn abort_with_cmd(
        &self,
        session_id: &str,
    ) -> Option<(Option<JoinHandle<()>>, Option<String>)> {
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_string());
        self.lock().remove(session_id).map(|entry| {
            if let Some(ref handle) = entry.handle {
                handle.abort();
            }
            (entry.handle, entry.ack_cmd_id)
        })
    }

    /// Abort the session the Hub asked to stop. Returns whether a live session was found.
    pub fn abort(&self, session_id: &str) -> bool {
        self.abort_with_cmd(session_id)
            .is_some_and(|(handle, _)| handle.is_some())
    }

    /// Abort every tracked session task and drop all live session handles.
    ///
    /// Returns the aborted `JoinHandle`s so clean daemon shutdown can await their unwinding.
    pub fn abort_all(&self) -> Vec<JoinHandle<()>> {
        let drained: Vec<SessionEntry> = self.lock().drain().map(|(_, entry)| entry).collect();
        let mut handles = Vec::new();
        for entry in drained {
            if let Some(handle) = entry.handle {
                handle.abort();
                handles.push(handle);
            }
        }
        handles
    }

    /// Whether a live task serves `session_id`.
    pub fn is_running(&self, session_id: &str) -> bool {
        self.lock()
            .get(session_id)
            .and_then(|entry| entry.handle.as_ref())
            .is_some_and(|handle| !handle.is_finished())
    }

    /// Whether a Stage 2 round `(brief_id, round, kind)` is currently in flight.
    pub fn is_stage2_running(
        &self,
        brief_id: &str,
        proposal_round: u32,
        kind: Stage2RoundKind,
    ) -> bool {
        let session_id = stage2_session_id(brief_id, proposal_round, kind);
        self.is_running(&session_id)
    }

    /// Every session id whose task is still live, in ascending order.
    pub fn running(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .lock()
            .iter()
            .filter(|(_, entry)| {
                entry
                    .handle
                    .as_ref()
                    .is_some_and(|handle| !handle.is_finished())
            })
            .map(|(session_id, _)| session_id.clone())
            .collect();
        ids.sort();
        ids
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionEntry>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// RAII guard that detaches a live session handle from [`SessionRegistry`] on drop.
pub struct LiveSessionGuard {
    registry: Arc<SessionRegistry>,
    session_id: String,
    armed: bool,
}

impl LiveSessionGuard {
    /// Create a guard that detaches `session_id` from `registry` when dropped.
    pub fn new(registry: Arc<SessionRegistry>, session_id: String) -> Self {
        Self {
            registry,
            session_id,
            armed: true,
        }
    }

    /// Consumes the guard **without** detaching the live session: the registry keeps ownership
    /// so the session survives the runner returning, and it is dropped only by sign-off
    /// (`FinalizeAcceptance`), cancel, or abort. Used by the Stage 3 completion path, which
    /// must keep the session alive for continued questioning (`ADR-0021`).
    pub fn retain_in_registry(mut self) {
        self.armed = false;
    }
}

impl Drop for LiveSessionGuard {
    fn drop(&mut self) {
        if self.armed {
            self.registry.detach_live_session(&self.session_id);
        }
    }
}

/// RAII guard held by every spawned Stage 2 / Stage 3 daemon task so both `SessionRegistry` and
/// `HubLink::untrack_session` are cleaned up on normal exit, error, panic, or task abort — and so
/// the Hub receives `WorkerEvent::SessionEnded` matching the start heartbeat.
struct SessionCleanupGuard {
    session_id: String,
    sessions: Arc<SessionRegistry>,
    link: Arc<HubLink>,
    heartbeat_emitted: bool,
    final_state: AgentRunState,
    /// Stage 3 completion keeps the live session handle registered after the runner task ends
    /// (session retention until sign-off); `false` forgets the whole entry as before.
    keep_live: bool,
}

impl SessionCleanupGuard {
    fn new(session_id: String, sessions: Arc<SessionRegistry>, link: Arc<HubLink>) -> Self {
        Self {
            session_id,
            sessions,
            link,
            heartbeat_emitted: false,
            final_state: AgentRunState::Aborted,
            keep_live: false,
        }
    }

    fn emit_running_heartbeat(&mut self) {
        self.heartbeat_emitted = true;
        let _ = self
            .link
            .enqueue(WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: self.session_id.clone(),
                managed: true,
                agent_kind: None,
                state: AgentRunState::Running,
                active_tool: None,
                tool_started_at_ms: None,
                cwd: None,
                session_label: None,
                reported_at_ms: now_unix_millis(),
            }));
    }
}

impl Drop for SessionCleanupGuard {
    fn drop(&mut self) {
        if self.keep_live {
            self.sessions.forget_task_keep_live(&self.session_id);
        } else {
            self.sessions.forget(&self.session_id);
        }
        self.link.untrack_session(&self.session_id);
        if self.heartbeat_emitted {
            let _ = self
                .link
                .enqueue(WorkerEvent::SessionEnded(SessionEndedEvent {
                    session_id: self.session_id.clone(),
                    managed: true,
                    final_state: self.final_state,
                }));
        }
    }
}

/// The deterministic session id for one Stage 2 round `(brief_id, round, kind)`.
pub fn stage2_session_id(brief_id: &str, proposal_round: u32, kind: Stage2RoundKind) -> String {
    format!("stage2-{}-{brief_id}-r{proposal_round}", kind.as_str())
}

// ---------------------------------------------------------------------------
// Weak IPC handle so Daemon owns RunningLocalIpc uniquely at shutdown
// ---------------------------------------------------------------------------

struct WeakStage2IpcEndpoint {
    base_url: String,
    token: String,
    ipc: Weak<RunningLocalIpc>,
}

impl WeakStage2IpcEndpoint {
    fn new(ipc: &Arc<RunningLocalIpc>) -> Self {
        Self {
            base_url: ipc.base_url(),
            token: ipc.token().to_string(),
            ipc: Arc::downgrade(ipc),
        }
    }
}

impl Stage2IpcEndpoint for WeakStage2IpcEndpoint {
    fn ipc_base_url(&self) -> String {
        self.base_url.clone()
    }

    fn ipc_token(&self) -> String {
        self.token.clone()
    }

    fn subscribe_accepted(&self) -> broadcast::Receiver<AcceptedStage2Artifact> {
        match self.ipc.upgrade() {
            Some(ipc) => ipc.subscribe(),
            None => broadcast::channel(1).1,
        }
    }

    fn register_session_sanitizer(&self, session_id: &str, sanitizer: Sanitizer) {
        if let Some(ipc) = self.ipc.upgrade() {
            ipc.register_session_sanitizer(session_id, sanitizer);
        }
    }

    fn unregister_session_sanitizer(&self, session_id: &str) {
        if let Some(ipc) = self.ipc.upgrade() {
            ipc.unregister_session_sanitizer(session_id);
        }
    }
}

// ---------------------------------------------------------------------------
// Per-project runtime registry
// ---------------------------------------------------------------------------

struct ProjectRuntime {
    config: ProjectConfig,
    canonical_repo_root: PathBuf,
    sanitizer: Sanitizer,
    worktrees: WorktreeManager,
    runner: Arc<ExploreCompareRunner>,
    stage2_grill: Arc<Stage2GrillRunner>,
    implement_flow: Arc<ImplementFlowRunner>,
    spec_query: SpecQueryRunner,
    baseline: BaselineScanner,
}

#[derive(Default)]
struct ProjectRegistry {
    order: Vec<String>,
    projects: HashMap<String, Arc<ProjectRuntime>>,
}

impl ProjectRegistry {
    fn get(&self, project_id: &str) -> Option<Arc<ProjectRuntime>> {
        self.projects.get(project_id).map(Arc::clone)
    }

    fn all_ordered(&self) -> Vec<Arc<ProjectRuntime>> {
        self.order
            .iter()
            .filter_map(|id| self.projects.get(id).map(Arc::clone))
            .collect()
    }

    fn descriptors(&self) -> Vec<WorkerProjectDescriptor> {
        self.all_ordered()
            .into_iter()
            .map(|project| project.config.to_descriptor())
            .collect()
    }

    fn clear(&mut self) {
        self.order.clear();
        self.projects.clear();
    }
}

/// Background restart reconcile (`ticket 03`): auto-complete every brief whose sealed Stage 3
/// ledger was found at boot with no live session. Emits `ImplementFlowCompleted` + the Stage 4
/// offer without respawning a session; a failure falls back to the `ADR-0017` recovery-card path
/// (`ImplementFlowFailed`) so the Commander can still intervene.
async fn complete_sealed_implement_runs(
    runs: Vec<(Arc<ProjectRuntime>, String)>,
    in_flight: Arc<Mutex<std::collections::BTreeSet<String>>>,
) {
    struct InFlightGuard {
        in_flight: Arc<Mutex<std::collections::BTreeSet<String>>>,
        brief_id: String,
    }
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            self.in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.brief_id);
        }
    }

    for (project, brief_id) in runs {
        let _guard = InFlightGuard {
            in_flight: Arc::clone(&in_flight),
            brief_id: brief_id.clone(),
        };
        let project_id = project.config.project_id.clone();
        let target_branch = project.config.target_branch.clone();
        let acceptance_cmds = project.config.acceptance_cmds.clone();
        match project
            .implement_flow
            .complete_sealed_run(&project_id, &brief_id, &target_branch, &acceptance_cmds)
            .await
        {
            Ok(Some(outcome)) if outcome.bundle.is_some() => {
                eprintln!(
                    "panel-worker: restart reconcile completed Stage 3 for `{brief_id}` at {} \
                     and offered Stage 4 acceptance",
                    outcome.head_commit_sha
                );
            }
            Ok(Some(outcome)) => {
                eprintln!(
                    "panel-worker: restart reconcile re-emitted Stage 3 completion for \
                     `{brief_id}` at {} (Stage 4 already offered)",
                    outcome.head_commit_sha
                );
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!(
                    "panel-worker: restart reconcile could not complete `{brief_id}`: {error}"
                );
                if let Ok(branch) = project.worktrees.integration_branch(&brief_id) {
                    project.implement_flow.emit_implement_flow_failed(
                        &project_id,
                        &brief_id,
                        &branch,
                        &format!("restart reconcile auto-completion failed: {error}"),
                    );
                }
            }
        }
    }
}

/// Convert a local [`WslMountWarning`] into a Hub-bound [`WorkerEvent::WslMountWarning`].
pub fn wsl_warning_event(warning: &WslMountWarning) -> WorkerEvent {
    WorkerEvent::WslMountWarning(WslMountWarningEvent {
        code: warning.code.to_string(),
        repo_path: warning.repo_path.display().to_string(),
        mount_root: warning.mount_root.display().to_string(),
        drive_letter: warning.drive_letter.to_string(),
        wsl_kernel: warning.wsl_kernel,
        message: warning.message.clone(),
        remediation: warning.remediation.clone(),
        detected_at_ms: now_unix_millis(),
    })
}

/// The assembled multi-project daemon.
pub struct Daemon {
    config: DaemonConfig,
    link: Arc<HubLink>,
    ipc: Arc<RunningLocalIpc>,
    driver: Arc<dyn AgentDriver>,
    projects: RwLock<ProjectRegistry>,
    active_worktrees_dir: RwLock<PathBuf>,
    active_implement_flow_timeout: RwLock<Option<Duration>>,
    active_sandbox_mode: RwLock<SandboxMode>,
    active_sandbox_writable_paths: RwLock<Vec<PathBuf>>,
    active_max_acceptance_fix_attempts: RwLock<u32>,
    brief_projects: Mutex<HashMap<String, String>>,
    briefs: Mutex<HashMap<String, RequirementBrief>>,
    sessions: Arc<SessionRegistry>,
    session_semaphore: Arc<Semaphore>,
    /// Briefs currently being auto-completed by `complete_sealed_implement_runs` so concurrent
    /// `apply_reconcile` orphan sweeps do not delete their transient `*-acceptance` worktrees.
    sealed_reconcile_in_flight: Arc<Mutex<std::collections::BTreeSet<String>>>,
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let project_ids: Vec<String> = self
            .projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .order
            .clone();
        f.debug_struct("Daemon")
            .field("hub_base_url", &self.config.hub_base_url)
            .field("worker_id", &self.config.worker_id)
            .field("projects", &project_ids)
            .field(
                "max_concurrent_sessions",
                &self.config.max_concurrent_sessions,
            )
            .field("ipc", &self.ipc.base_url())
            .field("running_sessions", &self.sessions.running())
            .finish_non_exhaustive()
    }
}

impl Daemon {
    /// Assemble the daemon from `config` using the production [`PiDriver`].
    pub async fn start(config: DaemonConfig) -> Result<Self, DaemonError> {
        Self::start_with_driver(config, Arc::new(PiDriver::new())).await
    }

    /// Assemble the daemon with an injected [`AgentDriver`], used by tests that script sessions
    /// without spawning an external `pi` binary.
    pub async fn start_with_driver(
        config: DaemonConfig,
        driver: Arc<dyn AgentDriver>,
    ) -> Result<Self, DaemonError> {
        if let Some(ref ext) = config.bridge_extension_path {
            if !ext.exists() {
                return Err(DaemonError::BridgeExtensionMissing { path: ext.clone() });
            }
        }
        let max_concurrent = config.max_concurrent_sessions.max(1);
        let link = Arc::new(HubLink::new(config.hub_link_config())?);

        // Start loopback IPC before assembling per-project executors so they all share its URL and
        // token. Executors hold only a `Weak<RunningLocalIpc>` so `Daemon::run` remains the sole
        // strong owner at shutdown and `ipc.shutdown().await` always executes.
        let ipc_config = config.ipc_config().ok_or(DaemonError::Config {
            variable: REPO_ROOT_ENV,
            why: "the IPC server requires a valid sanitizer and token path",
        })?;
        let ipc = Arc::new(
            crate::local_ipc::LocalIpcServer::start(
                ipc_config,
                Arc::clone(&link) as Arc<dyn OutboundEventSink>,
            )
            .await?,
        );

        let active_worktrees_dir = RwLock::new(config.worktrees_dir());
        let active_implement_flow_timeout = RwLock::new(config.implement_flow_timeout);
        let active_sandbox_mode = RwLock::new(config.sandbox_mode);
        let active_sandbox_writable_paths = RwLock::new(config.sandbox_writable_paths.clone());
        let active_max_acceptance_fix_attempts = RwLock::new(config.max_acceptance_fix_attempts);
        let sessions = Arc::new(SessionRegistry::default());
        let daemon = Self {
            config,
            link,
            ipc,
            driver,
            projects: RwLock::new(ProjectRegistry::default()),
            active_worktrees_dir,
            active_implement_flow_timeout,
            active_sandbox_mode,
            active_sandbox_writable_paths,
            active_max_acceptance_fix_attempts,
            brief_projects: Mutex::new(HashMap::new()),
            briefs: Mutex::new(HashMap::new()),
            sessions,
            session_semaphore: Arc::new(Semaphore::new(max_concurrent)),
            sealed_reconcile_in_flight: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
        };

        let initial_projects = daemon.config.effective_projects();
        daemon.install_projects(initial_projects);
        Ok(daemon)
    }

    fn current_worktrees_dir(&self) -> PathBuf {
        self.active_worktrees_dir
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn current_implement_flow_timeout(&self) -> Option<Duration> {
        *self
            .active_implement_flow_timeout
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn current_sandbox_mode(&self) -> SandboxMode {
        *self
            .active_sandbox_mode
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn current_sandbox_writable_paths(&self) -> Vec<PathBuf> {
        self.active_sandbox_writable_paths
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn current_max_acceptance_fix_attempts(&self) -> u32 {
        *self
            .active_max_acceptance_fix_attempts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn effective_project_writable_paths(&self, project: &ProjectConfig) -> Vec<PathBuf> {
        let mut combined = self.current_sandbox_writable_paths();
        for p in &project.sandbox_writable_paths {
            if !combined.contains(p) {
                combined.push(p.clone());
            }
        }
        combined
    }

    fn build_project_runtime(
        &self,
        project: ProjectConfig,
        worktrees_dir: &Path,
        implement_flow_timeout: Option<Duration>,
    ) -> Arc<ProjectRuntime> {
        let canonical_repo_root =
            std::fs::canonicalize(&project.repo_root).unwrap_or_else(|_| project.repo_root.clone());
        let sanitizer = self
            .config
            .sanitizer_for_repo_with_worktrees(&canonical_repo_root, worktrees_dir.to_path_buf());
        let temp_root = std::env::temp_dir();
        let env_home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let subagent_home_dir = match env_home {
            Some(home)
                if self.config.panel_dir.starts_with(&temp_root)
                    && !home.starts_with(&temp_root) =>
            {
                self.config.panel_dir.parent().map(Path::to_path_buf)
            }
            Some(home) => Some(home),
            None => self.config.panel_dir.parent().map(Path::to_path_buf),
        };
        let worktrees = WorktreeManager::with_worktrees_dir(&canonical_repo_root, worktrees_dir)
            .with_home_dir(subagent_home_dir)
            .with_exclude_symlinks(self.config.worktree_exclude_symlinks.clone());
        let extension_paths = self.config.extension_paths();
        let outbound: Arc<dyn OutboundEventSink> =
            Arc::clone(&self.link) as Arc<dyn OutboundEventSink>;
        let weak_ipc: Arc<dyn Stage2IpcEndpoint> = Arc::new(WeakStage2IpcEndpoint::new(&self.ipc));
        let sandbox_mode = self.current_sandbox_mode();
        let writable_paths = self.effective_project_writable_paths(&project);
        let max_acceptance_fix_attempts = project
            .max_acceptance_fix_attempts
            .unwrap_or_else(|| self.current_max_acceptance_fix_attempts());

        let runner = Arc::new(
            ExploreCompareRunner::new(
                worktrees.clone(),
                Arc::clone(&self.driver),
                weak_ipc,
                Arc::clone(&outbound),
                self.config.pi_binary_path.clone(),
            )
            .with_sanitizer(sanitizer.clone())
            .with_extension_paths(extension_paths.clone())
            .with_session_registry(Arc::clone(&self.sessions))
            .with_sandbox_mode(sandbox_mode)
            .with_sandbox_writable_paths(writable_paths.clone()),
        );

        let stage2_grill = Arc::new(
            Stage2GrillRunner::new(
                project.project_id.clone(),
                worktrees.clone(),
                Arc::clone(&self.driver),
                self.config.pi_binary_path.clone(),
                extension_paths.clone(),
                self.ipc.base_url(),
                self.ipc.token().to_string(),
                sanitizer.clone(),
                Arc::clone(&outbound),
            )
            .with_sandbox_mode(sandbox_mode)
            .with_sandbox_writable_paths(writable_paths.clone()),
        );

        let agent = AgentSpawnDefaults {
            ipc_url: self.ipc.base_url(),
            ipc_token: self.ipc.token().to_string(),
            pi_binary_path: self.config.pi_binary_path.clone(),
        };
        let implement_flow = Arc::new(
            ImplementFlowRunner::new(
                worktrees.clone(),
                Arc::clone(&self.driver),
                outbound,
                sanitizer.clone(),
                agent,
            )
            .with_state_dir(self.config.state_dir())
            .with_optional_agent_turn_timeout(implement_flow_timeout)
            .with_extension_paths(extension_paths)
            .with_session_registry(Arc::clone(&self.sessions))
            .with_local_ipc(Arc::clone(&self.ipc))
            .with_sandbox_mode(sandbox_mode)
            .with_sandbox_writable_paths(writable_paths.clone())
            .with_max_acceptance_fix_attempts(max_acceptance_fix_attempts),
        );
        let spec_query = SpecQueryRunner::new(&self.config.pi_binary_path).with_sandbox(
            sandbox_mode,
            writable_paths,
            project.project_id.clone(),
            worktrees_dir,
        );

        let baseline =
            BaselineScanner::new(project.project_id.clone()).with_home_dir(self.config.home_dir());

        Arc::new(ProjectRuntime {
            config: project,
            canonical_repo_root,
            sanitizer,
            worktrees,
            runner,
            stage2_grill,
            implement_flow,
            spec_query,
            baseline,
        })
    }

    fn install_projects(&self, configs: Vec<ProjectConfig>) -> Vec<Arc<ProjectRuntime>> {
        let worktrees_dir = self.current_worktrees_dir();
        let implement_flow_timeout = self.current_implement_flow_timeout();
        let mut newly_added = Vec::new();
        let mut registry = self
            .projects
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::mem::take(&mut registry.projects);
        registry.order.clear();

        for config in configs {
            let id = config.project_id.clone();
            let canonical = std::fs::canonicalize(&config.repo_root)
                .unwrap_or_else(|_| config.repo_root.clone());
            let runtime = match previous.get(&id) {
                // Keep existing runners (and in-flight session tear-down `WorktreeManager`s)
                // when `repo_root`, `worktrees_dir`, and Stage 3 timeout have not changed across
                // a `SIGHUP` reload; otherwise build a new runtime so new sessions pick up the
                // updated `worktrees_dir` while active sessions still finish on their old one.
                Some(existing)
                    if existing.canonical_repo_root == canonical
                        && existing.worktrees.worktrees_dir() == worktrees_dir
                        && existing.implement_flow.agent_turn_timeout()
                            == implement_flow_timeout =>
                {
                    Arc::new(ProjectRuntime {
                        config,
                        canonical_repo_root: existing.canonical_repo_root.clone(),
                        sanitizer: existing.sanitizer.clone(),
                        worktrees: existing.worktrees.clone(),
                        runner: Arc::clone(&existing.runner),
                        stage2_grill: Arc::clone(&existing.stage2_grill),
                        implement_flow: Arc::clone(&existing.implement_flow),
                        spec_query: existing.spec_query.clone(),
                        baseline: existing.baseline.clone(),
                    })
                }
                _ => {
                    let built =
                        self.build_project_runtime(config, &worktrees_dir, implement_flow_timeout);
                    newly_added.push(Arc::clone(&built));
                    built
                }
            };
            registry.order.push(id.clone());
            registry.projects.insert(id, runtime);
        }
        drop(registry);

        for project in &newly_added {
            self.check_and_emit_wsl_warning(project);
        }
        newly_added
    }

    fn check_and_emit_wsl_warning(&self, project: &ProjectRuntime) {
        if let Some(warning) = project.worktrees.report_wsl_warning() {
            eprintln!(
                "panel-worker: project `{}` path is on the WSL 9P mount {} ({})",
                project.config.project_id,
                warning.mount_root.display(),
                warning.remediation
            );
            self.emit_with_sanitizer(&project.sanitizer, wsl_warning_event(&warning));
        }
    }

    /// The configuration this daemon runs with.
    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    /// The loopback IPC server, for the daemon's own diagnostics.
    pub fn ipc(&self) -> &RunningLocalIpc {
        &self.ipc
    }

    /// The outbound link, for the daemon's own diagnostics.
    pub fn hub_link(&self) -> &HubLink {
        &self.link
    }

    /// The sessions this daemon is running right now.
    pub fn running_sessions(&self) -> Vec<String> {
        self.sessions.running()
    }

    /// The configured projects currently registered in this daemon, in config order.
    pub fn project_descriptors(&self) -> Vec<WorkerProjectDescriptor> {
        self.projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .descriptors()
    }

    /// Emit `WorkerEvent::ProjectSync` declaring all configured projects (strictly sanitized:
    /// `project_id`, `name`, `default_target_branch` — never `repo_root`).
    pub fn emit_project_sync(&self) -> Vec<WorkerProjectDescriptor> {
        let projects = self.project_descriptors();
        let event = WorkerEvent::ProjectSync(ProjectSyncEvent {
            projects: projects.clone(),
        });
        self.emit_with_sanitizer(&self.config.sanitizer(), event);
        projects
    }

    /// Reload projects, `worktrees_dir`, and `implement_flow_timeout_secs` from `worker.toml` /
    /// `.json` (invoked on `SIGHUP`), emit `WorkerEvent::ProjectSync`, and re-scan baselines.
    /// Changed `worktrees_dir` applies only to newly constructed runtimes / sessions while active
    /// sessions finish and tear down on their existing `WorktreeManager`.
    pub async fn reload_projects(&self) -> Result<Vec<WorkerProjectDescriptor>, DaemonError> {
        if let Some(path) = &self.config.worker_config_path {
            let home_dir = self.config.home_dir();
            let loaded = load_worker_config_file(path, &home_dir)?;
            let lookup = |name: &str| std::env::var(name).ok();
            let next_worktrees_dir =
                resolve_worktrees_dir(&self.config.panel_dir, &home_dir, Some(&loaded), &lookup);
            let next_timeout = resolve_implement_flow_timeout(Some(&loaded), &lookup)?;
            let next_sandbox_mode = resolve_sandbox_mode(Some(&loaded), &lookup)?;
            let next_max_attempts = resolve_max_acceptance_fix_attempts(Some(&loaded), &lookup)?;

            *self
                .active_worktrees_dir
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = next_worktrees_dir;
            *self
                .active_implement_flow_timeout
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = next_timeout;
            *self
                .active_sandbox_mode
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = next_sandbox_mode;
            *self
                .active_sandbox_writable_paths
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                loaded.sandbox_writable_paths.clone();
            *self
                .active_max_acceptance_fix_attempts
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = next_max_attempts;

            let next_projects = if !loaded.projects.is_empty() {
                loaded.projects
            } else {
                self.projects
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .all_ordered()
                    .into_iter()
                    .map(|p| p.config.clone())
                    .collect()
            };
            self.install_projects(next_projects);
        }
        let descriptors = self.emit_project_sync();
        self.report_all_baselines().await;
        Ok(descriptors)
    }

    /// Scan the primary bound repository and queue the sanitized facts for the Hub.
    pub async fn report_baseline(&self) -> Result<RepoBaselineFacts, DaemonError> {
        let project = self.primary_project().ok_or(DaemonError::Config {
            variable: PROJECT_ID_ENV,
            why: "no project is configured in this daemon",
        })?;
        self.report_baseline_for_runtime(&project).await
    }

    /// Scan a specific configured project by `project_id` and queue `BaselineScanned`.
    pub async fn report_baseline_for(
        &self,
        project_id: &str,
    ) -> Result<Option<RepoBaselineFacts>, DaemonError> {
        let Some(project) = self.project_runtime(project_id) else {
            return Ok(None);
        };
        Ok(Some(self.report_baseline_for_runtime(&project).await?))
    }

    /// Scan baselines for every configured project, logging per-project failures cleanly without
    /// aborting the remaining projects.
    pub async fn report_all_baselines(&self) {
        let projects = self
            .projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .all_ordered();
        for project in projects {
            if let Err(error) = self.report_baseline_for_runtime(&project).await {
                eprintln!(
                    "panel-worker: baseline scan for project `{}` failed: {error}",
                    project.config.project_id
                );
            }
        }
    }

    async fn report_baseline_for_runtime(
        &self,
        project: &ProjectRuntime,
    ) -> Result<RepoBaselineFacts, DaemonError> {
        let scanner = project.baseline.clone();
        let repo_root = project.canonical_repo_root.clone();
        let target_branch = project.config.target_branch.clone();
        let health_ctx = BaselineHealthContext {
            acceptance_cmds: project.config.acceptance_cmds.clone(),
            sandbox_mode: self.current_sandbox_mode(),
            sandbox_probe: Some(SandboxProbeStatus::probe()),
            pi_binary_path: Some(self.config.pi_binary_path.clone()),
            worktrees_dir: Some(self.current_worktrees_dir()),
        };
        let facts = tokio::task::spawn_blocking(move || {
            scanner.scan_branch_with_health(&repo_root, Some(target_branch.as_str()), &health_ctx)
        })
        .await
        .map_err(|source| DaemonError::TaskJoin {
            task: "baseline scan",
            source,
        })??;
        self.emit_with_sanitizer(
            &project.sanitizer,
            WorkerEvent::BaselineScanned(panel_protocol::BaselineScannedEvent {
                facts: facts.clone(),
            }),
        );
        Ok(facts)
    }

    fn primary_project(&self) -> Option<Arc<ProjectRuntime>> {
        let registry = self
            .projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .order
            .first()
            .and_then(|id| registry.projects.get(id).map(Arc::clone))
    }

    fn project_runtime(&self, project_id: &str) -> Option<Arc<ProjectRuntime>> {
        self.projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(project_id)
    }

    fn remember_brief_project(&self, brief_id: &str, project_id: &str) {
        self.brief_projects
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(brief_id.to_string(), project_id.to_string());
    }

    fn remember_brief(&self, brief: &RequirementBrief) {
        self.remember_brief_project(&brief.brief_id, &brief.project_id);
        self.briefs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(brief.brief_id.clone(), brief.clone());
    }

    fn brief_snapshot(&self, brief_id: &str) -> Option<RequirementBrief> {
        self.briefs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(brief_id)
            .cloned()
    }

    /// Resolve which configured project owns `brief_id`.
    async fn resolve_project_for_brief(&self, brief_id: &str) -> Option<Arc<ProjectRuntime>> {
        if let Some(project_id) = self
            .brief_projects
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(brief_id)
            .cloned()
        {
            if let Some(project) = self.project_runtime(&project_id) {
                return Some(project);
            }
        }

        let projects = self
            .projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .all_ordered();
        if projects.is_empty() {
            return None;
        }
        if projects.len() == 1 {
            let only = Arc::clone(&projects[0]);
            self.remember_brief_project(brief_id, &only.config.project_id);
            return Some(only);
        }

        for project in &projects {
            if project
                .canonical_repo_root
                .join(".scratch")
                .join(brief_id)
                .is_dir()
                || project
                    .canonical_repo_root
                    .join(".pi")
                    .join("matt-implement")
                    .join(brief_id)
                    .is_dir()
            {
                self.remember_brief_project(brief_id, &project.config.project_id);
                return Some(Arc::clone(project));
            }
        }

        let branch_ref = format!("refs/heads/panel/{brief_id}/integration");
        for project in &projects {
            if repo_has_ref(&project.canonical_repo_root, &branch_ref).await {
                self.remember_brief_project(brief_id, &project.config.project_id);
                return Some(Arc::clone(project));
            }
        }

        None
    }

    async fn stop_session(&self, session_id: &str, ack_command: bool) -> bool {
        let _ = self.ipc.cancel_session_asks(session_id);
        self.link.untrack_session(session_id);
        if session_id.starts_with("stage2-grill-") {
            let runtimes = self
                .projects
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .all_ordered();
            for project in runtimes {
                let _ = project.stage2_grill.abort_session(session_id).await;
            }
        }
        match self.sessions.abort_with_cmd(session_id) {
            Some((handle, ack_cmd_id)) => {
                if let Some(handle) = handle {
                    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
                }
                if ack_command {
                    if let Some(id) = ack_cmd_id {
                        self.link.ack_command(id);
                    }
                }
                true
            }
            None => false,
        }
    }

    /// Apply a [`ReconcileDirective`] delivered by [`HubLink::run`] upon reconnect: abort any
    /// sessions the Hub declared orphaned, sweep unretained managed worktrees per
    /// `retained_briefs_by_project` (`ADR-0024`), and dispatch every re-enqueued command.
    pub async fn apply_reconcile(&self, directive: ReconcileDirective) {
        for session_id in directive.abort_session_ids {
            if self.stop_session(&session_id, true).await {
                eprintln!(
                    "panel-worker: aborted orphaned session `{session_id}` per Hub reconcile"
                );
            }
        }
        if !directive.retained_briefs_by_project.is_empty() {
            let mut active_briefs: std::collections::BTreeSet<String> = self
                .link
                .active_sessions()
                .into_iter()
                .filter_map(|s| s.brief_id)
                .collect();
            active_briefs.extend(
                self.sealed_reconcile_in_flight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .cloned(),
            );
            for (project_id, retained_list) in &directive.retained_briefs_by_project {
                let Some(project) = self.project_runtime(project_id) else {
                    continue;
                };
                let retained: std::collections::BTreeSet<String> =
                    retained_list.iter().cloned().collect();
                let outcome = project
                    .worktrees
                    .reconcile_sweep_orphans(project_id, &retained, &active_briefs)
                    .await;
                if !outcome.is_clean() {
                    self.emit_worktree_cleanup_failed(&project, None, &outcome);
                }
            }
        }
        for envelope in directive.reenqueue_commands {
            self.dispatch(envelope).await;
        }
    }

    fn emit_worktree_cleanup_failed(
        &self,
        project: &ProjectRuntime,
        brief_id: Option<&str>,
        outcome: &crate::worktree_mgr::WorktreeCleanupOutcome,
    ) {
        let failed_paths: Vec<String> = outcome
            .failed_paths
            .iter()
            .map(|(p, _)| p.display().to_string())
            .collect();
        let failed_branches: Vec<String> = outcome
            .failed_branches
            .iter()
            .map(|(b, _)| b.clone())
            .collect();
        self.emit_with_sanitizer(
            &project.sanitizer,
            WorkerEvent::WorktreeCleanupFailed(panel_protocol::WorktreeCleanupFailedEvent {
                project_id: project.config.project_id.clone(),
                brief_id: brief_id.map(str::to_string),
                failed_paths,
                failed_branches,
                reason: outcome.summary_reason(),
            }),
        );
    }

    /// Apply one directive from the Hub, acknowledging `cmd_id` only after its synchronous work
    /// or spawned background session completes (or parks into an explicit card).
    pub async fn dispatch(&self, envelope: HubCommandEnvelope) {
        self.execute_command(envelope.command, Some(envelope.cmd_id))
            .await;
    }

    /// Apply one directive without acknowledging it.
    pub async fn execute(&self, command: HubCommand) {
        self.execute_command(command, None).await;
    }

    async fn execute_command(&self, command: HubCommand, ack_cmd_id: Option<String>) {
        let ack_sync = |daemon: &Self, cmd_id: Option<String>| {
            if let Some(id) = cmd_id {
                daemon.link.ack_command(id);
            }
        };

        match command {
            HubCommand::ScanBaseline(command) => {
                if let Some(project) = self.project_runtime(&command.project_id) {
                    if let Err(error) = self.report_baseline_for_runtime(&project).await {
                        eprintln!(
                            "panel-worker: baseline scan for `{}` failed: {error}",
                            command.project_id
                        );
                    }
                } else {
                    eprintln!(
                        "panel-worker: ignoring ScanBaseline for unconfigured project `{}`",
                        command.project_id
                    );
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::DispatchExplore(command) => {
                let project_id = command.brief.project_id.clone();
                let Some(project) = self.project_runtime(&project_id) else {
                    eprintln!(
                        "panel-worker: rejecting DispatchExplore for unconfigured project `{project_id}`"
                    );
                    self.emit_with_sanitizer(
                        &self.config.sanitizer(),
                        WorkerEvent::Stage2Failed(Stage2FailedEvent {
                            brief_id: command.brief.brief_id,
                            proposal_round: command.proposal_round,
                            substate: Stage2SubState::WorkerExploring,
                            error: format!(
                                "project `{project_id}` is not configured on worker `{}`",
                                self.config.worker_id
                            ),
                        }),
                    );
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                self.remember_brief(&command.brief);
                let head_commit_sha = resolve_branch_commit_sha(
                    &project.canonical_repo_root,
                    &project.config.target_branch,
                )
                .await
                .unwrap_or(command.head_commit_sha);
                let prompt = stage2_explore_prompt(
                    &command.brief,
                    command.proposal_round,
                    &head_commit_sha,
                    command.grill_round,
                    command.grill_ledger.as_ref(),
                );
                let request = Stage2RunRequest::explore(
                    project_id,
                    command.brief.brief_id,
                    command.proposal_round,
                    head_commit_sha,
                    prompt,
                );
                self.spawn_stage2(project, request, ack_cmd_id).await;
            }
            HubCommand::DispatchCompare(command) => {
                let project_id = command.brief.project_id.clone();
                let Some(project) = self.project_runtime(&project_id) else {
                    eprintln!(
                        "panel-worker: rejecting DispatchCompare for unconfigured project `{project_id}`"
                    );
                    self.emit_with_sanitizer(
                        &self.config.sanitizer(),
                        WorkerEvent::Stage2Failed(Stage2FailedEvent {
                            brief_id: command.brief.brief_id,
                            proposal_round: command.proposal_round,
                            substate: Stage2SubState::WorkerComparing,
                            error: format!(
                                "project `{project_id}` is not configured on worker `{}`",
                                self.config.worker_id
                            ),
                        }),
                    );
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                self.remember_brief(&command.brief);
                let prompt = stage2_compare_prompt(
                    &command.brief,
                    command.proposal_round,
                    &command.head_commit_sha,
                    &command.worker_proposal,
                    command.mcp_proposal.as_ref(),
                    command.grill_ledger.as_ref(),
                    command.domain_doc_draft.as_ref(),
                );
                let request = Stage2RunRequest::compare(
                    project_id,
                    command.brief.brief_id,
                    command.proposal_round,
                    command.head_commit_sha,
                    prompt,
                )
                .with_domain_doc_draft(command.domain_doc_draft);
                self.spawn_stage2(project, request, ack_cmd_id).await;
            }
            HubCommand::RunSpecQuery(command) => {
                let Some(project) = self.project_runtime(&command.project_id) else {
                    eprintln!(
                        "panel-worker: ignoring RunSpecQuery for unconfigured project `{}`",
                        command.project_id
                    );
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                self.remember_brief_project(&command.request.brief_id, &command.project_id);
                let result = match project
                    .spec_query
                    .run_query(
                        project.worktrees.repo_root(),
                        &project.sanitizer,
                        &command.query_id,
                        &command.request,
                    )
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        eprintln!(
                            "panel-worker: SpecQuery `{}` for brief `{}` failed: {error}",
                            command.query_id, command.request.brief_id
                        );
                        SpecQueryRunner::error_result(
                            &project.sanitizer,
                            &command.query_id,
                            &command.request,
                            &error.to_string(),
                        )
                    }
                };
                self.emit_with_sanitizer(
                    &project.sanitizer,
                    WorkerEvent::SpecQueryAnswered(SpecQueryAnsweredEvent {
                        project_id: command.project_id,
                        result,
                    }),
                );
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::PrepareImplementFlowBranch(command) => {
                let Some(project) = self.project_runtime(&command.project_id) else {
                    eprintln!(
                        "panel-worker: ignoring PrepareImplementFlowBranch for unconfigured project `{}`",
                        command.project_id
                    );
                    let mut failed = ImplementFlowFailedEvent {
                        project_id: command.project_id,
                        brief_id: command.brief_id,
                        integration_branch: command.integration_branch,
                        error: format!(
                            "project is not configured on worker `{}`",
                            self.config.worker_id
                        ),
                    };
                    let sanitizer = self.config.sanitizer();
                    if sanitizer.scrub_and_validate(&mut failed).is_ok() {
                        let _ = self.link.enqueue(WorkerEvent::ImplementFlowFailed(failed));
                    }
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                self.remember_brief_project(&command.brief_id, &command.project_id);
                match project.implement_flow.prepare_branch(&command).await {
                    Ok(PreFlightOutcome::DirtyTreePaused(_)) => {
                        ack_sync(self, ack_cmd_id);
                    }
                    Ok(PreFlightOutcome::ReadyToRun {
                        integration_branch, ..
                    }) => {
                        let spec_path = format!(".scratch/{}/spec.md", command.brief_id);
                        self.spawn_implement_flow(
                            project,
                            command.brief_id,
                            spec_path,
                            integration_branch,
                            command.target_branch,
                            ImplementFlowMode::Initial,
                            ack_cmd_id,
                        )
                        .await;
                    }
                    Err(error) => {
                        eprintln!(
                            "panel-worker: PrepareImplementFlowBranch for `{}` failed: {error}",
                            command.brief_id
                        );
                        project.implement_flow.emit_implement_flow_failed(
                            &command.project_id,
                            &command.brief_id,
                            &command.integration_branch,
                            &error.to_string(),
                        );
                        ack_sync(self, ack_cmd_id);
                    }
                }
            }
            HubCommand::DispatchImplementFlow(command) => {
                // Attempt in-place wakeup before launching Cold Resume so live parked sessions
                // are resumed directly without spawning a competing second process (`ADR-0017`).
                if let Some(ref resolution) = command.resume {
                    if self.ipc.resolve_human_ask(resolution.clone()) {
                        ack_sync(self, ack_cmd_id);
                        return;
                    }
                }
                let Some(project) = self.resolve_project_for_brief(&command.brief_id).await else {
                    eprintln!(
                        "panel-worker: ignoring DispatchImplementFlow for brief `{}` (no matching project)",
                        command.brief_id
                    );
                    let mut failed = ImplementFlowFailedEvent {
                        project_id: String::new(),
                        brief_id: command.brief_id,
                        integration_branch: command.integration_branch,
                        error: format!(
                            "no configured project owns brief on worker `{}`",
                            self.config.worker_id
                        ),
                    };
                    let sanitizer = self.config.sanitizer();
                    if sanitizer.scrub_and_validate(&mut failed).is_ok() {
                        let _ = self.link.enqueue(WorkerEvent::ImplementFlowFailed(failed));
                    }
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                let mode = match command.resume {
                    Some(resolution) => ImplementFlowMode::ColdResume(Box::new(resolution)),
                    None => ImplementFlowMode::Initial,
                };
                self.spawn_implement_flow(
                    project,
                    command.brief_id,
                    command.spec_path,
                    command.integration_branch,
                    command.target_branch,
                    mode,
                    ack_cmd_id,
                )
                .await;
            }
            HubCommand::ReworkStage4(command) => {
                let Some(project) = self.project_runtime(&command.project_id) else {
                    eprintln!(
                        "panel-worker: ignoring ReworkStage4 for unconfigured project `{}`",
                        command.project_id
                    );
                    let mut failed = ImplementFlowFailedEvent {
                        project_id: command.project_id,
                        brief_id: command.brief_id,
                        integration_branch: command.integration_branch,
                        error: format!(
                            "project is not configured on worker `{}`",
                            self.config.worker_id
                        ),
                    };
                    let sanitizer = self.config.sanitizer();
                    if sanitizer.scrub_and_validate(&mut failed).is_ok() {
                        let _ = self.link.enqueue(WorkerEvent::ImplementFlowFailed(failed));
                    }
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                self.remember_brief_project(&command.brief_id, &command.project_id);
                self.spawn_implement_flow(
                    project,
                    command.brief_id,
                    command.spec_path,
                    command.integration_branch,
                    command.target_branch,
                    ImplementFlowMode::Stage4Rework {
                        feedback: command.feedback,
                    },
                    ack_cmd_id,
                )
                .await;
            }
            HubCommand::ReconcileIntegration(command) => {
                // Ticket 02 re-sign-off: merge the current target into the integration branch,
                // re-run acceptance, and re-offer the bundle when the head changed. Like
                // `FinalizeAcceptance`, this runs inline: the Worker long poll blocks until the
                // merge and the acceptance commands finish.
                let Some(project) = self.project_runtime(&command.project_id) else {
                    eprintln!(
                        "panel-worker: ignoring ReconcileIntegration for unconfigured project `{}`",
                        command.project_id
                    );
                    let mut failed = ImplementFlowFailedEvent {
                        project_id: command.project_id.clone(),
                        brief_id: command.brief_id.clone(),
                        integration_branch: command.integration_branch.clone(),
                        error: format!(
                            "project is not configured on worker `{}`",
                            self.config.worker_id
                        ),
                    };
                    let sanitizer = self.config.sanitizer();
                    if sanitizer.scrub_and_validate(&mut failed).is_ok() {
                        let _ = self.link.enqueue(WorkerEvent::ImplementFlowFailed(failed));
                    }
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                self.remember_brief_project(&command.brief_id, &command.project_id);
                // Ticket 03: the Hub does not carry the acceptance commands on the directive;
                // when they are absent the Worker falls back to its own project configuration.
                let mut command = command;
                if command.global_acceptance_cmds.is_empty() {
                    command.global_acceptance_cmds = project.config.acceptance_cmds.clone();
                }
                match project
                    .implement_flow
                    .reconcile_integration(command.clone())
                    .await
                {
                    Ok(outcome) => {
                        println!(
                            "panel-worker: reconciled `{}` at {} (merged target: {}, bundle \
                             re-offered: {})",
                            command.brief_id,
                            outcome.integration_head_sha,
                            outcome.merged,
                            outcome.bundle.is_some(),
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "panel-worker: reconciling `{}` failed: {error}",
                            command.brief_id
                        );
                        if !error.already_emitted_finalize_failed() {
                            self.emit_with_sanitizer(
                                &project.sanitizer,
                                WorkerEvent::AcceptanceFinalizeFailed(
                                    AcceptanceFinalizeFailedEvent {
                                        brief_id: command.brief_id.clone(),
                                        target_branch: command.target_branch.clone(),
                                        // The failure happened before a head could be read, so
                                        // no signed-off head applies here.
                                        head_commit_sha: String::new(),
                                        reason: error.to_string(),
                                        conflict_files: Vec::new(),
                                    },
                                ),
                            );
                        }
                    }
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::ResolveConflictWithAgent(command) => {
                // Ticket 03 conflict resolution: run the policy-driven agent inside the
                // integration worktree, re-run acceptance, and re-offer the bundle only on a
                // passing verdict. Like `FinalizeAcceptance`, this runs inline: the Worker long
                // poll blocks until the agent, the merge, and the acceptance commands finish.
                let Some(project) = self.project_runtime(&command.project_id) else {
                    eprintln!(
                        "panel-worker: ignoring ResolveConflictWithAgent for unconfigured project `{}`",
                        command.project_id
                    );
                    let mut failed = ImplementFlowFailedEvent {
                        project_id: command.project_id.clone(),
                        brief_id: command.brief_id.clone(),
                        integration_branch: command.integration_branch.clone(),
                        error: format!(
                            "project is not configured on worker `{}`",
                            self.config.worker_id
                        ),
                    };
                    let sanitizer = self.config.sanitizer();
                    if sanitizer.scrub_and_validate(&mut failed).is_ok() {
                        let _ = self.link.enqueue(WorkerEvent::ImplementFlowFailed(failed));
                    }
                    ack_sync(self, ack_cmd_id);
                    return;
                };
                self.remember_brief_project(&command.brief_id, &command.project_id);
                let mut command = command;
                if command.global_acceptance_cmds.is_empty() {
                    command.global_acceptance_cmds = project.config.acceptance_cmds.clone();
                }
                match project
                    .implement_flow
                    .resolve_conflict_with_agent(command.clone())
                    .await
                {
                    Ok(outcome) => {
                        println!(
                            "panel-worker: conflict agent resolved `{}` at {} (bundle \
                             re-offered: {})",
                            command.brief_id,
                            outcome.integration_head_sha,
                            outcome.bundle.is_some(),
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "panel-worker: conflict resolution for `{}` failed: {error}",
                            command.brief_id
                        );
                        if !error.already_emitted_finalize_failed() {
                            self.emit_with_sanitizer(
                                &project.sanitizer,
                                WorkerEvent::AcceptanceFinalizeFailed(
                                    AcceptanceFinalizeFailedEvent {
                                        brief_id: command.brief_id.clone(),
                                        target_branch: command.target_branch.clone(),
                                        head_commit_sha: String::new(),
                                        reason: error.to_string(),
                                        conflict_files: Vec::new(),
                                    },
                                ),
                            );
                        }
                    }
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::DecisionReply(command) => {
                for resolution in command.resolutions {
                    self.handle_decision_reply(resolution).await;
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::AbortSession(command) => {
                let brief_id = self
                    .link
                    .active_sessions()
                    .into_iter()
                    .find(|s| s.session_id == command.session_id)
                    .and_then(|s| s.brief_id)
                    .or_else(|| {
                        command
                            .session_id
                            .strip_prefix("implement-flow-")
                            .map(str::to_string)
                    });
                if !self.stop_session(&command.session_id, true).await {
                    eprintln!(
                        "panel-worker: abort requested for `{}` ({}), which is not running here",
                        command.session_id, command.reason
                    );
                }
                if command.session_id.starts_with("implement-flow-") {
                    if let Some(brief_id) = brief_id {
                        if let Some(project) = self.resolve_project_for_brief(&brief_id).await {
                            project
                                .implement_flow
                                .cleanup_aborted_session_worktrees(
                                    &project.config.project_id,
                                    &brief_id,
                                )
                                .await;
                        }
                    }
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::FinalizeAcceptance(command) => {
                let is_local_merge = matches!(command.mode, FinalizeAcceptanceMode::LocalMerge);
                match self.finalize(command.clone()).await {
                    Ok(()) => {
                        if is_local_merge {
                            if let Some(project) = self.project_runtime(&command.project_id) {
                                if let Err(err) = self.report_baseline_for_runtime(&project).await {
                                    eprintln!(
                                        "panel-worker: post-merge baseline rescan failed for `{}`: {err}",
                                        command.project_id
                                    );
                                }
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("panel-worker: finalizing acceptance failed: {error}");
                        let already_emitted = matches!(
                            &error,
                            DaemonError::ImplementFlow(inner) if inner.already_emitted_finalize_failed()
                        );
                        if !already_emitted {
                            let sanitizer = self
                                .project_runtime(&command.project_id)
                                .map(|project| project.sanitizer.clone())
                                .unwrap_or_else(|| self.config.sanitizer());
                            self.emit_with_sanitizer(
                                &sanitizer,
                                WorkerEvent::AcceptanceFinalizeFailed(
                                    AcceptanceFinalizeFailedEvent {
                                        brief_id: command.brief_id,
                                        target_branch: command.target_branch,
                                        head_commit_sha: command.integration_commit_sha,
                                        reason: error.to_string(),
                                        conflict_files: Vec::new(),
                                    },
                                ),
                            );
                        }
                    }
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::InjectFeedback(command) => {
                match self
                    .sessions
                    .inject_feedback(&command.session_id, &command.message)
                    .await
                {
                    Ok(true) => {
                        println!(
                            "panel-worker: steered live session `{}` ({} bytes)",
                            command.session_id,
                            command.message.len()
                        );
                    }
                    Ok(false) => {
                        if self.ipc.enqueue_unmanaged_pi_input(
                            &command.session_id,
                            command.message.clone(),
                        ) {
                            println!(
                                "panel-worker: queued remote reply for unmanaged pi session `{}` \
                                 ({} bytes)",
                                command.session_id,
                                command.message.len()
                            );
                        } else {
                            eprintln!(
                                "panel-worker: inject_feedback for session `{}` ignored: session is \
                                 not running or has already exited",
                                command.session_id
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "panel-worker: inject_feedback for session `{}` failed: {error}",
                            command.session_id
                        );
                    }
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::CancelBrief(command) => {
                let mut session_ids: HashSet<String> = self
                    .link
                    .active_sessions()
                    .into_iter()
                    .filter(|s| s.brief_id.as_deref() == Some(command.brief_id.as_str()))
                    .map(|s| s.session_id)
                    .collect();
                session_ids.insert(implement_flow_session_id(&command.brief_id));

                for sid in session_ids {
                    let _ = self.stop_session(&sid, true).await;
                }

                let project = match self.project_runtime(&command.project_id) {
                    Some(rt) => Some(rt),
                    None => self.resolve_project_for_brief(&command.brief_id).await,
                };
                if let Some(project) = project {
                    project.stage2_grill.abort_brief(&command.brief_id).await;
                    project
                        .implement_flow
                        .cancel_brief(&project.config.project_id, &command.brief_id)
                        .await;
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::ArchiveBrief(command) => {
                let mut session_ids: HashSet<String> = self
                    .link
                    .active_sessions()
                    .into_iter()
                    .filter(|s| s.brief_id.as_deref() == Some(command.brief_id.as_str()))
                    .map(|s| s.session_id)
                    .collect();
                session_ids.insert(implement_flow_session_id(&command.brief_id));

                for sid in session_ids {
                    let _ = self.stop_session(&sid, true).await;
                }

                let project = match self.project_runtime(&command.project_id) {
                    Some(rt) => Some(rt),
                    None => self.resolve_project_for_brief(&command.brief_id).await,
                };
                if let Some(project) = project {
                    project.stage2_grill.abort_brief(&command.brief_id).await;
                    let _ = project
                        .implement_flow
                        .archive_brief(
                            &project.config.project_id,
                            &command.brief_id,
                            command.already_accepted,
                        )
                        .await;
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::RetryWorktreeCleanup(command) => {
                if let Some(project) = self.project_runtime(&command.project_id) {
                    let target_paths: Vec<PathBuf> = command
                        .target_paths
                        .iter()
                        .map(|raw| expand_retry_cleanup_path(raw, &project.worktrees))
                        .collect();
                    match project
                        .worktrees
                        .retry_cleanup(
                            &project.config.project_id,
                            command.brief_id.as_deref(),
                            &target_paths,
                            &command.target_branches,
                        )
                        .await
                    {
                        Ok(outcome) if !outcome.is_clean() => {
                            self.emit_worktree_cleanup_failed(
                                &project,
                                command.brief_id.as_deref(),
                                &outcome,
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            let mut outcome =
                                crate::worktree_mgr::WorktreeCleanupOutcome::default();
                            outcome
                                .failed_paths
                                .push((project.canonical_repo_root.clone(), err.to_string()));
                            self.emit_worktree_cleanup_failed(
                                &project,
                                command.brief_id.as_deref(),
                                &outcome,
                            );
                        }
                    }
                }
                ack_sync(self, ack_cmd_id);
            }
            HubCommand::DispatchStage2Grill(command) => {
                let Some(project) = self.project_runtime(&command.brief.project_id) else {
                    let substate = if matches!(
                        command.mode,
                        panel_protocol::Stage2GrillDispatchMode::WrapUp { .. }
                    ) {
                        Stage2SubState::WrappingUp
                    } else {
                        Stage2SubState::WorkerExploring
                    };
                    self.emit_with_sanitizer(
                        &self.config.sanitizer(),
                        WorkerEvent::Stage2Failed(Stage2FailedEvent {
                            brief_id: command.brief.brief_id,
                            proposal_round: command.proposal_round,
                            substate,
                            error: format!(
                                "unknown project `{}` for Stage 2 grill",
                                command.brief.project_id
                            ),
                        }),
                    );
                    ack_sync(self, ack_cmd_id);
                    return;
                };

                let session_id =
                    stage2_grill_session_id(&command.brief.brief_id, command.proposal_round);
                let brief_id = command.brief.brief_id.clone();
                let round = command.proposal_round;
                let substate = if matches!(
                    command.mode,
                    panel_protocol::Stage2GrillDispatchMode::WrapUp { .. }
                ) {
                    Stage2SubState::WrappingUp
                } else {
                    Stage2SubState::WorkerExploring
                };
                let grill = Arc::clone(&project.stage2_grill);
                let link = Arc::clone(&self.link);
                let sessions = Arc::clone(&self.sessions);
                let sanitizer = project.sanitizer.clone();
                let session_id_for_task = session_id.clone();
                let cmd_id_for_task = ack_cmd_id.clone();
                let handle = tokio::spawn(async move {
                    let mut cleanup = SessionCleanupGuard::new(
                        session_id_for_task.clone(),
                        sessions,
                        link.clone(),
                    );
                    link.track_session(ActiveSessionReport {
                        session_id: session_id_for_task.clone(),
                        scope: SessionScope::ManagedStage2,
                        brief_id: Some(brief_id.clone()),
                        proposal_round: Some(round),
                        ticket_id: None,
                        state: AgentRunState::Running,
                        started_at_ms: now_unix_millis(),
                    });
                    cleanup.emit_running_heartbeat();
                    let outcome = grill.handle(command).await;
                    if let Err(err) = outcome {
                        cleanup.final_state = AgentRunState::Failed;
                        let event = WorkerEvent::Stage2Failed(Stage2FailedEvent {
                            brief_id,
                            proposal_round: round,
                            substate,
                            error: sanitizer.scrub_str(&err.to_string()),
                        });
                        let _ = link.enqueue(event);
                    } else {
                        cleanup.final_state = AgentRunState::Completed;
                    }
                    if let Some(id) = cmd_id_for_task {
                        link.ack_command(id);
                    }
                });
                let _ = self
                    .sessions
                    .try_track_with_cmd(session_id, handle, ack_cmd_id);
            }
        }
    }

    /// Poll OS `pid` liveness & long-tool thresholds for unmanaged sessions and sync `ReconcileSnapshot`.
    fn tick_unmanaged_supervision(&self) {
        for event in self.ipc.poll_unmanaged_supervision() {
            let _ = self.link.enqueue(event);
        }
        let mut sessions: Vec<ActiveSessionReport> = self
            .link
            .active_sessions()
            .into_iter()
            .filter(|s| s.scope != panel_protocol::SessionScope::Unmanaged)
            .collect();
        sessions.extend(self.ipc.active_unmanaged_sessions());
        self.link.set_active_sessions(sessions);
    }

    /// Deliver one Commander resolution from `HubCommand::DecisionReply`.
    async fn handle_decision_reply(&self, resolution: AttentionResolution) {
        if resolution.chosen_option_id.as_deref()
            == Some(panel_protocol::CARD_OPTION_SNOOZE_LONG_TOOL)
        {
            if let Some(identity) = &resolution.answer_to {
                if self.ipc.snooze_unmanaged_long_tool(&identity.session_id) {
                    return;
                }
            }
        }
        if self.ipc.resolve_human_ask(resolution.clone()) {
            return;
        }

        // Ticket 03: a `conflict-resolution-` ask has no live session — the question card was a
        // one-shot Worker event. The Commander's answer continues through the worker itself
        // (apply the chosen side to the conflict), not through a prompt wake.
        if let Some(identity) = &resolution.answer_to {
            if let Some(brief_id) = identity
                .session_id
                .strip_prefix(panel_protocol::CONFLICT_RESOLUTION_SESSION_PREFIX)
            {
                self.handle_conflict_resolution_reply(brief_id, &resolution)
                    .await;
                return;
            }
        }

        // In-place wake for a kept-alive Stage 3 orchestrator (`ADR-0014`/`ADR-0017`): the hub
        // sees `session_live = true` and only sends `DecisionReply`, so the worker must inject
        // the decision as a fresh prompt into the live idle session. Only when no live session
        // exists (or the write fails) does the hub's Cold Resume path take over.
        if let Some(identity) = &resolution.answer_to {
            if let Some(brief_id) = identity.session_id.strip_prefix("implement-flow-") {
                let prompt = crate::implement_flow_runner::build_live_commander_prompt(
                    brief_id,
                    &resolution,
                );
                match self
                    .sessions
                    .send_prompt(&identity.session_id, &prompt)
                    .await
                {
                    Ok(true) => {
                        println!(
                            "panel-worker: woke live implement-flow session `{}` with decision \
                             for card `{}`",
                            identity.session_id, resolution.card_id
                        );
                        return;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        eprintln!(
                            "panel-worker: prompt-wake for session `{}` failed: {error}",
                            identity.session_id
                        );
                    }
                }
            }
        }

        eprintln!(
            "panel-worker: Commander decision for card `{}` arrived with no waiting waiter ({})",
            resolution.card_id,
            match &resolution.answer_to {
                Some(identity) => format!(
                    "session `{}`, ask `{}`",
                    identity.session_id,
                    identity.ask_id.as_deref().unwrap_or("<none>")
                ),
                None => "the card carried no agent ask".to_string(),
            }
        );
    }

    /// Ticket 03: the Commander answered the code-conflict question card
    /// (`Stage3BlockedQuestion` for a `conflict-resolution-` session). `keep_integration_side` /
    /// `keep_target_side` apply the chosen side to the conflict and continue into the gated
    /// re-offer; `resolve_manually_and_retry` (or any other answer) changes nothing — its
    /// continuation is the manual conflict-card path (`conflict_resolved_retry`).
    async fn handle_conflict_resolution_reply(
        &self,
        brief_id: &str,
        resolution: &AttentionResolution,
    ) {
        let Some(decision) = crate::implement_flow_runner::ConflictSideDecision::from_option_id(
            resolution.chosen_option_id.as_deref(),
        ) else {
            // `resolve_manually_and_retry` (or any other answer) changes nothing here: the
            // manual path continues on the conflict card (`conflict_resolved_retry`), which is
            // already open and actionable for this brief.
            println!(
                "panel-worker: conflict answer for `{brief_id}` is `{}`; the manual conflict-card \
                 path continues it",
                resolution.chosen_option_id.as_deref().unwrap_or("<none>")
            );
            return;
        };
        let Some(project) = self.resolve_project_for_brief(brief_id).await else {
            eprintln!(
                "panel-worker: conflict answer for `{brief_id}` arrived but no project owns it"
            );
            return;
        };
        let target_branch = project.config.target_branch.clone();
        let cmds = project.config.acceptance_cmds.clone();
        match project
            .implement_flow
            .continue_conflict_resolution(
                &project.config.project_id,
                brief_id,
                &target_branch,
                &cmds,
                decision,
            )
            .await
        {
            Ok(outcome) => {
                println!(
                    "panel-worker: conflict answer ({}) resolved `{}` at {} (bundle \
                     re-offered: {})",
                    decision.label(),
                    brief_id,
                    outcome.integration_head_sha,
                    outcome.bundle.is_some(),
                );
            }
            Err(error) => {
                eprintln!(
                    "panel-worker: applying the conflict answer for `{brief_id}` failed: {error}"
                );
                if !error.already_emitted_finalize_failed() {
                    self.emit_with_sanitizer(
                        &project.sanitizer,
                        WorkerEvent::AcceptanceFinalizeFailed(AcceptanceFinalizeFailedEvent {
                            brief_id: brief_id.to_string(),
                            target_branch,
                            head_commit_sha: String::new(),
                            reason: error.to_string(),
                            conflict_files: Vec::new(),
                        }),
                    );
                }
            }
        }
    }

    /// Run one accepted requirement's Stage 4 sign-off against its project repository.
    pub async fn finalize(&self, command: FinalizeAcceptanceCommand) -> Result<(), DaemonError> {
        let project = self
            .project_runtime(&command.project_id)
            .ok_or(DaemonError::Config {
                variable: PROJECT_ID_ENV,
                why: "FinalizeAcceptance targeted a project_id not configured on this Worker",
            })?;
        project.implement_flow.finalize_acceptance(command).await?;
        Ok(())
    }

    /// Drive the link: sync projects, scan baselines, consume
    /// `ReconcileDirective`s and Hub commands, reload `worker.toml` on `SIGHUP`, and shut down
    /// cleanly (aborting every active session and stopping the loopback IPC server).
    pub async fn run<F>(self, shutdown: F)
    where
        F: std::future::Future<Output = ()>,
    {
        self.emit_project_sync();
        self.report_all_baselines().await;

        // Seed active unmanaged sessions from disk before starting `link.run` so initial
        // `ReconcileSnapshot` includes surviving interactive sessions.
        for unmanaged in self.ipc.active_unmanaged_sessions() {
            self.link.track_session(unmanaged);
        }

        // Restart reconcile (`ticket 03`): before the initial `ReconcileSnapshot` is reported,
        // scan every project for Stage 3 briefs whose ledger is sealed with no live orchestrator
        // session. The snapshot reports them so the Hub suppresses the crash recovery card, and
        // the background task auto-completes them (re-emits `ImplementFlowCompleted` and offers
        // Stage 4 unless `stage4-offered` already records it) without respawning a session.
        let sealed_runs = self.scan_sealed_implement_briefs();
        let sealed_brief_ids: Vec<String> = sealed_runs
            .iter()
            .map(|(_, brief_id)| brief_id.clone())
            .collect();
        {
            let mut in_flight = self
                .sealed_reconcile_in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            in_flight.extend(sealed_brief_ids.iter().cloned());
        }
        self.link.set_implement_flow_sealed_briefs(sealed_brief_ids);
        tokio::spawn(complete_sealed_implement_runs(
            sealed_runs,
            Arc::clone(&self.sealed_reconcile_in_flight),
        ));

        // Subscribe to `ReconcileDirective` BEFORE starting `link.run` so the initial startup
        // reconcile directive is never missed.
        let mut reconcile_rx = self.link.subscribe_reconcile();
        let (commands_tx, mut commands_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let link = Arc::clone(&self.link);
        let mut supervision_tick = tokio::time::interval(Duration::from_secs(2));
        supervision_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let consumer = async {
            #[cfg(unix)]
            let mut sighup =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();

            loop {
                #[cfg(unix)]
                {
                    tokio::select! {
                        maybe_directive = reconcile_rx.recv() => match maybe_directive {
                            Some(directive) => self.apply_reconcile(directive).await,
                            None => break,
                        },
                        maybe_envelope = commands_rx.recv() => match maybe_envelope {
                            Some(envelope) => self.dispatch(envelope).await,
                            None => break,
                        },
                        _ = supervision_tick.tick() => {
                            self.tick_unmanaged_supervision();
                        },
                        _ = async {
                            match sighup.as_mut() {
                                Some(signal) => {
                                    let _ = signal.recv().await;
                                }
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            if let Err(error) = self.reload_projects().await {
                                eprintln!("panel-worker: SIGHUP project reload failed: {error}");
                            }
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    tokio::select! {
                        maybe_directive = reconcile_rx.recv() => match maybe_directive {
                            Some(directive) => self.apply_reconcile(directive).await,
                            None => break,
                        },
                        maybe_envelope = commands_rx.recv() => match maybe_envelope {
                            Some(envelope) => self.dispatch(envelope).await,
                            None => break,
                        },
                        _ = supervision_tick.tick() => {
                            self.tick_unmanaged_supervision();
                        },
                    }
                }
            }
        };

        tokio::select! {
            _ = link.run(commands_tx, shutdown) => {}
            _ = consumer => {}
        }

        // Clean shutdown: abort every active managed session, clear active-session tracking, drop
        // project runtimes (releasing all Weak IPC handles), await task unwind, and shut down the
        // loopback IPC listener unconditionally.
        let aborted = self.sessions.abort_all();
        self.link.set_active_sessions(Vec::new());
        self.projects
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        for handle in aborted {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let Self { ipc, .. } = self;
        if let Some(ipc) = Arc::into_inner(ipc) {
            ipc.shutdown().await;
        }
    }

    /// Restart-reconcile scan (`ticket 03`): every configured project's Stage 3 brief whose
    /// ledger is sealed with no live orchestrator session, as `(project, brief_id)` pairs.
    /// Called before the initial `ReconcileSnapshot` is reported so the Hub can suppress the
    /// crash recovery card for these briefs while they are auto-completed in the background.
    fn scan_sealed_implement_briefs(&self) -> Vec<(Arc<ProjectRuntime>, String)> {
        let projects = self
            .projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .all_ordered();
        let mut sealed = Vec::new();
        for project in projects {
            for brief_id in project
                .implement_flow
                .sealed_ledger_briefs(&project.config.project_id)
            {
                if self
                    .sessions
                    .is_running(&implement_flow_session_id(&brief_id))
                {
                    // A live session completes through the normal drive loop; never race it.
                    continue;
                }
                sealed.push((Arc::clone(&project), brief_id));
            }
        }
        sealed
    }

    /// Queue one sanitized event for the Hub using the given sanitizer.
    fn emit_with_sanitizer(&self, sanitizer: &Sanitizer, event: WorkerEvent) {
        let mut event = event;
        if let Err(error) = sanitizer.scrub_and_validate(&mut event) {
            eprintln!("panel-worker: refusing to queue an unsanitized event: {error}");
            return;
        }
        if let Err(error) = self.link.enqueue(event) {
            eprintln!("panel-worker: could not queue an event for the Hub: {error}");
        }
    }

    /// Run one Stage 2 round in the background, deduplicated by `(brief_id, round, kind)`,
    /// bounded by `session_semaphore`, and tracked in both `SessionRegistry` and `HubLink`.
    async fn spawn_stage2(
        &self,
        project: Arc<ProjectRuntime>,
        request: Stage2RunRequest,
        ack_cmd_id: Option<String>,
    ) {
        let session_id = request.session_id();
        if self.sessions.is_stage2_running(
            &request.brief_id,
            request.proposal_round,
            request.round_kind,
        ) {
            eprintln!(
                "panel-worker: Stage 2 {} for brief `{}` round {} is already running \
                 (session `{session_id}`); ignoring duplicate directive",
                request.round_kind, request.brief_id, request.proposal_round
            );
            if let Some(id) = ack_cmd_id {
                self.link.ack_command(id);
            }
            return;
        }

        let runner = Arc::clone(&project.runner);
        let repo_root = project.worktrees.repo_root().to_path_buf();
        let brief_snapshot = self.brief_snapshot(&request.brief_id);
        let sessions = Arc::clone(&self.sessions);
        let link = Arc::clone(&self.link);
        let ack_link = Arc::clone(&self.link);
        let semaphore = Arc::clone(&self.session_semaphore);
        let tracked = session_id.clone();

        let report = ActiveSessionReport {
            session_id: session_id.clone(),
            scope: SessionScope::ManagedStage2,
            brief_id: Some(request.brief_id.clone()),
            proposal_round: Some(request.proposal_round),
            ticket_id: None,
            state: AgentRunState::Running,
            started_at_ms: now_unix_millis(),
        };
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
        let ack_for_task = ack_cmd_id.clone();

        let handle = tokio::spawn(async move {
            if start_rx.await.is_err() {
                return;
            }
            let mut cleanup = SessionCleanupGuard::new(tracked.clone(), sessions, link);
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };
            cleanup.emit_running_heartbeat();
            match runner.run(request).await {
                Ok(outcome) => {
                    cleanup.final_state = AgentRunState::Completed;
                    if let WorkerEvent::Stage2CompareCompleted(ev) = &outcome.event {
                        if let Err(err) = spec_materializer::materialize_stage2_artifacts(
                            &repo_root,
                            &ev.report,
                            brief_snapshot.as_ref(),
                        ) {
                            eprintln!(
                                "panel-worker: failed to materialize Stage 2 artifacts for `{}`: {err}",
                                ev.brief_id
                            );
                        }
                    }
                    if let Some(failure) = outcome.snapshot_teardown_failure {
                        eprintln!(
                            "panel-worker: Stage 2 session {} completed but its snapshot leaked: {failure}",
                            outcome.session_id
                        );
                    }
                }
                // The runner has already queued `Stage2Failed`; the error only needs to reach the log.
                Err(error) => {
                    cleanup.final_state = AgentRunState::Failed;
                    eprintln!("panel-worker: Stage 2 session {tracked} failed: {error}");
                }
            }
            if let Some(id) = ack_for_task {
                ack_link.ack_command(id);
            }
        });
        if self
            .sessions
            .try_track_with_cmd(session_id.clone(), handle, ack_cmd_id.clone())
        {
            self.link.track_session(report);
            let _ = start_tx.send(());
        } else {
            // A concurrent duplicate won the race; leave its tracking intact and retire our dupe.
            if let Some(id) = ack_cmd_id {
                self.link.ack_command(id);
            }
            eprintln!(
                "panel-worker: Stage 2 session `{session_id}` raced with an active runner; \
                 dropped duplicate"
            );
        }
    }

    /// Run session-mode `/pi-matt-implement-flow` in the background, bounded by
    /// `session_semaphore` and tracked in both `SessionRegistry` and `HubLink`.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_implement_flow(
        &self,
        project: Arc<ProjectRuntime>,
        brief_id: String,
        spec_path: String,
        integration_branch: String,
        target_branch: String,
        mode: ImplementFlowMode,
        ack_cmd_id: Option<String>,
    ) {
        let session_id = implement_flow_session_id(&brief_id);
        if self.sessions.is_running(&session_id) {
            // Ticket 05: a cold-resume directive arriving while the Stage 3 session is still
            // alive must wake the session in place (`ADR-0017`): inject the Commander's decision
            // as a fresh prompt on the kept-alive orchestrator instead of silently acking and
            // hiding the problem. A failed injection is reported as an `ImplementFlowFailed`
            // event so the Hub re-opens a recovery card rather than believing the run resumed.
            match mode {
                ImplementFlowMode::ColdResume(resolution) => {
                    let prompt = crate::implement_flow_runner::build_live_commander_prompt(
                        &brief_id,
                        &resolution,
                    );
                    match self.sessions.send_prompt(&session_id, &prompt).await {
                        Ok(true) => {
                            println!(
                                "panel-worker: woke live ImplementFlow session `{session_id}` \
                                 with cold-resume decision for card `{}`",
                                resolution.card_id
                            );
                        }
                        outcome => {
                            let error = match outcome {
                                Ok(false) => "no live session is attached for the prompt injection"
                                    .to_string(),
                                Err(error) => error.to_string(),
                                Ok(true) => unreachable!("handled above"),
                            };
                            eprintln!(
                                "panel-worker: cold-resume prompt injection for `{session_id}` \
                                 failed: {error}"
                            );
                            project.implement_flow.emit_implement_flow_failed(
                                &project.config.project_id,
                                &brief_id,
                                &integration_branch,
                                &format!(
                                    "cold-resume prompt injection into live session failed: {error}"
                                ),
                            );
                        }
                    }
                    if let Some(id) = ack_cmd_id {
                        self.link.ack_command(id);
                    }
                    return;
                }
                _ => {
                    eprintln!(
                        "panel-worker: ImplementFlow session `{session_id}` for brief `{brief_id}` \
                         is already running; ignoring duplicate directive"
                    );
                    if let Some(id) = ack_cmd_id {
                        self.link.ack_command(id);
                    }
                    return;
                }
            }
        }

        let implement_flow = Arc::clone(&project.implement_flow);
        let sessions = Arc::clone(&self.sessions);
        let link = Arc::clone(&self.link);
        let ack_link = Arc::clone(&self.link);
        let semaphore = Arc::clone(&self.session_semaphore);
        let project_id = project.config.project_id.clone();
        let acceptance_cmds = project.config.acceptance_cmds.clone();
        let tracked = session_id.clone();

        let report = ActiveSessionReport {
            session_id: session_id.clone(),
            scope: SessionScope::ManagedImplementFlow,
            brief_id: Some(brief_id.clone()),
            proposal_round: None,
            ticket_id: None,
            state: AgentRunState::Running,
            started_at_ms: now_unix_millis(),
        };
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
        let ack_for_task = ack_cmd_id.clone();

        let handle = tokio::spawn(async move {
            if start_rx.await.is_err() {
                return;
            }
            let mut cleanup =
                SessionCleanupGuard::new(tracked.clone(), sessions, Arc::clone(&link));
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };
            cleanup.emit_running_heartbeat();
            match implement_flow
                .run_session(
                    &project_id,
                    &brief_id,
                    &spec_path,
                    &integration_branch,
                    &target_branch,
                    &acceptance_cmds,
                    mode,
                )
                .await
            {
                Ok(outcome) => {
                    cleanup.final_state = AgentRunState::Completed;
                    // Stage 3 session retention: a completed run keeps the live session handle
                    // registered so the Commander can keep questioning in place until
                    // sign-off (`FinalizeAcceptance`) drops it.
                    cleanup.keep_live =
                        matches!(outcome, ImplementFlowRunOutcome::Completed { .. });
                }
                Err(error) => {
                    cleanup.final_state = AgentRunState::Failed;
                    eprintln!("panel-worker: ImplementFlow session {tracked} failed: {error}");
                    implement_flow.emit_implement_flow_failed(
                        &project_id,
                        &brief_id,
                        &integration_branch,
                        &error.to_string(),
                    );
                }
            }
            if let Some(id) = ack_for_task {
                ack_link.ack_command(id);
            }
        });
        if self
            .sessions
            .try_track_with_cmd(session_id.clone(), handle, ack_cmd_id.clone())
        {
            self.link.track_session(report);
            let _ = start_tx.send(());
        } else {
            if let Some(id) = ack_cmd_id {
                self.link.ack_command(id);
            }
            eprintln!(
                "panel-worker: ImplementFlow session `{session_id}` raced with an active runner; \
                 dropped duplicate"
            );
        }
    }
}

async fn resolve_branch_commit_sha(repo_root: &Path, target_branch: &str) -> Option<String> {
    let trimmed = target_branch.trim();
    if trimmed.is_empty() {
        return None;
    }
    let reference = format!("refs/heads/{trimmed}");
    let out = tokio::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", "--quiet", &reference])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if out.status.success() {
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!sha.is_empty()).then_some(sha)
    } else {
        None
    }
}

async fn repo_has_ref(repo_root: &Path, reference: &str) -> bool {
    tokio::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["show-ref", "--verify", "--quiet", reference])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

// ---------------------------------------------------------------------------
// Stage 2 prompts (L1 tool-based, complete proposal payloads)
// ---------------------------------------------------------------------------

/// Format a [`ProposalBody`] with all 7 fields intact so Stage 2.3 receives the full proposal
/// without dropping any field.
fn render_proposal_body(proposal: &ProposalBody) -> String {
    serde_json::to_string_pretty(proposal).unwrap_or_else(|_| format!("{proposal:?}"))
}

fn format_grill_ledger_section(
    heading: &str,
    effective_grill_round: Option<u32>,
    grill_ledger: Option<&Stage2GrillLedger>,
) -> String {
    let Some(ledger) = grill_ledger else {
        return String::new();
    };
    if ledger.exposed_files.is_empty()
        && ledger.qa_history.is_empty()
        && ledger.commander_notes.is_empty()
    {
        return String::new();
    }
    let files = if ledger.exposed_files.is_empty() {
        "- (none)".to_string()
    } else {
        ledger
            .exposed_files
            .iter()
            .map(|path| format!("- {path}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let qa = if ledger.qa_history.is_empty() {
        "- (none)".to_string()
    } else {
        ledger
            .qa_history
            .iter()
            .map(|entry| {
                let round_num = effective_grill_round
                    .map(|cap| cap.min(entry.grill_round))
                    .unwrap_or(entry.grill_round);
                format!(
                    "- [Grill {}.{}: {}] {} => {}",
                    round_num,
                    entry.question_id,
                    entry.question,
                    entry.options.join(" | "),
                    entry.answer.as_deref().unwrap_or("(unanswered)")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let notes = if ledger.commander_notes.is_empty() {
        "- (none)".to_string()
    } else {
        ledger
            .commander_notes
            .iter()
            .map(|note| format!("- {note}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "\n{heading}:\n\
         Exposed files:\n{files}\n\
         Clarified Q&A decisions:\n{qa}\n\
         Commander notes:\n{notes}\n"
    )
}

fn format_domain_doc_draft_section(domain_doc_draft: Option<&DomainDocDraft>) -> String {
    let Some(draft) = domain_doc_draft else {
        return String::new();
    };
    if draft.glossary_updates.is_empty() && draft.adr_drafts.is_empty() {
        return String::new();
    }
    let rendered = serde_json::to_string_pretty(draft).unwrap_or_default();
    format!(
        "\nPrior Stage 2.1 `domain_doc_draft` (carry forward or refine rather than dropping unless contradicted by code):\n\
         ```json\n{rendered}\n```\n"
    )
}

/// The Stage 2.1 prompt: instructs the read-only explorer to use `git_ro_query` and submit
/// `SanitizedRepoFacts` + `ProposalBody` via the L1 **`submit_stage2_explore`** tool (never raw
/// HTTP POST).
pub fn stage2_explore_prompt(
    brief: &RequirementBrief,
    proposal_round: u32,
    head_commit_sha: &str,
    grill_round: u32,
    grill_ledger: Option<&Stage2GrillLedger>,
) -> String {
    let modules = if brief.target_modules.is_empty() {
        "(none specified)".to_string()
    } else {
        brief.target_modules.join(", ")
    };
    let constraints = if brief.constraints.is_empty() {
        "- (none specified)".to_string()
    } else {
        brief
            .constraints
            .iter()
            .map(|constraint| format!("- {constraint}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let effective_grill_round = grill_round.max(1);
    let prior_context = format_grill_ledger_section(
        "Prior `/grill-with-docs` context (carry forward and build on these)",
        Some(effective_grill_round),
        grill_ledger,
    );
    format!(
        "You are the local Stage 2.1 explorer for project `{project_id}`, requirement `{brief_id}` \
         (round {proposal_round}.{effective_grill_round}, HEAD `{head_commit_sha}`): {title}.\n\
         Goal: {goal}\n\
         Target modules: {modules}\n\
         Constraints:\n{constraints}\n\
         {prior_context}\n\
         Work inside this read-only snapshot only. Inspect files with read/grep/find/ls and use \
         the `git_ro_query` tool for read-only Git queries (status, log, show, diff, blame).\n\
         If `<REPO_ROOT>/.scratch/*/spec.md` exists, inspect those specs to distinguish active \
         concurrent requirements (`Status: In Progress`) from historical/abandoned ones \
         (`Status: Merged`, `Archived`, or `Cancelled`), and coordinate scope cleanly with active specs.\n\
         \n\
         When ready, submit your `SanitizedRepoFacts` (`repo_facts`, under 24 KB, public contract \
         signatures only — no implementation bodies >15 lines), your complete `ProposalBody` \
         (`worker_proposal`, containing all 7 fields: `understanding`, `architecture_changes`, \
         `interface_and_data_flow`, `ux_or_interaction_design`, `assumptions`, \
         `risks_and_mitigations`, `estimated_scope`), and `exposed_files` (all `<REPO_ROOT>/...` \
         files inspected in this round) by calling the `submit_stage2_explore` tool \
         with `brief_id: \"{brief_id}\"`, `proposal_round: {proposal_round}`, and \
         `head_commit_sha: \"{head_commit_sha}\"`.\n\
         \n\
         Stage 2.1 always enters a multi-round `/grill-with-docs` session with the Commander before \
         blind MCP solving or ticket generation. Surface any architectural, scope, UX, or contract \
         ambiguities in `grill_questions` (each with clear `options` and `mandatory`). If \
         everything is already unambiguous, pass `grill_questions: []` so the Commander can still \
         review your `understanding` and `exposed_files` and either continue grilling with notes \
         or finalize to proceed.\n\
         \n\
         Cite all repository paths as `<REPO_ROOT>/...`. If `submit_stage2_explore` returns \
         validation or sanitizer errors, fix every reported field path and call \
         `submit_stage2_explore` again in the same turn.",
        project_id = brief.project_id,
        brief_id = brief.brief_id,
        proposal_round = proposal_round,
        effective_grill_round = effective_grill_round,
        head_commit_sha = head_commit_sha,
        title = brief.title,
        goal = brief.goal,
        modules = modules,
        constraints = constraints,
        prior_context = prior_context,
    )
}

/// The Stage 2.3 prompt: instructs the read-only comparer to use `git_ro_query`, inspect all 7
/// `ProposalBody` fields of both proposals, and submit the validated `ComparisonReport` via the L1
/// **`submit_stage2_compare`** tool (never raw HTTP POST).
pub fn stage2_compare_prompt(
    brief: &RequirementBrief,
    proposal_round: u32,
    head_commit_sha: &str,
    worker_proposal: &ProposalBody,
    mcp_proposal: Option<&ProposalBody>,
    grill_ledger: Option<&Stage2GrillLedger>,
    domain_doc_draft: Option<&DomainDocDraft>,
) -> String {
    let modules = if brief.target_modules.is_empty() {
        "(none specified)".to_string()
    } else {
        brief.target_modules.join(", ")
    };
    let constraints = if brief.constraints.is_empty() {
        "- (none specified)".to_string()
    } else {
        brief
            .constraints
            .iter()
            .map(|constraint| format!("- {constraint}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let is_fast_track = brief.fast_track && mcp_proposal.is_none();
    let is_degraded_single = !brief.fast_track && mcp_proposal.is_none();

    let mode_summary = if is_fast_track {
        "Mode: `fast_track` (`fast_track: true`, `degraded_single_proposal: false`). No blind \
         external proposal exists; synthesize the `ComparisonReport` and executable \
         `TicketDAGDraft` from your Stage 2.1 proposal alone."
    } else if is_degraded_single {
        "Mode: `degraded_single_proposal` (`fast_track: false`, `degraded_single_proposal: true`). \
         The blind external proposal was unavailable and the Commander chose degraded \
         single-proposal synthesis; set `mcp_proposal: null` and `degraded_single_proposal: true` \
         in your `ComparisonReport`."
    } else {
        "Mode: standard dual-proposal comparison (`fast_track: false`, \
         `degraded_single_proposal: false`). Verify every external assumption against the real \
         codebase using `git_ro_query` and read-only tools, steelman the external proposal, and \
         adopt or reject each idea with `<REPO_ROOT>/path:line` evidence."
    };

    let worker_json = render_proposal_body(worker_proposal);
    let grill_section = format_grill_ledger_section(
        "Commander `/grill-with-docs` clarifications & notes (mandatory constraints)",
        None,
        grill_ledger,
    );
    let domain_draft_section = format_domain_doc_draft_section(domain_doc_draft);
    let external_section = match mcp_proposal {
        Some(proposal) => format!(
            "Blind external proposal (`mcp_proposal`, authored from sanitized facts alone):\n\
             ```json\n{json}\n```\n",
            json = render_proposal_body(proposal)
        ),
        None => "Blind external proposal (`mcp_proposal`): `null`.\n".to_string(),
    };

    format!(
        "You are the local Stage 2.3 comparer for project `{project_id}`, requirement `{brief_id}` \
         (round {proposal_round}, HEAD `{head_commit_sha}`): {title}.\n\
         Goal: {goal}\n\
         Target modules: {modules}\n\
         Constraints:\n{constraints}\n\
         {mode_summary}\n\
         {grill_section}\
         {domain_draft_section}\
         \n\
         Your Stage 2.1 proposal (`worker_proposal`):\n\
         ```json\n{worker_json}\n```\n\
         {external_section}\
         \n\
         Use read/grep/find/ls and `git_ro_query` inside this read-only snapshot to verify every \
         claim, then submit the complete `ComparisonReport` (with `project_id: \"{project_id}\"`, \
         `brief_id: \"{brief_id}\"`, `proposal_round: {proposal_round}`, \
         `head_commit_sha: \"{head_commit_sha}\"`, `fast_track: {is_fast_track}`, \
         `degraded_single_proposal: {is_degraded_single}`, and a valid non-overlapping \
         `TicketDAGDraft` in `execution_plan`) by calling the `submit_stage2_compare` tool. All \
         requirement clarifications were resolved during `/grill-with-docs`, so set \
         `open_questions: []` instead of opening a second Q&A form at the spec gate.\n\
         \n\
         Every rejected idea must include a `<REPO_ROOT>/path:line` `code_reference`. If \
         `submit_stage2_compare` returns validation or sanitizer errors, fix every reported field \
         path and call `submit_stage2_compare` again in the same turn.",
        project_id = brief.project_id,
        brief_id = brief.brief_id,
        proposal_round = proposal_round,
        head_commit_sha = head_commit_sha,
        title = brief.title,
        goal = brief.goal,
        modules = modules,
        constraints = constraints,
        mode_summary = mode_summary,
        grill_section = grill_section,
        domain_draft_section = domain_draft_section,
        worker_json = worker_json,
        external_section = external_section,
        is_fast_track = is_fast_track,
        is_degraded_single = is_degraded_single,
    )
}

fn expand_retry_cleanup_path(raw: &str, worktrees: &WorktreeManager) -> PathBuf {
    use crate::sanitizer::{HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER, WORKTREES_DIR_PLACEHOLDER};
    if let Some(rest) = raw.strip_prefix(WORKTREES_DIR_PLACEHOLDER) {
        let rel = rest.trim_start_matches('/');
        return if rel.is_empty() {
            worktrees.worktrees_dir().to_path_buf()
        } else {
            worktrees.worktrees_dir().join(rel)
        };
    }
    if let Some(rest) = raw.strip_prefix(HOME_PLACEHOLDER) {
        if let Some(home) = worktrees.home_dir() {
            let rel = rest.trim_start_matches('/');
            return if rel.is_empty() {
                home.to_path_buf()
            } else {
                home.join(rel)
            };
        }
    }
    if let Some(rest) = raw.strip_prefix(REPO_ROOT_PLACEHOLDER) {
        let rel = rest.trim_start_matches('/');
        return if rel.is_empty() {
            worktrees.repo_root().to_path_buf()
        } else {
            worktrees.repo_root().join(rel)
        };
    }
    PathBuf::from(raw)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use panel_protocol::{
        AssumptionProvenance, EstimatedScope, ProposalAssumption, RiskMitigation, ScopeComplexity,
    };
    use tokio::sync::Notify;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    fn init_temp_repo(repo: &Path) {
        std::fs::create_dir_all(repo.join("src")).expect("repo dir");
        run_git(repo, &["init", "--initial-branch=main", "--quiet"]);
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> u8 {\n    1\n}\n")
            .expect("source");
        run_git(repo, &["add", "-A"]);
        run_git(
            repo,
            &[
                "-c",
                "user.email=panel@example.com",
                "-c",
                "user.name=panel",
                "commit",
                "--quiet",
                "-m",
                "initial",
            ],
        );
    }

    fn single_project_config(dir: &Path, repo: PathBuf) -> DaemonConfig {
        let project = ProjectConfig {
            project_id: "project-7".to_string(),
            name: "Demo Project".to_string(),
            repo_root: repo.clone(),
            target_branch: "main".to_string(),
            acceptance_cmds: vec![],
            sandbox_writable_paths: Vec::new(),
            max_acceptance_fix_attempts: None,
        };
        DaemonConfig {
            hub_base_url: "https://hub.invalid".to_string(),
            worker_id: "work-wsl-01".to_string(),
            node_token: "node-token".to_string(),
            repo_root: repo,
            project_id: "project-7".to_string(),
            pi_binary_path: PathBuf::from("/bin/true"),
            panel_dir: dir.join(".panel"),
            custom_ca_cert_path: None,
            ipc_port: 0,
            target_branch: "main".to_string(),
            global_acceptance_cmds: vec![],
            projects: vec![project],
            max_concurrent_sessions: DEFAULT_MAX_CONCURRENT_SESSIONS,
            bridge_extension_path: None,
            worker_config_path: None,
            worktrees_dir: None,
            implement_flow_timeout: None,
            idle_notify_min_turn_secs: None,
            long_tool_threshold_secs: None,
            sanitizer_enabled: false,
            worktree_exclude_symlinks: vec!["target".to_string()],
            sandbox_mode: SandboxMode::Off,
            sandbox_writable_paths: Vec::new(),
            max_acceptance_fix_attempts: DEFAULT_MAX_ACCEPTANCE_FIX_ATTEMPTS,
        }
    }

    async fn queued_daemon(dir: &Path) -> (Daemon, Arc<HubLink>) {
        let repo = dir.join("repo");
        init_temp_repo(&repo);
        let config = single_project_config(dir, repo);
        let link = Arc::new(HubLink::new(config.hub_link_config()).expect("the WAL queue opens"));
        let daemon = Daemon::start(config).await.expect("the daemon assembles");
        (daemon, link)
    }

    fn queued_events(link: &Arc<HubLink>) -> Vec<panel_protocol::WorkerEventEnvelope> {
        let worker_id = link.config().worker_id.clone();
        let queue = link.queue();
        queue
            .pending(&worker_id, 128)
            .expect("the WAL queue is readable")
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn branch_exists(repo: &Path, branch: &str) -> bool {
        std::process::Command::new("git")
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(repo)
            .status()
            .expect("git runs")
            .success()
    }

    fn rich_proposal(tag: &str) -> ProposalBody {
        ProposalBody {
            understanding: format!("{tag} understanding"),
            architecture_changes: vec![format!("{tag} arch change")],
            interface_and_data_flow: format!("{tag} data flow"),
            ux_or_interaction_design: format!("{tag} ux design"),
            assumptions: vec![ProposalAssumption {
                statement: format!("{tag} assumption statement"),
                provenance: AssumptionProvenance::VerifiedInRepo,
            }],
            risks_and_mitigations: vec![RiskMitigation {
                risk: format!("{tag} risk item"),
                mitigation: format!("{tag} mitigation item"),
            }],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Medium,
                modules_touched: vec![format!("<REPO_ROOT>/crates/{tag}")],
                estimated_ticket_count: 3,
            },
        }
    }

    // -- Config & zero-dep TOML/JSON parser tests --------------------------

    #[test]
    fn a_missing_required_variable_names_itself_and_why_it_matters() {
        let temp = tempfile::tempdir().expect("temp dir");
        let error = DaemonConfig::from_lookup_in(temp.path().join(".panel"), env(&[]))
            .expect_err("nothing is configured");
        assert!(
            matches!(
                error,
                DaemonError::Config {
                    variable: REPO_ROOT_ENV,
                    ..
                }
            ),
            "the repository binding is checked first: {error}"
        );

        let error = DaemonConfig::from_lookup_in(
            temp.path().join(".panel"),
            env(&[(REPO_ROOT_ENV, "/repo"), (PROJECT_ID_ENV, "project-1")]),
        )
        .expect_err("the Hub URL is still missing");
        assert!(error.to_string().contains(HUB_URL_ENV), "{error}");

        let error = DaemonConfig::from_lookup_in(
            temp.path().join(".panel"),
            env(&[
                (REPO_ROOT_ENV, "/repo"),
                (HUB_URL_ENV, "https://hub.example.com"),
                (WORKER_ID_ENV, "work-wsl-01"),
                (NODE_TOKEN_ENV, "node-token"),
                (PROJECT_ID_ENV, "project-1"),
            ]),
        )
        .expect_err("the agent binary has no default");
        assert!(error.to_string().contains(PI_BINARY_ENV), "{error}");
    }

    #[test]
    fn the_configuration_derives_every_path_from_the_panel_directory() {
        let temp = tempfile::tempdir().expect("temp dir");
        let panel_dir = temp.path().join(".panel");
        let config = DaemonConfig::from_lookup_in(
            panel_dir.clone(),
            env(&[
                (REPO_ROOT_ENV, "/work/repo"),
                (HUB_URL_ENV, "https://hub.example.com"),
                (WORKER_ID_ENV, "work-wsl-01"),
                (NODE_TOKEN_ENV, "node-token"),
                (PROJECT_ID_ENV, "project-1"),
                (PI_BINARY_ENV, "/usr/local/bin/pi"),
                (HUB_CA_CERT_ENV, "/etc/ssl/corp.pem"),
                (IPC_PORT_ENV, "43117"),
                (
                    ACCEPTANCE_CMDS_ENV,
                    "cargo test --workspace, cargo clippy -D warnings",
                ),
            ]),
        )
        .expect("a fully configured daemon");

        assert_eq!(config.repo_root, PathBuf::from("/work/repo"));
        assert!(config.state_db_path().ends_with(".panel/worker-state.db"));
        assert!(config.ipc_token_path().ends_with(".panel/ipc.token"));
        assert_eq!(config.ipc_port, 43117);
        assert_eq!(
            config.max_concurrent_sessions,
            DEFAULT_MAX_CONCURRENT_SESSIONS
        );
        assert_eq!(
            config.global_acceptance_cmds,
            vec![
                "cargo test --workspace".to_string(),
                "cargo clippy -D warnings".to_string()
            ]
        );
        let link = config.hub_link_config();
        assert_eq!(link.hub_base_url, "https://hub.example.com");
        assert_eq!(
            link.custom_ca_cert_path,
            Some(PathBuf::from("/etc/ssl/corp.pem"))
        );
        assert_eq!(link.poll_timeout, crate::hub_link::DEFAULT_POLL_TIMEOUT);
        assert_eq!(config.target_branch, "main");

        let ipc = config.ipc_config().expect("the IPC config is derivable");
        assert_eq!(ipc.bind_addr.port(), 43117);
        assert_eq!(ipc.token_path, config.ipc_token_path());
    }

    #[test]
    fn env_parsing_validates_ipc_port_ignores_empty_optionals_and_parses_acceptance_cmds() {
        let temp = tempfile::tempdir().expect("temp dir");
        let panel_dir = temp.path().join(".panel");

        // Invalid PANEL_IPC_PORT fails fast instead of silently defaulting to 0.
        let err = DaemonConfig::from_lookup_in(
            panel_dir.clone(),
            env(&[
                (REPO_ROOT_ENV, "/work/repo"),
                (PROJECT_ID_ENV, "project-1"),
                (HUB_URL_ENV, "https://hub.example.com"),
                (WORKER_ID_ENV, "work-1"),
                (NODE_TOKEN_ENV, "tok"),
                (PI_BINARY_ENV, "/bin/true"),
                (IPC_PORT_ENV, "not-a-port"),
            ]),
        )
        .expect_err("invalid port must fail fast");
        assert!(
            matches!(
                err,
                DaemonError::Config {
                    variable: IPC_PORT_ENV,
                    ..
                }
            ),
            "unexpected error: {err}"
        );

        // Empty optional env vars are ignored cleanly.
        let cfg = DaemonConfig::from_lookup_in(
            panel_dir.clone(),
            env(&[
                (REPO_ROOT_ENV, "/work/repo"),
                (PROJECT_ID_ENV, "project-1"),
                (HUB_URL_ENV, "https://hub.example.com"),
                (WORKER_ID_ENV, "work-1"),
                (NODE_TOKEN_ENV, "tok"),
                (PI_BINARY_ENV, "/bin/true"),
                (HUB_CA_CERT_ENV, "   "),
                (IPC_PORT_ENV, ""),
                (TARGET_BRANCH_ENV, "  "),
                (BRIDGE_EXTENSION_ENV, ""),
                (MAX_CONCURRENT_SESSIONS_ENV, " "),
            ]),
        )
        .expect("empty optional env vars are ignored");
        assert_eq!(cfg.custom_ca_cert_path, None);
        assert_eq!(cfg.ipc_port, 0);
        assert_eq!(cfg.target_branch, "main");
        assert_eq!(cfg.max_concurrent_sessions, DEFAULT_MAX_CONCURRENT_SESSIONS);

        // JSON-array, `;;`, and newline acceptance commands preserve commas inside commands.
        assert_eq!(
            parse_acceptance_cmds(r#"["cargo test --features a,b", "pnpm test"]"#).unwrap(),
            vec![
                "cargo test --features a,b".to_string(),
                "pnpm test".to_string()
            ]
        );
        assert_eq!(
            parse_acceptance_cmds("cargo test --features a,b ;; cargo clippy -D warnings").unwrap(),
            vec![
                "cargo test --features a,b".to_string(),
                "cargo clippy -D warnings".to_string()
            ]
        );
        assert_eq!(
            parse_acceptance_cmds("cargo test --features a,b\npnpm -r test\n").unwrap(),
            vec![
                "cargo test --features a,b".to_string(),
                "pnpm -r test".to_string()
            ]
        );
        assert!(parse_acceptance_cmds("[not-json").is_err());
    }

    #[test]
    fn worker_toml_and_json_multi_project_configs_load_without_external_toml_crate() {
        let temp = tempfile::tempdir().expect("temp dir");
        let panel_dir = temp.path().join(".panel");
        std::fs::create_dir_all(&panel_dir).expect("panel dir");

        let repo_a = temp.path().join("repo-a");
        let repo_b = temp.path().join("repo-b");
        std::fs::create_dir_all(&repo_a).expect("repo-a");
        std::fs::create_dir_all(&repo_b).expect("repo-b");
        let bridge = temp.path().join("bridge.ts");
        std::fs::write(&bridge, "export default function() {}\n").expect("bridge");

        let toml_path = panel_dir.join("worker.toml");
        std::fs::write(
            &toml_path,
            format!(
                "# Multi-project worker configuration\n\
                 hub_base_url = \"https://hub.example.com\"\n\
                 worker_id = \"work-multi-01\"\n\
                 node_token = \"node_secret\"\n\
                 pi_binary_path = \"/usr/local/bin/pi\"\n\
                 max_concurrent_sessions = 6 # override default 4\n\
                 bridge_extension = \"{}\"\n\
                 \n\
                 [[projects]]\n\
                 project_id = \"project_alpha\"\n\
                 name = \"Alpha Service\"\n\
                 repo_root = \"{}\"\n\
                 target_branch = \"main\"\n\
                 acceptance_cmds = [\n\
                   \"cargo test --features a,b\", # inline comment\n\
                   'cargo clippy -- -D warnings',\n\
                 ]\n\
                 \n\
                 [[projects]]\n\
                 project_id = \"project_beta\"\n\
                 name = \"Beta Web\"\n\
                 repo_root = \"{}\"\n\
                 target_branch = \"develop\"\n\
                 acceptance_cmds = [\"pnpm test\"]\n",
                bridge.display(),
                repo_a.display(),
                repo_b.display()
            ),
        )
        .expect("write worker.toml");

        // Auto-discovers `<panel_dir>/worker.toml` when no single-project env vars are set, and
        // `PANEL_MAX_CONCURRENT_SESSIONS` overrides the file value.
        let cfg = DaemonConfig::from_lookup_in(
            panel_dir.clone(),
            env(&[(MAX_CONCURRENT_SESSIONS_ENV, "3")]),
        )
        .expect("worker.toml loads cleanly");
        assert_eq!(cfg.hub_base_url, "https://hub.example.com");
        assert_eq!(cfg.worker_id, "work-multi-01");
        assert_eq!(cfg.max_concurrent_sessions, 3);
        assert_eq!(cfg.projects.len(), 2);
        assert_eq!(cfg.projects[0].project_id, "project_alpha");
        assert_eq!(cfg.projects[0].name, "Alpha Service");
        assert_eq!(
            cfg.projects[0].acceptance_cmds,
            vec![
                "cargo test --features a,b".to_string(),
                "cargo clippy -- -D warnings".to_string()
            ]
        );
        assert_eq!(cfg.projects[1].project_id, "project_beta");
        assert_eq!(cfg.projects[1].target_branch, "develop");
        assert_eq!(
            cfg.bridge_extension_path,
            Some(std::fs::canonicalize(&bridge).unwrap())
        );

        // `.json` config via `PANEL_WORKER_CONFIG` is supported as well.
        let json_path = temp.path().join("worker.json");
        std::fs::write(
            &json_path,
            serde_json::json!({
                "hub_base_url": "https://hub.json.example",
                "worker_id": "work-json-01",
                "node_token": "tok_json",
                "pi_binary_path": "/bin/true",
                "max_concurrent_sessions": 2,
                "projects": [
                    {
                        "project_id": "proj-json-1",
                        "name": "JSON Repo",
                        "repo_root": repo_a,
                        "target_branch": "trunk",
                        "acceptance_cmds": ["true"]
                    }
                ]
            })
            .to_string(),
        )
        .expect("write worker.json");

        let json_cfg = DaemonConfig::from_lookup_in(
            panel_dir.clone(),
            env(&[(WORKER_CONFIG_ENV, json_path.to_str().unwrap())]),
        )
        .expect("worker.json loads cleanly");
        assert_eq!(json_cfg.max_concurrent_sessions, 2);
        assert_eq!(json_cfg.projects.len(), 1);
        assert_eq!(json_cfg.projects[0].target_branch, "trunk");

        // Explicit missing `PANEL_BRIDGE_EXTENSION` fails cleanly.
        let missing_ext = DaemonConfig::from_lookup_in(
            panel_dir,
            env(&[
                (WORKER_CONFIG_ENV, json_path.to_str().unwrap()),
                (BRIDGE_EXTENSION_ENV, "/nonexistent/pi-panel-bridge.ts"),
            ]),
        )
        .expect_err("explicit missing bridge extension must fail cleanly");
        assert!(
            matches!(missing_ext, DaemonError::BridgeExtensionMissing { .. }),
            "unexpected: {missing_ext}"
        );
    }

    #[test]
    fn sanitizer_uses_real_home_and_canonicalizes_repo_root() {
        let temp = tempfile::tempdir().expect("temp dir");
        let real_repo = temp.path().join("nested").join("deep").join("repo");
        std::fs::create_dir_all(&real_repo).expect("real repo");
        let link_repo = temp.path().join("repo-link");
        std::os::unix::fs::symlink(&real_repo, &link_repo).expect("symlink");

        let config = single_project_config(temp.path(), link_repo.clone());
        let sanitizer = config.sanitizer();
        assert_eq!(
            sanitizer.config().repo_root,
            std::fs::canonicalize(&real_repo).unwrap(),
            "repo_root is canonicalized"
        );
        // home_dir must NOT be `repo_root.parent()` (`nested/deep`).
        assert_ne!(
            sanitizer.config().home_dir,
            real_repo.parent().unwrap().to_path_buf(),
            "home_dir must use real $HOME / panel_dir.parent(), never repo_root.parent()"
        );
    }

    #[test]
    fn the_stage2_prompts_use_l1_tools_and_carry_all_proposal_fields() {
        let brief = RequirementBrief {
            project_id: "project-1".to_string(),
            brief_id: "brief-7".to_string(),
            title: "Stage 2 dual proposal".to_string(),
            goal: "deliver the blind proposal pipeline".to_string(),
            target_modules: vec!["<REPO_ROOT>/crates/panel-hub".to_string()],
            constraints: vec!["no private source leaves the work PC".to_string()],
            fast_track: false,
            created_at_ms: 1_732_000_000_000,
        };
        let worker_prop = rich_proposal("worker");
        let mcp_prop = rich_proposal("mcp");
        let head = "abcdef0123456789abcdef0123456789abcdef01";

        let explore = stage2_explore_prompt(&brief, 2, head, 1, None);
        assert!(explore.contains("project-1"));
        assert!(explore.contains("brief-7"));
        assert!(explore.contains("round 2"));
        assert!(explore.contains(head));
        assert!(explore.contains("git_ro_query"));
        assert!(explore.contains("submit_stage2_explore"));
        assert!(
            !explore.contains("/ipc/v1/"),
            "explore prompt must never instruct raw HTTP POST: {explore}"
        );

        // Standard dual-proposal compare carries all 7 fields for BOTH proposals plus grill ledger & draft.
        let compared =
            stage2_compare_prompt(&brief, 2, head, &worker_prop, Some(&mcp_prop), None, None);
        assert!(compared.contains("project-1"));
        assert!(compared.contains("brief-7"));
        assert!(compared.contains(head));
        assert!(compared.contains("<REPO_ROOT>/crates/panel-hub"));
        assert!(compared.contains("no private source leaves the work PC"));
        assert!(compared.contains("git_ro_query"));
        assert!(compared.contains("submit_stage2_compare"));
        assert!(!compared.contains("/ipc/v1/"));
        for needle in [
            "worker understanding",
            "worker arch change",
            "worker data flow",
            "worker ux design",
            "worker assumption statement",
            "worker risk item",
            "worker mitigation item",
            "<REPO_ROOT>/crates/worker",
            "mcp understanding",
            "mcp arch change",
            "mcp data flow",
            "mcp ux design",
            "mcp assumption statement",
            "mcp risk item",
            "mcp mitigation item",
            "<REPO_ROOT>/crates/mcp",
        ] {
            assert!(
                compared.contains(needle),
                "compare prompt missing `{needle}`:\n{compared}"
            );
        }

        // Degraded single-proposal (fast_track == false && mcp_proposal == None).
        let degraded = stage2_compare_prompt(&brief, 2, head, &worker_prop, None, None, None);
        assert!(degraded.contains("degraded_single_proposal: true"));
        assert!(degraded.contains("fast_track: false"));

        // Fast-track (fast_track == true && mcp_proposal == None).
        let mut fast_brief = brief;
        fast_brief.fast_track = true;
        let fast = stage2_compare_prompt(&fast_brief, 1, head, &worker_prop, None, None, None);
        assert!(fast.contains("fast_track: true"));
        assert!(fast.contains("degraded_single_proposal: false"));

        // With grill_ledger and domain_doc_draft -> both injected cleanly into compare prompt.
        let ledger = Stage2GrillLedger {
            exposed_files: vec!["<REPO_ROOT>/crates/alpha/src/lib.rs".to_string()],
            qa_history: vec![panel_protocol::Stage2GrillQaEntry {
                grill_round: 1,
                question_id: "gq-1".to_string(),
                question: "Keep async?".to_string(),
                options: vec!["Yes".to_string(), "No".to_string()],
                answer: Some("Yes".to_string()),
            }],
            commander_notes: vec!["Reuse existing helper".to_string()],
        };
        let draft = DomainDocDraft {
            glossary_updates: vec![panel_protocol::GlossaryEntryDraft {
                term: "IntegrationWorktree".to_string(),
                section: Some("Stage 3".to_string()),
                definition: "Isolated integration checkout".to_string(),
            }],
            adr_drafts: vec![],
        };
        let with_ctx = stage2_compare_prompt(
            &fast_brief,
            1,
            head,
            &worker_prop,
            None,
            Some(&ledger),
            Some(&draft),
        );
        assert!(with_ctx.contains("Keep async?"));
        assert!(with_ctx.contains("Reuse existing helper"));
        assert!(with_ctx.contains("IntegrationWorktree"));
    }

    // -- SessionRegistry & live steering tests -----------------------------

    #[test]
    fn the_session_registry_tracks_and_aborts_exactly_one_session() {
        let registry = SessionRegistry::default();
        assert!(registry.running().is_empty());
        assert!(!registry.abort("stage2-explore-brief-7-r1"));

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let handle = runtime.spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        });
        registry.track("stage2-explore-brief-7-r1", handle);
        assert_eq!(
            registry.running(),
            vec!["stage2-explore-brief-7-r1".to_string()]
        );
        assert!(registry.abort("stage2-explore-brief-7-r1"));
        assert!(registry.running().is_empty());
    }

    #[tokio::test]
    async fn only_a_live_task_counts_as_a_running_session() {
        let registry = SessionRegistry::default();
        assert!(!registry.is_running("stage3-brief-7-T1"));

        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let live = tokio::spawn(async move {
            let _ = held.await;
        });
        registry.track("stage3-brief-7-T1", live);
        assert!(registry.is_running("stage3-brief-7-T1"));

        let ended = tokio::spawn(async {});
        for _ in 0..1_000 {
            if ended.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        registry.track("stage3-brief-7-T2", ended);
        assert!(!registry.is_running("stage3-brief-7-T2"));
        assert_eq!(registry.running(), vec!["stage3-brief-7-T1".to_string()]);
        drop(release);
    }

    /// Minimal managed session that records `send_prompt` payloads and can be switched to
    /// fail the stdin write, to cover the live / absent / failing paths of
    /// [`SessionRegistry::send_prompt`].
    struct PromptRecordingSession {
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl ManagedAgentSession for PromptRecordingSession {
        async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(DriverError::StdinClosed);
            }
            self.prompts.lock().unwrap().push(message.to_string());
            Ok(())
        }

        async fn inject_feedback(&mut self, _message: &str) -> Result<(), DriverError> {
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<crate::drivers::AgentTelemetryEvent> {
            let (_sender, receiver) = broadcast::channel(1);
            receiver
        }
    }

    #[tokio::test]
    async fn send_prompt_wakes_a_live_session_and_reports_absence_or_write_failure() {
        let registry = SessionRegistry::default();

        // No live handle: Ok(false), the Cold Resume path takes over.
        assert!(matches!(
            registry.send_prompt("implement-flow-brief-x", "wake").await,
            Ok(false)
        ));

        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let session = Arc::new(tokio::sync::Mutex::new(Box::new(PromptRecordingSession {
            prompts: Arc::clone(&prompts),
            fail: Arc::clone(&fail),
        })
            as Box<dyn ManagedAgentSession>));
        registry.attach_live_session("implement-flow-brief-x", Arc::clone(&session));

        registry
            .send_prompt("implement-flow-brief-x", "resume: approved")
            .await
            .expect("send_prompt must succeed on a live session");
        assert_eq!(*prompts.lock().unwrap(), vec!["resume: approved"]);

        // Stdin write failure: Err, registry still reports the live attachment.
        fail.store(true, Ordering::SeqCst);
        assert!(matches!(
            registry.send_prompt("implement-flow-brief-x", "wake").await,
            Err(DriverError::StdinClosed)
        ));

        // Detached (session exited): back to Ok(false).
        registry.detach_live_session("implement-flow-brief-x");
        assert!(matches!(
            registry.send_prompt("implement-flow-brief-x", "wake").await,
            Ok(false)
        ));
    }

    // -- Scripted driver for daemon-level concurrency, steering & dedupe ---

    struct HoldingDriver {
        spawn_count: AtomicUsize,
        active_count: AtomicUsize,
        max_active_seen: AtomicUsize,
        feedback_received: Mutex<Vec<(String, String)>>,
        channels: Mutex<
            Vec<(
                String,
                broadcast::Sender<crate::drivers::AgentTelemetryEvent>,
            )>,
        >,
        spawned_notify: Notify,
    }

    impl HoldingDriver {
        fn new() -> Self {
            Self {
                spawn_count: AtomicUsize::new(0),
                active_count: AtomicUsize::new(0),
                max_active_seen: AtomicUsize::new(0),
                feedback_received: Mutex::new(Vec::new()),
                channels: Mutex::new(Vec::new()),
                spawned_notify: Notify::new(),
            }
        }

        fn end_all(&self) {
            for (session_id, tx) in self.channels.lock().unwrap().drain(..) {
                // Real pi end-of-run sequence (`agent_end` -> `agent_settled` -> driver-synthesized
                // process exit), so managed-session supervisors that key on `SessionSettled` and
                // `ProcessExited` finish their runs.
                let _ = tx.send(crate::drivers::AgentTelemetryEvent::SessionEnded {
                    session_id: session_id.clone(),
                    will_retry: false,
                    last_assistant_message: None,
                });
                let _ = tx.send(crate::drivers::AgentTelemetryEvent::SessionSettled {
                    session_id: session_id.clone(),
                    aborted: false,
                });
                let _ = tx.send(crate::drivers::AgentTelemetryEvent::ProcessExited { session_id });
            }
        }
    }

    struct HoldingSession {
        session_id: String,
        driver: Arc<HoldingDriver>,
        events: broadcast::Sender<crate::drivers::AgentTelemetryEvent>,
    }

    impl Drop for HoldingSession {
        fn drop(&mut self) {
            self.driver.active_count.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl AgentDriver for HoldingDriver {
        async fn spawn(
            &self,
            _cfg: crate::drivers::SpawnConfig,
        ) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
            unreachable!("use Arc<HoldingDriver> wrapper")
        }
    }

    struct ArcHoldingDriver(Arc<HoldingDriver>);

    #[async_trait]
    impl AgentDriver for ArcHoldingDriver {
        async fn spawn(
            &self,
            cfg: crate::drivers::SpawnConfig,
        ) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
            self.0.spawn_count.fetch_add(1, Ordering::SeqCst);
            let now_active = self.0.active_count.fetch_add(1, Ordering::SeqCst) + 1;
            self.0
                .max_active_seen
                .fetch_max(now_active, Ordering::SeqCst);
            self.0.spawned_notify.notify_waiters();
            let (events, _) = broadcast::channel(16);
            self.0
                .channels
                .lock()
                .unwrap()
                .push((cfg.session_id.clone(), events.clone()));
            Ok(Box::new(HoldingSession {
                session_id: cfg.session_id,
                driver: Arc::clone(&self.0),
                events,
            }))
        }
    }

    #[async_trait]
    impl ManagedAgentSession for HoldingSession {
        async fn send_prompt(&mut self, _message: &str) -> Result<(), DriverError> {
            let _ = self
                .events
                .send(crate::drivers::AgentTelemetryEvent::SessionStarted {
                    session_id: self.session_id.clone(),
                });
            Ok(())
        }

        async fn inject_feedback(&mut self, message: &str) -> Result<(), DriverError> {
            self.driver
                .feedback_received
                .lock()
                .unwrap()
                .push((self.session_id.clone(), message.to_string()));
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            let _ = self
                .events
                .send(crate::drivers::AgentTelemetryEvent::SessionEnded {
                    session_id: self.session_id.clone(),
                    will_retry: false,
                    last_assistant_message: None,
                });
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<crate::drivers::AgentTelemetryEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn live_inject_feedback_steers_running_session_and_stage2_dedupes_redelivery() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);
        let head = git_stdout(&repo, &["rev-parse", "HEAD"]);
        let config = single_project_config(dir.path(), repo);

        let driver = Arc::new(HoldingDriver::new());
        let daemon =
            Daemon::start_with_driver(config, Arc::new(ArcHoldingDriver(Arc::clone(&driver))))
                .await
                .expect("daemon starts");

        let explore_cmd = || {
            HubCommand::DispatchExplore(panel_protocol::DispatchExploreCommand {
                brief: RequirementBrief {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-dedupe".to_string(),
                    title: "Dedupe test".to_string(),
                    goal: "verify stage 2 dedupe and live steering".to_string(),
                    target_modules: vec![],
                    constraints: vec![],
                    fast_track: false,
                    created_at_ms: 1_732_000_000_000,
                },
                proposal_round: 1,
                head_commit_sha: head.clone(),
                grill_round: 1,
                grill_ledger: None,
            })
        };

        daemon.execute(explore_cmd()).await;
        // Wait until the live session is spawned and attached.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while driver.spawn_count.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "session never spawned"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Let the runner attach the live session handle.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Re-delivering the exact same Stage 2 command must NOT spawn a duplicate runner.
        daemon.execute(explore_cmd()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            driver.spawn_count.load(Ordering::SeqCst),
            1,
            "duplicate Stage 2 directive must not spawn a second runner"
        );

        // `HubLink` must track this live managed session for `ReconcileSnapshot`.
        let session_id = "stage2-explore-brief-dedupe-r1";
        assert!(
            daemon
                .hub_link()
                .active_sessions()
                .iter()
                .any(|s| s.session_id == session_id),
            "HubLink must track active Stage 2 session"
        );

        // `HubCommand::InjectFeedback` steers the live session directly via `inject_feedback`.
        daemon
            .execute(HubCommand::InjectFeedback(
                panel_protocol::InjectFeedbackCommand {
                    session_id: session_id.to_string(),
                    message: "focus on error handling".to_string(),
                },
            ))
            .await;
        assert_eq!(
            driver.feedback_received.lock().unwrap().as_slice(),
            &[(
                session_id.to_string(),
                "focus on error handling".to_string()
            )]
        );

        // Aborting cleans up both `SessionRegistry` and `HubLink`.
        daemon
            .execute(HubCommand::AbortSession(
                panel_protocol::AbortSessionCommand {
                    session_id: session_id.to_string(),
                    reason: "done".to_string(),
                },
            ))
            .await;
        assert!(daemon.running_sessions().is_empty());
        assert!(daemon.hub_link().active_sessions().is_empty());

        // Steering an already-exited session logs cleanly without failing.
        daemon
            .execute(HubCommand::InjectFeedback(
                panel_protocol::InjectFeedbackCommand {
                    session_id: session_id.to_string(),
                    message: "too late".to_string(),
                },
            ))
            .await;
    }

    #[tokio::test]
    async fn global_concurrency_cap_queues_excess_sessions_locally() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);
        let head = git_stdout(&repo, &["rev-parse", "HEAD"]);
        let mut config = single_project_config(dir.path(), repo);
        config.max_concurrent_sessions = 2;

        let driver = Arc::new(HoldingDriver::new());
        let daemon =
            Daemon::start_with_driver(config, Arc::new(ArcHoldingDriver(Arc::clone(&driver))))
                .await
                .expect("daemon starts");

        for brief_idx in 1..=4 {
            daemon
                .execute(HubCommand::DispatchExplore(
                    panel_protocol::DispatchExploreCommand {
                        brief: RequirementBrief {
                            project_id: "project-7".to_string(),
                            brief_id: format!("brief-cap-{brief_idx}"),
                            title: "Cap test".to_string(),
                            goal: "test global concurrency cap".to_string(),
                            target_modules: vec![],
                            constraints: vec![],
                            fast_track: false,
                            created_at_ms: 1_732_000_000_000,
                        },
                        proposal_round: 1,
                        head_commit_sha: head.clone(),
                        grill_round: 1,
                        grill_ledger: None,
                    },
                ))
                .await;
        }

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            driver.spawn_count.load(Ordering::SeqCst),
            2,
            "at most max_concurrent_sessions (2) should spawn while earlier sessions hold permits"
        );
        assert!(
            driver.max_active_seen.load(Ordering::SeqCst) <= 2,
            "active concurrency never exceeds cap"
        );

        // Aborting one active session releases its permit so a queued 3rd session starts.
        daemon
            .execute(HubCommand::AbortSession(
                panel_protocol::AbortSessionCommand {
                    session_id: "stage2-explore-brief-cap-1-r1".to_string(),
                    reason: "free slot".to_string(),
                },
            ))
            .await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while driver.spawn_count.load(Ordering::SeqCst) < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "queued session never acquired the freed semaphore permit"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(driver.max_active_seen.load(Ordering::SeqCst) <= 2);

        let _ = daemon.sessions.abort_all();
    }

    #[tokio::test]
    async fn multi_project_sync_routing_and_reload_never_leak_repo_root() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo_a = dir.path().join("repo-a");
        let repo_b = dir.path().join("repo-b");
        let repo_c = dir.path().join("repo-c");
        init_temp_repo(&repo_a);
        init_temp_repo(&repo_b);
        init_temp_repo(&repo_c);

        let config_path = dir.path().join(".panel").join("worker.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).expect("panel dir");
        std::fs::write(
            &config_path,
            format!(
                "hub_base_url = \"https://hub.invalid\"\n\
                 worker_id = \"work-multi-01\"\n\
                 node_token = \"node-token\"\n\
                 pi_binary_path = \"/bin/true\"\n\
                 \n\
                 [[projects]]\n\
                 project_id = \"proj-a\"\n\
                 name = \"Alpha\"\n\
                 repo_root = \"{}\"\n\
                 target_branch = \"main\"\n\
                 \n\
                 [[projects]]\n\
                 project_id = \"proj-b\"\n\
                 name = \"Beta\"\n\
                 repo_root = \"{}\"\n\
                 target_branch = \"develop\"\n",
                repo_a.display(),
                repo_b.display()
            ),
        )
        .expect("write worker.toml");

        let config = DaemonConfig::from_lookup_in(
            dir.path().join(".panel"),
            env(&[(WORKER_CONFIG_ENV, config_path.to_str().unwrap())]),
        )
        .expect("config loads");
        let link = Arc::new(HubLink::new(config.hub_link_config()).expect("wal opens"));
        let daemon = Daemon::start(config).await.expect("daemon starts");

        let synced = daemon.emit_project_sync();
        assert_eq!(synced.len(), 2);
        let events = queued_events(&link);
        let sync_json = serde_json::to_string(&events[0].event).expect("json");
        assert!(sync_json.contains("proj-a") && sync_json.contains("proj-b"));
        assert!(
            !sync_json.contains(repo_a.to_str().unwrap())
                && !sync_json.contains(repo_b.to_str().unwrap()),
            "ProjectSync must never contain local repo_root: {sync_json}"
        );

        // Route `ScanBaseline` to `proj-b` specifically.
        daemon
            .execute(HubCommand::ScanBaseline(
                panel_protocol::ScanBaselineCommand {
                    project_id: "proj-b".to_string(),
                },
            ))
            .await;
        let events = queued_events(&link);
        assert!(
            events.iter().any(|env| matches!(
                &env.event,
                WorkerEvent::BaselineScanned(b) if b.facts.project_id == "proj-b"
            )),
            "proj-b baseline was scanned and queued: {events:?}"
        );

        // Hot-reload after adding `proj-c` to `worker.toml`.
        std::fs::write(
            &config_path,
            format!(
                "hub_base_url = \"https://hub.invalid\"\n\
                 worker_id = \"work-multi-01\"\n\
                 node_token = \"node-token\"\n\
                 pi_binary_path = \"/bin/true\"\n\
                 \n\
                 [[projects]]\n\
                 project_id = \"proj-a\"\n\
                 name = \"Alpha\"\n\
                 repo_root = \"{}\"\n\
                 target_branch = \"main\"\n\
                 \n\
                 [[projects]]\n\
                 project_id = \"proj-c\"\n\
                 name = \"Gamma\"\n\
                 repo_root = \"{}\"\n\
                 target_branch = \"release\"\n",
                repo_a.display(),
                repo_c.display()
            ),
        )
        .expect("update worker.toml");

        let reloaded = daemon.reload_projects().await.expect("reload succeeds");
        assert_eq!(
            reloaded
                .iter()
                .map(|p| p.project_id.as_str())
                .collect::<Vec<_>>(),
            vec!["proj-a", "proj-c"]
        );
    }

    #[tokio::test]
    async fn apply_reconcile_aborts_orphans_and_dispatches_reenqueued_commands() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let orphan = tokio::spawn(async move {
            let _ = rx.await;
        });
        daemon.sessions.track("orphan-session-1", orphan);
        daemon.hub_link().track_session(ActiveSessionReport {
            session_id: "orphan-session-1".to_string(),
            scope: SessionScope::ManagedStage2,
            brief_id: Some("b-orphan".to_string()),
            proposal_round: Some(1),
            ticket_id: None,
            state: AgentRunState::Running,
            started_at_ms: 1_732_000_000_000,
        });

        daemon
            .apply_reconcile(ReconcileDirective {
                worker_id: "work-wsl-01".to_string(),
                abort_session_ids: vec!["orphan-session-1".to_string()],
                keep_waiting_cmd_ids: vec![],
                reenqueue_commands: vec![HubCommandEnvelope {
                    cmd_id: "cmd_reconciled_scan".to_string(),
                    worker_id: "work-wsl-01".to_string(),
                    seq_id: 9,
                    issued_at_ms: 1_732_000_000_000,
                    command: HubCommand::ScanBaseline(panel_protocol::ScanBaselineCommand {
                        project_id: "project-7".to_string(),
                    }),
                }],
                last_ack_seq_id: Some(0),
                replayed_seq_ids: vec![],
                retained_briefs_by_project: Default::default(),
                decided_at_ms: 1_732_000_000_000,
            })
            .await;

        assert!(daemon.running_sessions().is_empty());
        assert!(daemon.hub_link().active_sessions().is_empty());
        assert_eq!(
            daemon.hub_link().pending_acks(),
            vec!["cmd_reconciled_scan".to_string()]
        );
        assert!(queued_events(&link)
            .iter()
            .any(|e| matches!(e.event, WorkerEvent::BaselineScanned(_))));
    }

    #[tokio::test]
    async fn wsl_mount_warning_converts_and_sanitizes_to_worker_event() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        let warning = crate::worktree_mgr::detect_wsl_mnt_path(Path::new("/mnt/c/Users/dev/repo"))
            .expect("WSL warning fires on /mnt/c");
        let sanitizer = Sanitizer::new(
            SanitizerConfig::new("/mnt/c/Users/dev/repo", "/home/dev").with_enabled(true),
        );
        daemon.emit_with_sanitizer(&sanitizer, wsl_warning_event(&warning));

        let events = queued_events(&link);
        assert!(
            events.iter().any(|env| matches!(
                &env.event,
                WorkerEvent::WslMountWarning(ev)
                    if ev.code == crate::worktree_mgr::WSL_MNT_WARNING_CODE
                        && ev.repo_path == "<REPO_ROOT>"
                        && ev.mount_root == "/mnt/c"
                        && ev.drive_letter == "c"
            )),
            "WslMountWarning event must be queued and sanitized: {events:?}"
        );
    }

    // -- Existing dispatch, Stage 4, and clean shutdown tests --------------

    #[tokio::test]
    async fn a_scan_baseline_directive_queues_the_sanitized_facts() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        let envelope = HubCommandEnvelope {
            cmd_id: "cmd_scan".to_string(),
            worker_id: "work-wsl-01".to_string(),
            seq_id: 1,
            issued_at_ms: 1_732_000_000_000,
            command: HubCommand::ScanBaseline(panel_protocol::ScanBaselineCommand {
                project_id: "project-7".to_string(),
            }),
        };
        daemon.dispatch(envelope).await;

        let pending = queued_events(&link);
        assert_eq!(pending.len(), 1, "one event is queued: {pending:?}");
        let panel_protocol::WorkerEvent::BaselineScanned(event) = &pending[0].event else {
            panic!("expected BaselineScanned, got {:?}", pending[0].event);
        };
        assert_eq!(event.facts.project_id, "project-7");
        assert!(!event.facts.head_commit_sha.is_empty());
        for module in &event.facts.module_topology {
            assert!(!module.path.contains(dir.path().to_str().expect("utf-8")));
        }
        assert_eq!(link.state(), crate::hub_link::HubLinkState::Connecting);
    }

    #[tokio::test]
    async fn a_scan_baseline_for_another_project_is_ignored() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd_other".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 1,
                issued_at_ms: 1_732_000_000_000,
                command: HubCommand::ScanBaseline(panel_protocol::ScanBaselineCommand {
                    project_id: "project-other".to_string(),
                }),
            })
            .await;

        assert!(queued_events(&link).is_empty());
    }

    /// Proves that `Daemon::run` emits `ProjectSync` + `BaselineScanned`, aborts all active
    /// `SessionRegistry` tasks on shutdown, AND actually shuts down the loopback IPC listener
    /// (verifying that the old broken `Arc::try_unwrap` bug is gone).
    #[tokio::test]
    async fn the_daemon_runs_the_link_and_cleanly_shuts_down_ipc_and_active_sessions() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;
        let ipc_base_url = daemon.ipc().base_url();
        let ipc_token = daemon.ipc().token().to_string();

        // Confirm the loopback IPC server accepts authenticated requests before shutdown.
        let client = reqwest::Client::new();
        let heartbeat = |seq_id: u64| {
            panel_protocol::LocalIpcRequest::UnmanagedHeartbeat(
                panel_protocol::UnmanagedHeartbeatRequest {
                    session_id: "shutdown-probe-session".to_string(),
                    agent_kind: None,
                    pid: None,
                    seq_id,
                    state: AgentRunState::Running,
                    active_tool: None,
                    tool_call_id: None,
                    tool_started_at_ms: None,
                    last_turn_duration_ms: None,
                    turn_summary: None,
                    cwd: None,
                    session_label: None,
                    agent_session_id: None,
                    reported_at_ms: 1_732_000_000_000,
                },
            )
        };
        let before = client
            .post(format!("{ipc_base_url}/ipc/v1/unmanaged/heartbeat"))
            .header(crate::local_ipc::IPC_TOKEN_HEADER, &ipc_token)
            .json(&heartbeat(1))
            .send()
            .await
            .expect("IPC server answers before shutdown");
        assert_eq!(before.status(), reqwest::StatusCode::OK);

        // Register a live session task to verify shutdown aborts it.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let live_task = tokio::spawn(async move {
            let _ = rx.await;
        });
        daemon.sessions.track("stage3-brief-shutdown-T1", live_task);

        let started = std::time::Instant::now();
        let stopped = tokio::time::timeout(
            Duration::from_secs(20),
            daemon.run(async {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }),
        )
        .await;
        assert!(stopped.is_ok(), "the daemon stops on shutdown signal");
        assert!(started.elapsed() >= Duration::from_millis(200));

        // The live session task was aborted (its receiver dropped).
        assert!(
            tx.is_closed(),
            "shutdown must abort every active SessionRegistry task"
        );

        // The loopback IPC server shut down (`ipc.shutdown().await` ran): either the port refuses
        // connections, or (if another parallel test immediately recycled the ephemeral port) our
        // unique 256-bit token is no longer accepted.
        let after = client
            .post(format!("{ipc_base_url}/ipc/v1/unmanaged/heartbeat"))
            .header(crate::local_ipc::IPC_TOKEN_HEADER, &ipc_token)
            .json(&heartbeat(2))
            .send()
            .await;
        match after {
            Err(_) => {}
            Ok(response) => assert_ne!(
                response.status(),
                reqwest::StatusCode::OK,
                "this daemon's IPC server at {ipc_base_url} must not still answer 200 after Daemon::run returns"
            ),
        }

        let queued = queued_events(&link);
        assert!(
            queued
                .iter()
                .any(|envelope| matches!(envelope.event, WorkerEvent::ProjectSync(_))),
            "startup ProjectSync is queued: {queued:?}"
        );
        assert!(
            queued
                .iter()
                .any(|envelope| matches!(envelope.event, WorkerEvent::BaselineScanned(_))),
            "startup BaselineScanned is queued: {queued:?}"
        );
    }

    #[tokio::test]
    async fn a_directive_is_acked_only_after_its_work_is_done() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        daemon
            .execute(HubCommand::ScanBaseline(
                panel_protocol::ScanBaselineCommand {
                    project_id: "project-7".to_string(),
                },
            ))
            .await;
        assert!(daemon.hub_link().pending_acks().is_empty());
        assert_eq!(queued_events(&link).len(), 1);

        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd_scan".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 1,
                issued_at_ms: 1_732_000_000_000,
                command: HubCommand::ScanBaseline(panel_protocol::ScanBaselineCommand {
                    project_id: "project-7".to_string(),
                }),
            })
            .await;
        assert_eq!(
            daemon.hub_link().pending_acks(),
            vec!["cmd_scan".to_string()]
        );

        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd_other".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 2,
                issued_at_ms: 1_732_000_001_000,
                command: HubCommand::ScanBaseline(panel_protocol::ScanBaselineCommand {
                    project_id: "project-other".to_string(),
                }),
            })
            .await;
        assert_eq!(
            daemon.hub_link().pending_acks(),
            vec!["cmd_scan".to_string(), "cmd_other".to_string()]
        );
    }

    #[tokio::test]
    async fn an_abort_directive_for_an_unknown_session_is_survivable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;

        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd_abort".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 1,
                issued_at_ms: 1_732_000_000_000,
                command: HubCommand::AbortSession(panel_protocol::AbortSessionCommand {
                    session_id: "stage2-explore-brief-7-r1".to_string(),
                    reason: "superseded by round 2".to_string(),
                }),
            })
            .await;

        assert!(daemon.running_sessions().is_empty());
    }

    #[tokio::test]
    async fn run_spec_query_emits_spec_query_answered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);

        // Mock `pi` binary for SpecQueryRunner (`--print --no-session --tools ... <prompt>`).
        let mock_pi = dir.path().join("mock-pi");
        std::fs::write(
            &mock_pi,
            format!(
                "#!/bin/sh\necho \"Summary for {}/.scratch/brief-q/spec.md\"\n",
                repo.display()
            ),
        )
        .expect("write mock-pi");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&mock_pi).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&mock_pi, perms).unwrap();
        }

        let config = DaemonConfig::from_lookup_in(
            dir.path().join(".panel"),
            env(&[
                (HUB_URL_ENV, "https://hub.invalid"),
                (WORKER_ID_ENV, "work-sq"),
                (NODE_TOKEN_ENV, "tok"),
                (PROJECT_ID_ENV, "proj-sq"),
                (REPO_ROOT_ENV, repo.to_str().unwrap()),
                (PI_BINARY_ENV, mock_pi.to_str().unwrap()),
                (SANDBOX_MODE_ENV, "off"),
            ]),
        )
        .expect("config");
        let link = Arc::new(HubLink::new(config.hub_link_config()).expect("wal"));
        let daemon = Daemon::start(config).await.expect("daemon");

        daemon
            .execute(HubCommand::RunSpecQuery(
                panel_protocol::RunSpecQueryCommand {
                    project_id: "proj-sq".to_string(),
                    query_id: "q-1".to_string(),
                    request: panel_protocol::SpecQueryRequest {
                        brief_id: "brief-q".to_string(),
                        proposal_round: Some(1),
                        question: "Summarize the spec".to_string(),
                    },
                },
            ))
            .await;

        let events = queued_events(&link);
        assert!(events.iter().any(|ev| matches!(
            &ev.event,
            WorkerEvent::SpecQueryAnswered(ans)
                if ans.project_id == "proj-sq"
                    && ans.result.query_id == "q-1"
                    && ans.result.answer.contains("<REPO_ROOT>/.scratch/brief-q/spec.md")
        )));
    }

    #[tokio::test]
    async fn run_spec_query_failure_emits_error_result_event() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        daemon
            .execute(HubCommand::RunSpecQuery(
                panel_protocol::RunSpecQueryCommand {
                    project_id: "project-7".to_string(),
                    query_id: "q-err".to_string(),
                    request: panel_protocol::SpecQueryRequest {
                        brief_id: "brief-q".to_string(),
                        proposal_round: Some(1),
                        question: "Summarize".to_string(),
                    },
                },
            ))
            .await;

        assert!(queued_events(&link).iter().any(|ev| matches!(
            &ev.event,
            WorkerEvent::SpecQueryAnswered(ans)
                if ans.result.query_id == "q-err"
                    && ans.result.answer.is_empty()
                    && ans.result.error.is_some()
        )));
    }

    #[test]
    fn worker_toml_parses_worktrees_dir_and_unbounded_implement_flow_timeout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let panel_dir = tmp.path().join("home/.panel");
        let toml_path = panel_dir.join("worker.toml");
        let repo_root = tmp.path().join("repo");
        init_temp_repo(&repo_root);
        std::fs::create_dir_all(&panel_dir).unwrap();
        std::fs::write(
            &toml_path,
            format!(
                r#"
hub_base_url = "https://hub.example"
worker_id = "w-1"
node_token = "tok"
pi_binary_path = "/bin/true"
worktrees_dir = "~/custom-wt"
implement_flow_timeout_secs = 0

[[projects]]
project_id = "p-1"
name = "proj"
repo_root = "{}"
"#,
                repo_root.display()
            ),
        )
        .unwrap();

        let home_str = tmp.path().join("home").display().to_string();
        let cfg = DaemonConfig::from_lookup_in(panel_dir, move |key| match key {
            "HOME" => Some(home_str.clone()),
            _ => None,
        })
        .expect("parse config");
        assert_eq!(cfg.worktrees_dir(), tmp.path().join("home/custom-wt"));
        assert!(cfg.implement_flow_timeout.is_none());
    }

    #[tokio::test]
    async fn sighup_reload_updates_worktrees_dir_for_new_runtimes_without_breaking_active_ones() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let panel_dir = tmp.path().join("home/.panel");
        let toml_path = panel_dir.join("worker.toml");
        let repo_root = tmp.path().join("repo");
        init_temp_repo(&repo_root);
        std::fs::create_dir_all(&panel_dir).unwrap();

        let write_cfg = |wt_dir: &Path| {
            std::fs::write(
                &toml_path,
                format!(
                    r#"
hub_base_url = "https://hub.example"
worker_id = "w-1"
node_token = "tok"
pi_binary_path = "/bin/true"
worktrees_dir = "{}"

[[projects]]
project_id = "p-1"
name = "proj"
repo_root = "{}"
"#,
                    wt_dir.display(),
                    repo_root.display()
                ),
            )
            .unwrap();
        };

        let old_wt = tmp.path().join("wt-old");
        let new_wt = tmp.path().join("wt-new");
        write_cfg(&old_wt);

        let home_str = tmp.path().join("home").display().to_string();
        let cfg = DaemonConfig::from_lookup_in(panel_dir.clone(), move |key| match key {
            "HOME" => Some(home_str.clone()),
            _ => None,
        })
        .expect("config");
        let daemon = Daemon::start_with_driver(
            cfg,
            Arc::new(ArcHoldingDriver(Arc::new(HoldingDriver::new()))),
        )
        .await
        .expect("daemon");
        let old_rt = daemon.project_runtime("p-1").expect("old runtime");
        assert_eq!(old_rt.worktrees.worktrees_dir(), old_wt);

        // Update worktrees_dir on disk and trigger reload (`SIGHUP`).
        write_cfg(&new_wt);
        daemon.reload_projects().await.expect("reload");

        // Old runtime keeps its old WorktreeManager for in-flight teardown, while newly resolved
        // runtime uses the reloaded `worktrees_dir`.
        assert_eq!(old_rt.worktrees.worktrees_dir(), old_wt);
        let new_rt = daemon.project_runtime("p-1").expect("new runtime");
        assert_eq!(new_rt.worktrees.worktrees_dir(), new_wt);
    }

    #[tokio::test]
    async fn prepare_implement_flow_branch_isolates_worktree_and_completion_acks() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);
        std::fs::write(repo.join(".gitignore"), ".scratch/\n.pi/\n").expect("gitignore");
        run_git(&repo, &["add", ".gitignore"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "add gitignore",
            ],
        );

        // Dirty unrelated file stays untouched on `repo`.
        std::fs::write(repo.join("dirty.txt"), "wip\n").expect("dirty");

        // Driver stays parked while running, then ends cleanly so spawned Stage 3 finishes and acks `cmd-pf`.
        let holder = Arc::new(HoldingDriver::new());
        let driver = Arc::new(ArcHoldingDriver(Arc::clone(&holder)));
        let mut cfg = single_project_config(dir.path(), repo.clone());
        cfg.worktrees_dir = Some(dir.path().join("worktrees"));
        let daemon = Daemon::start_with_driver(cfg, driver)
            .await
            .expect("daemon start");

        let cmd = panel_protocol::PrepareImplementFlowBranchCommand {
            project_id: "project-7".to_string(),
            brief_id: "brief-pf".to_string(),
            integration_branch: "panel/brief-pf/integration".to_string(),
            target_branch: "main".to_string(),
            execution_plan: panel_protocol::TicketDAGDraft {
                brief_id: "brief-pf".to_string(),
                tickets: vec![],
            },
            resolution: None,
            domain_doc_draft: None,
            base_commit_sha: None,
        };
        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd-pf".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 1,
                issued_at_ms: 1_732_000_000_000,
                command: HubCommand::PrepareImplementFlowBranch(cmd),
            })
            .await;

        assert!(branch_exists(&repo, "panel/brief-pf/integration"));
        assert_eq!(
            std::fs::read_to_string(repo.join("dirty.txt")).unwrap(),
            "wip\n"
        );
        assert!(dir
            .path()
            .join("worktrees/project-7/brief-pf-integration")
            .is_dir());
        assert!(
            daemon.hub_link().pending_acks().is_empty(),
            "session-spawning command must NOT ack immediately on tokio::spawn"
        );

        // Wait until session spawns, then finish it -> command acked!
        for _ in 0..40 {
            if holder.spawn_count.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        holder.end_all();
        for _ in 0..40 {
            if daemon
                .hub_link()
                .pending_acks()
                .contains(&"cmd-pf".to_string())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(daemon
            .hub_link()
            .pending_acks()
            .contains(&"cmd-pf".to_string()));
    }

    #[tokio::test]
    async fn cancel_brief_aborts_session_cancels_ipc_asks_and_cleans_worktrees() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;
        let repo = daemon.config().repo_root.clone();
        std::fs::create_dir_all(repo.join(".scratch/brief-cancel")).unwrap();
        std::fs::write(
            repo.join(".scratch/brief-cancel/spec.md"),
            "# Spec\n\n> **Status:** In Progress\n",
        )
        .unwrap();

        let project = daemon.project_runtime("project-7").expect("project");
        let wt = project
            .worktrees
            .ensure_integration_worktree("project-7", "brief-cancel", "main", None)
            .await
            .expect("wt");
        assert!(wt.is_dir());
        assert!(branch_exists(&repo, "panel/brief-cancel/integration"));

        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let sid = implement_flow_session_id("brief-cancel");
        daemon.sessions.track(
            sid.clone(),
            tokio::spawn(async move {
                let _ = rx.await;
            }),
        );

        daemon
            .execute(HubCommand::CancelBrief(
                panel_protocol::CancelBriefCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-cancel".to_string(),
                    integration_branch: "panel/brief-cancel/integration".to_string(),
                },
            ))
            .await;

        assert!(!daemon.sessions.is_running(&sid));
        assert!(!wt.exists(), "integration worktree removed");
        assert!(!branch_exists(&repo, "panel/brief-cancel/integration"));
        assert!(
            std::fs::read_to_string(repo.join(".scratch/brief-cancel/spec.md"))
                .unwrap()
                .contains("> **Status:** Closed (Archived)")
        );
    }

    #[tokio::test]
    async fn abort_session_acks_command_and_preserves_integration_worktree() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);
        let mut cfg = single_project_config(dir.path(), repo.clone());
        cfg.worktrees_dir = Some(dir.path().join("worktrees"));

        let holder = Arc::new(HoldingDriver::new());
        let daemon =
            Daemon::start_with_driver(cfg, Arc::new(ArcHoldingDriver(Arc::clone(&holder))))
                .await
                .expect("daemon");

        let wt = daemon
            .project_runtime("project-7")
            .unwrap()
            .worktrees
            .ensure_integration_worktree("project-7", "brief-ab", "main", None)
            .await
            .expect("wt");

        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd-ab".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 1,
                issued_at_ms: 1_732_000_000_000,
                command: HubCommand::DispatchImplementFlow(
                    panel_protocol::DispatchImplementFlowCommand {
                        brief_id: "brief-ab".to_string(),
                        spec_path: ".scratch/brief-ab/spec.md".to_string(),
                        integration_branch: "panel/brief-ab/integration".to_string(),
                        target_branch: "main".to_string(),
                        resume: None,
                    },
                ),
            })
            .await;

        for _ in 0..40 {
            if holder.spawn_count.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(daemon.hub_link().pending_acks().is_empty());

        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd-stop".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 2,
                issued_at_ms: 1_732_000_000_001,
                command: HubCommand::AbortSession(panel_protocol::AbortSessionCommand {
                    session_id: implement_flow_session_id("brief-ab"),
                    reason: "operator pause".to_string(),
                }),
            })
            .await;

        let acks = daemon.hub_link().pending_acks();
        assert!(
            acks.contains(&"cmd-ab".to_string()),
            "explicit AbortSession must retire orig command: {acks:?}"
        );
        assert!(acks.contains(&"cmd-stop".to_string()));
        assert!(
            wt.is_dir(),
            "AbortSession must preserve <brief_id>-integration for Cold Resume"
        );
    }

    #[tokio::test]
    async fn dispatch_implement_flow_wakes_live_ipc_ask_without_spawning_cold_resume() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);
        let holder = Arc::new(HoldingDriver::new());
        let daemon = Daemon::start_with_driver(
            single_project_config(dir.path(), repo),
            Arc::new(ArcHoldingDriver(Arc::clone(&holder))),
        )
        .await
        .expect("daemon");

        let sid = implement_flow_session_id("brief-wake");
        let ipc_url = daemon.ipc().base_url();
        let ipc_tok = daemon.ipc().token().to_string();
        let ask_req = panel_protocol::LocalIpcRequest::HumanAsk(panel_protocol::HumanAskRequest {
            session_id: sid.clone(),
            client_ask_id: None,
            agent_kind: None,
            cwd: None,
            session_label: None,
            ticket_id: Some("T1".to_string()),
            question: "Proceed?".to_string(),
            options: vec!["Yes".to_string()],
            recommended_option: "Yes".to_string(),
            context: "live check".to_string(),
        });
        let ask_handle = tokio::spawn(async move {
            let client = reqwest::Client::new();
            client
                .post(format!("{ipc_url}/ipc/v1/human/ask"))
                .header(panel_protocol::IPC_TOKEN_HEADER, ipc_tok)
                .json(&ask_req)
                .send()
                .await
                .expect("ask")
                .status()
                .as_u16()
        });
        for _ in 0..40 {
            if daemon.ipc().has_open_human_ask(&sid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(daemon.ipc().has_open_human_ask(&sid));

        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd-wake".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 3,
                issued_at_ms: 1_732_000_000_000,
                command: HubCommand::DispatchImplementFlow(
                    panel_protocol::DispatchImplementFlowCommand {
                        brief_id: "brief-wake".to_string(),
                        spec_path: ".scratch/brief-wake/spec.md".to_string(),
                        integration_branch: "panel/brief-wake/integration".to_string(),
                        target_branch: "main".to_string(),
                        resume: Some(AttentionResolution {
                            card_id: "card-wake".to_string(),
                            answer_to: Some(panel_protocol::HumanAskIdentity {
                                session_id: sid.clone(),
                                ask_id: None,
                            }),
                            tier2_approval: None,
                            resolution_kind: panel_protocol::AttentionResolutionKind::Resolved,
                            chosen_option_id: Some("Yes".to_string()),
                            open_question_answers: vec![],
                            note: "Go".to_string(),
                            resolved_by: "commander".to_string(),
                            resolved_at_ms: 1_732_000_000_000,
                        }),
                    },
                ),
            })
            .await;

        assert_eq!(ask_handle.await.unwrap(), 200);
        assert_eq!(
            holder.spawn_count.load(Ordering::SeqCst),
            0,
            "in-place wakeup must NOT spawn a competing Cold Resume session"
        );
        assert!(daemon
            .hub_link()
            .pending_acks()
            .contains(&"cmd-wake".to_string()));
    }

    // -- Ticket 05: a cold-resume directive must really resume a live Stage 3 session ------

    fn cold_resume_envelope(
        cmd_id: &str,
        brief_id: &str,
        card_id: &str,
        seq_id: u64,
    ) -> HubCommandEnvelope {
        HubCommandEnvelope {
            cmd_id: cmd_id.to_string(),
            worker_id: "work-wsl-01".to_string(),
            seq_id,
            issued_at_ms: 1_732_000_000_000,
            command: HubCommand::DispatchImplementFlow(
                panel_protocol::DispatchImplementFlowCommand {
                    brief_id: brief_id.to_string(),
                    spec_path: format!(".scratch/{brief_id}/spec.md"),
                    integration_branch: format!("panel/{brief_id}/integration"),
                    target_branch: "main".to_string(),
                    resume: Some(AttentionResolution {
                        card_id: card_id.to_string(),
                        answer_to: None,
                        tier2_approval: None,
                        resolution_kind: panel_protocol::AttentionResolutionKind::Resolved,
                        chosen_option_id: Some("continue".to_string()),
                        open_question_answers: vec![],
                        note: "keep going".to_string(),
                        resolved_by: "commander".to_string(),
                        resolved_at_ms: 1_732_000_000_000,
                    }),
                },
            ),
        }
    }

    fn prompt_recording_session(
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
        fail: Arc<AtomicBool>,
    ) -> LiveSessionHandle {
        Arc::new(tokio::sync::Mutex::new(
            Box::new(PromptRecordingSession { prompts, fail }) as Box<dyn ManagedAgentSession>,
        ))
    }

    fn queued_worker_events(daemon: &Daemon) -> Vec<panel_protocol::WorkerEventEnvelope> {
        let worker_id = daemon.hub_link().config().worker_id.clone();
        daemon
            .hub_link()
            .queue()
            .pending(&worker_id, 128)
            .expect("the WAL queue is readable")
    }

    #[tokio::test]
    async fn cold_resume_dispatch_wakes_a_live_stage3_session_instead_of_acking_silently() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);
        let holder = Arc::new(HoldingDriver::new());
        let daemon = Daemon::start_with_driver(
            single_project_config(dir.path(), repo),
            Arc::new(ArcHoldingDriver(Arc::clone(&holder))),
        )
        .await
        .expect("daemon");

        let sid = implement_flow_session_id("brief-live");
        // The session is "running" (a tracked task) and kept alive (a live handle the runner
        // left registered after completion): exactly the post-completion Stage 3 state.
        let (_release, held) = tokio::sync::oneshot::channel::<()>();
        daemon.sessions.track(
            sid.clone(),
            tokio::spawn(async move {
                let _ = held.await;
            }),
        );
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        daemon.sessions.attach_live_session(
            &sid,
            prompt_recording_session(Arc::clone(&prompts), Arc::new(AtomicBool::new(false))),
        );

        daemon
            .dispatch(cold_resume_envelope(
                "cmd-live",
                "brief-live",
                "card-live",
                7,
            ))
            .await;

        let injected = prompts.lock().unwrap().clone();
        assert_eq!(
            injected.len(),
            1,
            "the live session must receive exactly one resume prompt: {injected:?}"
        );
        let prompt = &injected[0];
        assert!(
            prompt.contains("card-live"),
            "the prompt carries the card id: {prompt}"
        );
        assert!(
            prompt.contains("continue"),
            "the prompt carries the chosen option: {prompt}"
        );
        assert!(
            prompt.contains("keep going"),
            "the prompt carries the Commander note: {prompt}"
        );
        assert_eq!(
            holder.spawn_count.load(Ordering::SeqCst),
            0,
            "a live session is resumed in place, no competing cold-resume spawn"
        );
        assert!(
            daemon
                .hub_link()
                .pending_acks()
                .contains(&"cmd-live".to_string()),
            "the directive is still acked"
        );
        assert!(
            !queued_worker_events(&daemon)
                .iter()
                .any(|envelope| { matches!(envelope.event, WorkerEvent::ImplementFlowFailed(_)) }),
            "a successful wake reports no failure"
        );
    }

    #[tokio::test]
    async fn cold_resume_dispatch_reports_failure_when_prompt_write_fails() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        init_temp_repo(&repo);
        let holder = Arc::new(HoldingDriver::new());
        let daemon = Daemon::start_with_driver(
            single_project_config(dir.path(), repo),
            Arc::new(ArcHoldingDriver(Arc::clone(&holder))),
        )
        .await
        .expect("daemon");

        let sid = implement_flow_session_id("brief-broken");
        let (_release, held) = tokio::sync::oneshot::channel::<()>();
        daemon.sessions.track(
            sid.clone(),
            tokio::spawn(async move {
                let _ = held.await;
            }),
        );
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        daemon.sessions.attach_live_session(
            &sid,
            prompt_recording_session(Arc::clone(&prompts), Arc::new(AtomicBool::new(true))),
        );

        daemon
            .dispatch(cold_resume_envelope(
                "cmd-broken",
                "brief-broken",
                "card-broken",
                8,
            ))
            .await;

        assert!(
            prompts.lock().unwrap().is_empty(),
            "the failed write must not record a prompt"
        );
        assert_eq!(
            holder.spawn_count.load(Ordering::SeqCst),
            0,
            "a failed injection must not silently spawn a competitor either"
        );
        assert!(
            daemon
                .hub_link()
                .pending_acks()
                .contains(&"cmd-broken".to_string()),
            "the directive is acked; the failure travels via the event"
        );
        let failures: Vec<ImplementFlowFailedEvent> = queued_worker_events(&daemon)
            .into_iter()
            .filter_map(|envelope| match envelope.event {
                WorkerEvent::ImplementFlowFailed(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(
            failures.len(),
            1,
            "the failed injection is reported: {failures:?}"
        );
        assert_eq!(failures[0].brief_id, "brief-broken");
        assert!(
            failures[0].error.contains("prompt injection"),
            "the error names the failed resume injection: {failures:?}"
        );
    }

    #[test]
    fn worker_toml_parses_sandbox_and_acceptance_fix_attempts_with_project_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let toml = r#"
hub_base_url = "https://hub.example.com"
worker_id = "w-1"
node_token = "tok-1"
pi_binary_path = "/bin/true"
sandbox_mode = "required"
sandbox_writable_paths = ["~/shared-cache", "/opt/cache"]
max_acceptance_fix_attempts = 3

[[projects]]
project_id = "proj-a"
name = "Proj A"
repo_root = "~/code/proj-a"
target_branch = "main"
acceptance_cmds = ["cargo test"]
sandbox_writable_paths = ["/var/tmp/proj-a"]
max_acceptance_fix_attempts = 5

[[projects]]
project_id = "proj-b"
name = "Proj B"
repo_root = "~/code/proj-b"
"#;
        let cfg_path = dir.path().join("worker.toml");
        std::fs::write(&cfg_path, toml).expect("write toml");
        let cfg = load_worker_config_file(&cfg_path, dir.path()).expect("parse toml");
        assert_eq!(cfg.sandbox_mode, Some(SandboxMode::Required));
        assert_eq!(
            cfg.sandbox_writable_paths,
            vec![PathBuf::from("~/shared-cache"), PathBuf::from("/opt/cache")]
        );
        assert_eq!(cfg.max_acceptance_fix_attempts, Some(3));
        assert_eq!(cfg.projects.len(), 2);
        assert_eq!(
            cfg.projects[0].sandbox_writable_paths,
            vec![PathBuf::from("/var/tmp/proj-a")]
        );
        assert_eq!(cfg.projects[0].max_acceptance_fix_attempts, Some(5));
        assert_eq!(cfg.projects[1].max_acceptance_fix_attempts, None);
    }

    #[tokio::test]
    async fn archive_brief_retry_cleanup_and_reconcile_allowlist_gc() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;
        let repo = daemon.config().repo_root.clone();
        let project = daemon.project_runtime("project-7").expect("project");

        // 1. ArchiveBrief(already_accepted=false): cleans worktree + branch + creates Closed (Archived) spec.md.
        let wt_unaccepted = project
            .worktrees
            .ensure_integration_worktree("project-7", "brief-arch-open", "main", None)
            .await
            .expect("wt");
        std::fs::create_dir_all(repo.join(".scratch/brief-arch-open")).unwrap();
        daemon
            .execute(HubCommand::ArchiveBrief(
                panel_protocol::ArchiveBriefCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-arch-open".to_string(),
                    already_accepted: false,
                },
            ))
            .await;
        assert!(!wt_unaccepted.exists());
        assert!(!branch_exists(&repo, "panel/brief-arch-open/integration"));
        assert!(
            std::fs::read_to_string(repo.join(".scratch/brief-arch-open/spec.md"))
                .unwrap()
                .contains("> **Status:** Closed (Archived)")
        );

        // 2. ArchiveBrief(already_accepted=true): preserves Merged spec status and cleans residual worktree.
        let wt_accepted = project
            .worktrees
            .ensure_integration_worktree("project-7", "brief-arch-done", "main", None)
            .await
            .expect("wt");
        std::fs::create_dir_all(repo.join(".scratch/brief-arch-done")).unwrap();
        std::fs::write(
            repo.join(".scratch/brief-arch-done/spec.md"),
            "# Done\n\n> **Status:** Merged\n",
        )
        .unwrap();
        daemon
            .execute(HubCommand::ArchiveBrief(
                panel_protocol::ArchiveBriefCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-arch-done".to_string(),
                    already_accepted: true,
                },
            ))
            .await;
        assert!(!wt_accepted.exists());
        assert!(
            std::fs::read_to_string(repo.join(".scratch/brief-arch-done/spec.md"))
                .unwrap()
                .contains("> **Status:** Merged")
        );

        // 3. RetryWorktreeCleanup expands `<WORKTREES_DIR>` placeholder and cleans stale sibling.
        let stale_dir = project
            .worktrees
            .worktrees_dir()
            .join("project-7/brief-retry-integration.stale-123");
        std::fs::create_dir_all(&stale_dir).unwrap();
        daemon
            .execute(HubCommand::RetryWorktreeCleanup(
                panel_protocol::RetryWorktreeCleanupCommand {
                    project_id: "project-7".to_string(),
                    brief_id: Some("brief-retry".to_string()),
                    target_paths: vec![
                        "<WORKTREES_DIR>/project-7/brief-retry-integration.stale-123".to_string(),
                    ],
                    target_branches: vec![],
                },
            ))
            .await;
        assert!(!stale_dir.exists(), "retry cleanup removed stale dir");

        // 4. ReconcileDirective.retained_briefs_by_project sweeps unretained and preserves retained.
        let wt_keep = project
            .worktrees
            .ensure_integration_worktree("project-7", "brief-keep", "main", None)
            .await
            .expect("wt keep");
        let wt_sweep = project
            .worktrees
            .ensure_integration_worktree("project-7", "brief-sweep", "main", None)
            .await
            .expect("wt sweep");
        daemon
            .apply_reconcile(ReconcileDirective {
                worker_id: "work-wsl-01".to_string(),
                abort_session_ids: vec![],
                keep_waiting_cmd_ids: vec![],
                reenqueue_commands: vec![],
                last_ack_seq_id: Some(0),
                replayed_seq_ids: vec![],
                retained_briefs_by_project: std::collections::BTreeMap::from([(
                    "project-7".to_string(),
                    vec!["brief-keep".to_string()],
                )]),
                decided_at_ms: 1_732_000_000_000,
            })
            .await;
        assert!(wt_keep.is_dir(), "retained brief preserved");
        assert!(!wt_sweep.exists(), "unretained brief swept by reconcile");
    }
}
