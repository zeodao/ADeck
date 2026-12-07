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
    AttentionResolution, FinalizeAcceptanceCommand, HubCommand, HubCommandEnvelope,
    ProjectSyncEvent, ProposalBody, ReconcileDirective, RepoBaselineFacts, RequirementBrief,
    SessionEndedEvent, SessionScope, Stage2FailedEvent, Stage2GrillLedger, Stage2SubState,
    TicketFailedEvent, WorkerEvent, WorkerProjectDescriptor, WslMountWarningEvent,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, Semaphore};
use tokio::task::JoinHandle;

use crate::baseline_scanner::{BaselineScanError, BaselineScanner};
use crate::drivers::{AgentDriver, DriverError, ManagedAgentSession, PiDriver};
use crate::explore_compare_runner::{
    ExploreCompareRunner, Stage2IpcEndpoint, Stage2RoundKind, Stage2RunRequest,
};
use crate::hub_link::{HubLink, HubLinkConfig, HubLinkError, OutboundEventSink};
use crate::local_ipc::{AcceptedStage2Artifact, LocalIpcConfig, LocalIpcError, RunningLocalIpc};
use crate::sanitizer::{Sanitizer, SanitizerConfig};
use crate::verify_loop::{
    AgentSpawnDefaults, Stage3Request, Stage4Acceptance, TicketRunRequest, VerifyLoop,
    VerifyLoopError,
};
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
/// Optional global concurrency cap for Stage 2 / Stage 3 managed sessions (default `4`).
pub const MAX_CONCURRENT_SESSIONS_ENV: &str = "PANEL_MAX_CONCURRENT_SESSIONS";
/// Optional path to the L1 `pi-panel-bridge` extension entry point passed as `--extension <path>`.
pub const BRIDGE_EXTENSION_ENV: &str = "PANEL_BRIDGE_EXTENSION";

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
    /// A Stage 3/4 step failed.
    #[error(transparent)]
    Verify(#[from] VerifyLoopError),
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

    /// The `~/.panel/worktrees` root every Stage 2 snapshot and ticket worktree lives under.
    pub fn worktrees_dir(&self) -> PathBuf {
        self.panel_dir.join("worktrees")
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
            ))),
        )
    }

    /// The sanitizer for one project's `repo_root`: canonicalizes `repo_root` when it exists on
    /// disk and uses the real `$HOME` (from `HOME` env / `panel_dir.parent()`).
    pub fn sanitizer_for_repo(&self, repo_root: &Path) -> Sanitizer {
        let canonical_repo =
            std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let home_dir = self.home_dir();
        Sanitizer::new(SanitizerConfig::new(canonical_repo, home_dir))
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
}

impl SessionRegistry {
    /// Register the task serving `session_id`, replacing a stale entry.
    pub fn track(&self, session_id: impl Into<String>, handle: JoinHandle<()>) {
        let session_id = session_id.into();
        let mut running = self.lock();
        let entry = running.entry(session_id).or_insert(SessionEntry {
            handle: None,
            live: None,
        });
        if let Some(previous) = entry.handle.replace(handle) {
            previous.abort();
        }
    }

    /// Atomically register `handle` only if `session_id` does not already have a live task.
    ///
    /// Returns `true` when registered, or `false` when a live session is already running (leaving
    /// it untouched and aborting the redundant `handle`).
    pub fn try_track(&self, session_id: impl Into<String>, handle: JoinHandle<()>) -> bool {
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
        let entry = running.entry(session_id).or_insert(SessionEntry {
            handle: None,
            live: None,
        });
        entry.handle = Some(handle);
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

    /// Forget `session_id` once its task finished on its own.
    pub fn forget(&self, session_id: &str) {
        self.lock().remove(session_id);
    }

    /// Abort the session the Hub asked to stop. Returns whether a live session was found.
    pub fn abort(&self, session_id: &str) -> bool {
        match self.lock().remove(session_id) {
            Some(entry) => {
                if let Some(handle) = entry.handle {
                    handle.abort();
                    true
                } else {
                    false
                }
            }
            None => false,
        }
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
}

impl LiveSessionGuard {
    /// Create a guard that detaches `session_id` from `registry` when dropped.
    pub fn new(registry: Arc<SessionRegistry>, session_id: String) -> Self {
        Self {
            registry,
            session_id,
        }
    }
}

impl Drop for LiveSessionGuard {
    fn drop(&mut self) {
        self.registry.detach_live_session(&self.session_id);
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
}

impl SessionCleanupGuard {
    fn new(session_id: String, sessions: Arc<SessionRegistry>, link: Arc<HubLink>) -> Self {
        Self {
            session_id,
            sessions,
            link,
            heartbeat_emitted: false,
            final_state: AgentRunState::Aborted,
        }
    }

    fn emit_running_heartbeat(&mut self) {
        self.heartbeat_emitted = true;
        let _ = self
            .link
            .enqueue(WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                session_id: self.session_id.clone(),
                managed: true,
                state: AgentRunState::Running,
                active_tool: None,
                cwd: None,
                reported_at_ms: now_unix_millis(),
            }));
    }
}

impl Drop for SessionCleanupGuard {
    fn drop(&mut self) {
        self.sessions.forget(&self.session_id);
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
    verify: Arc<VerifyLoop>,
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

/// The Stage 3 run one `DispatchTicket` directive asks for.
fn stage3_run_request(
    project_id: &str,
    ticket: panel_protocol::TicketSpec,
    resume: Option<AttentionResolution>,
) -> TicketRunRequest {
    let request = TicketRunRequest::new(project_id, ticket);
    match resume {
        Some(answer) => request.with_resume(answer),
        None => request,
    }
}

// ---------------------------------------------------------------------------
// Daemon
// ---------------------------------------------------------------------------

/// The assembled multi-project daemon.
pub struct Daemon {
    config: DaemonConfig,
    link: Arc<HubLink>,
    ipc: Arc<RunningLocalIpc>,
    driver: Arc<dyn AgentDriver>,
    projects: RwLock<ProjectRegistry>,
    brief_projects: Mutex<HashMap<String, String>>,
    sessions: Arc<SessionRegistry>,
    session_semaphore: Arc<Semaphore>,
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

        let sessions = Arc::new(SessionRegistry::default());
        let daemon = Self {
            config,
            link,
            ipc,
            driver,
            projects: RwLock::new(ProjectRegistry::default()),
            brief_projects: Mutex::new(HashMap::new()),
            sessions,
            session_semaphore: Arc::new(Semaphore::new(max_concurrent)),
        };

        let initial_projects = daemon.config.effective_projects();
        daemon.install_projects(initial_projects);
        Ok(daemon)
    }

    fn build_project_runtime(&self, project: ProjectConfig) -> Arc<ProjectRuntime> {
        let canonical_repo_root =
            std::fs::canonicalize(&project.repo_root).unwrap_or_else(|_| project.repo_root.clone());
        let sanitizer = self.config.sanitizer_for_repo(&canonical_repo_root);
        let worktrees =
            WorktreeManager::with_worktrees_dir(&canonical_repo_root, self.config.worktrees_dir());
        let extension_paths = self.config.extension_paths();
        let outbound: Arc<dyn OutboundEventSink> =
            Arc::clone(&self.link) as Arc<dyn OutboundEventSink>;
        let weak_ipc: Arc<dyn Stage2IpcEndpoint> = Arc::new(WeakStage2IpcEndpoint::new(&self.ipc));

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
            .with_session_registry(Arc::clone(&self.sessions)),
        );

        let agent = AgentSpawnDefaults {
            ipc_url: self.ipc.base_url(),
            ipc_token: self.ipc.token().to_string(),
            pi_binary_path: self.config.pi_binary_path.clone(),
        };
        let verify = Arc::new(
            VerifyLoop::new(
                worktrees.clone(),
                Arc::clone(&self.driver),
                outbound,
                sanitizer.clone(),
                agent,
            )
            .with_extension_paths(extension_paths)
            .with_session_registry(Arc::clone(&self.sessions)),
        );

        let baseline =
            BaselineScanner::new(project.project_id.clone()).with_home_dir(self.config.home_dir());

        Arc::new(ProjectRuntime {
            config: project,
            canonical_repo_root,
            sanitizer,
            worktrees,
            runner,
            verify,
            baseline,
        })
    }

    fn install_projects(&self, configs: Vec<ProjectConfig>) -> Vec<Arc<ProjectRuntime>> {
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
                // Keep the existing `VerifyLoop` (and its per-brief locks) when the repository
                // path has not changed across a `SIGHUP` reload; update mutable metadata cleanly.
                Some(existing) if existing.canonical_repo_root == canonical => {
                    Arc::new(ProjectRuntime {
                        config,
                        canonical_repo_root: existing.canonical_repo_root.clone(),
                        sanitizer: existing.sanitizer.clone(),
                        worktrees: existing.worktrees.clone(),
                        runner: Arc::clone(&existing.runner),
                        verify: Arc::clone(&existing.verify),
                        baseline: existing.baseline.clone(),
                    })
                }
                _ => {
                    let built = self.build_project_runtime(config);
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
                "panel-worker: project `{}` repository is on the WSL 9P mount {} ({})",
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

    /// Reload projects from `worker.toml` / `.json` (invoked on `SIGHUP`), emit
    /// `WorkerEvent::ProjectSync`, scan baselines for all configured projects, and reconcile
    /// Stage 4 expectations.
    pub async fn reload_projects(&self) -> Result<Vec<WorkerProjectDescriptor>, DaemonError> {
        if let Some(path) = &self.config.worker_config_path {
            let loaded = load_worker_config_file(path, &self.config.home_dir())?;
            if !loaded.projects.is_empty() {
                self.install_projects(loaded.projects);
            }
        }
        let descriptors = self.emit_project_sync();
        self.report_all_baselines().await;
        self.reconcile_stage4();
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
        let facts = tokio::task::spawn_blocking(move || scanner.scan(&repo_root))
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

    /// Resolve which configured project owns a `DispatchTicketCommand`.
    ///
    /// `DispatchTicketCommand` carries `brief_id` and `integration_head_sha` (not `project_id`),
    /// so resolution checks:
    /// 1. the in-memory `brief_id -> project_id` map populated by Stage 2 dispatches;
    /// 2. durable per-brief ledger directories under `<worktrees_dir>/<project_id>/<brief_id>`;
    /// 3. which project repository contains `refs/heads/panel/<brief_id>/integration` or
    ///    `integration_head_sha`;
    /// 4. the sole configured project when the Worker manages only one repository.
    async fn resolve_project_for_ticket(
        &self,
        brief_id: &str,
        integration_head_sha: &str,
    ) -> Option<Arc<ProjectRuntime>> {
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

        // Check durable ledger dirs first (zero subprocess cost).
        for project in &projects {
            let brief_dir = self
                .config
                .worktrees_dir()
                .join(&project.config.project_id)
                .join(brief_id);
            if brief_dir.join("expected").is_dir() || brief_dir.join("tickets").is_dir() {
                self.remember_brief_project(brief_id, &project.config.project_id);
                return Some(Arc::clone(project));
            }
        }

        // Check which repository owns the integration branch or commit SHA.
        let branch_ref = format!("refs/heads/panel/{brief_id}/integration");
        for project in &projects {
            if repo_has_ref(&project.canonical_repo_root, &branch_ref).await {
                self.remember_brief_project(brief_id, &project.config.project_id);
                return Some(Arc::clone(project));
            }
        }
        if !integration_head_sha.trim().is_empty() {
            let commit_expr = format!("{integration_head_sha}^{{commit}}");
            let mut matches = Vec::new();
            for project in &projects {
                if repo_has_commit(&project.canonical_repo_root, &commit_expr).await {
                    matches.push(Arc::clone(project));
                }
            }
            if matches.len() == 1 {
                let matched = matches.remove(0);
                self.remember_brief_project(brief_id, &matched.config.project_id);
                return Some(matched);
            }
        }

        None
    }

    /// Apply a [`ReconcileDirective`] delivered by [`HubLink::run`] upon reconnect: abort any
    /// sessions the Hub declared orphaned and dispatch every re-enqueued command.
    pub async fn apply_reconcile(&self, directive: ReconcileDirective) {
        for session_id in directive.abort_session_ids {
            let aborted = self.sessions.abort(&session_id);
            self.link.untrack_session(&session_id);
            if aborted {
                eprintln!(
                    "panel-worker: aborted orphaned session `{session_id}` per Hub reconcile"
                );
            }
        }
        for envelope in directive.reenqueue_commands {
            self.dispatch(envelope).await;
        }
    }

    /// Apply one directive from the Hub, acknowledging `cmd_id` only after execution returns.
    pub async fn dispatch(&self, envelope: HubCommandEnvelope) {
        let cmd_id = envelope.cmd_id.clone();
        self.execute(envelope.command).await;
        self.link.ack_command(cmd_id);
    }

    /// Apply one directive without acknowledging it.
    pub async fn execute(&self, command: HubCommand) {
        match command {
            HubCommand::ScanBaseline(command) => {
                let Some(project) = self.project_runtime(&command.project_id) else {
                    eprintln!(
                        "panel-worker: ignoring ScanBaseline for unconfigured project `{}`",
                        command.project_id
                    );
                    return;
                };
                if let Err(error) = self.report_baseline_for_runtime(&project).await {
                    eprintln!(
                        "panel-worker: baseline scan for `{}` failed: {error}",
                        command.project_id
                    );
                }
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
                    return;
                };
                self.remember_brief_project(&command.brief.brief_id, &project_id);
                let prompt = stage2_explore_prompt(
                    &command.brief,
                    command.proposal_round,
                    &command.head_commit_sha,
                    command.grill_round,
                    command.grill_ledger.as_ref(),
                );
                let request = Stage2RunRequest::explore(
                    project_id,
                    command.brief.brief_id,
                    command.proposal_round,
                    command.head_commit_sha,
                    prompt,
                );
                self.spawn_stage2(project, request).await;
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
                    return;
                };
                self.remember_brief_project(&command.brief.brief_id, &project_id);
                let prompt = stage2_compare_prompt(
                    &command.brief,
                    command.proposal_round,
                    &command.head_commit_sha,
                    &command.worker_proposal,
                    command.mcp_proposal.as_ref(),
                );
                let request = Stage2RunRequest::compare(
                    project_id,
                    command.brief.brief_id,
                    command.proposal_round,
                    command.head_commit_sha,
                    prompt,
                );
                self.spawn_stage2(project, request).await;
            }
            HubCommand::DispatchTicket(command) => {
                let panel_protocol::DispatchTicketCommand {
                    ticket,
                    integration_head_sha,
                    resume,
                    all_ticket_ids,
                } = command;
                let Some(project) = self
                    .resolve_project_for_ticket(&ticket.brief_id, &integration_head_sha)
                    .await
                else {
                    eprintln!(
                        "panel-worker: rejecting DispatchTicket `{}` for brief `{}`: no matching configured project",
                        ticket.ticket_id, ticket.brief_id
                    );
                    self.emit_with_sanitizer(
                        &self.config.sanitizer(),
                        WorkerEvent::TicketFailed(TicketFailedEvent {
                            brief_id: Some(ticket.brief_id),
                            ticket_id: ticket.ticket_id,
                            reason: format!(
                                "no configured project on worker `{}` owns this brief",
                                self.config.worker_id
                            ),
                        }),
                    );
                    return;
                };

                // Record every ticket id in `all_ticket_ids` plus `ticket.ticket_id` into
                // `expected/` before starting the session so Stage 4 never fires prematurely on a
                // partial wave (ADR-0007 addendum, P0-6).
                let mut expected_ids = all_ticket_ids;
                if !expected_ids.iter().any(|id| id == &ticket.ticket_id) {
                    expected_ids.push(ticket.ticket_id.clone());
                }
                if let Err(error) = project.verify.record_expected_tickets(
                    &project.config.project_id,
                    &ticket.brief_id,
                    &expected_ids,
                ) {
                    eprintln!(
                        "panel-worker: could not record expected tickets for {}: {error}",
                        ticket.brief_id
                    );
                }

                // Retain ADR-0009's one-shot grant arming on Escalation Resume for late Tier 2
                // approvals arriving after timeout or Worker restart (ADR-0013 §2).
                self.grant_tier2_approval(resume.as_ref());

                let session_id =
                    crate::verify_loop::stage3_session_id(&ticket.brief_id, &ticket.ticket_id);
                if self.sessions.is_running(&session_id) {
                    eprintln!(
                        "panel-worker: ticket {} is already running here (session `{session_id}`); \
                         ignoring duplicate dispatch",
                        ticket.ticket_id
                    );
                    return;
                }

                let request = Stage3Request {
                    project_id: project.config.project_id.clone(),
                    brief_id: ticket.brief_id.clone(),
                    base_commit_sha: integration_head_sha,
                };
                self.spawn_ticket(project, request, ticket, resume).await;
            }
            HubCommand::DecisionReply(command) => {
                for resolution in command.resolutions {
                    self.handle_decision_reply(resolution);
                }
            }
            HubCommand::AbortSession(command) => {
                self.link.untrack_session(&command.session_id);
                if !self.sessions.abort(&command.session_id) {
                    eprintln!(
                        "panel-worker: abort requested for `{}` ({}), which is not running here",
                        command.session_id, command.reason
                    );
                }
            }
            HubCommand::FinalizeAcceptance(command) => {
                if let Err(error) = self.finalize(command.clone()).await {
                    eprintln!("panel-worker: finalizing acceptance failed: {error}");
                    // `VerifyLoopError::MergeConflict` already queued `AcceptanceFinalizeFailed`.
                    // Surface every other finalize failure (missing project, stale SHA, etc.) too.
                    if !matches!(
                        error,
                        DaemonError::Verify(VerifyLoopError::MergeConflict { .. })
                    ) {
                        let sanitizer = self
                            .project_runtime(&command.project_id)
                            .map(|project| project.sanitizer.clone())
                            .unwrap_or_else(|| self.config.sanitizer());
                        self.emit_with_sanitizer(
                            &sanitizer,
                            WorkerEvent::AcceptanceFinalizeFailed(AcceptanceFinalizeFailedEvent {
                                brief_id: command.brief_id,
                                target_branch: command.target_branch,
                                head_commit_sha: command.integration_commit_sha,
                                reason: error.to_string(),
                            }),
                        );
                    }
                }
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
                        eprintln!(
                            "panel-worker: inject_feedback for session `{}` ignored: session is \
                             not running or has already exited",
                            command.session_id
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "panel-worker: inject_feedback for session `{}` failed: {error}",
                            command.session_id
                        );
                    }
                }
            }
        }
    }

    /// Deliver one Commander resolution from `HubCommand::DecisionReply`.
    ///
    /// ADR-0013 routing:
    /// * When `answer_to` carries a specific `ask_id` (which is also `gate_id` for a blocking
    ///   `POST /ipc/v1/tier2/gate-check`), try `self.ipc.resolve_human_ask(...)` first so a held
    ///   Tier 2 gate waiter wakes up in place with `allow`/`deny` without double-arming the
    ///   one-shot ledger.
    /// * If no waiter is currently held on that `ask_id`/`gate_id` (timed out or restarted), fall
    ///   back to arming `Tier2Approvals::grant` when `tier2_approval` is present.
    /// * When `ask_id` is absent and `tier2_approval` is present, arm `Tier2Approvals::grant`
    ///   without touching any unrelated `/ipc/v1/human/ask` waiter (ADR-0009 defense in depth).
    fn handle_decision_reply(&self, resolution: AttentionResolution) {
        let has_exact_id = resolution
            .answer_to
            .as_ref()
            .and_then(|identity| identity.ask_id.as_deref())
            .is_some_and(|id| !id.trim().is_empty());

        if has_exact_id {
            if self.ipc.resolve_human_ask(resolution.clone()) {
                return;
            }
            if resolution.tier2_approval.is_some() {
                self.grant_tier2_approval(Some(&resolution));
                return;
            }
        } else if resolution.tier2_approval.is_some() {
            self.grant_tier2_approval(Some(&resolution));
            return;
        } else if self.ipc.resolve_human_ask(resolution.clone()) {
            return;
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

    /// Record the Commander's one-shot Tier 2 approval when a resolution carries one.
    fn grant_tier2_approval(&self, resolution: Option<&AttentionResolution>) {
        let Some(target) = resolution.and_then(|resolution| resolution.tier2_approval.as_ref())
        else {
            return;
        };
        if self.ipc.approve_tier2_command(target) {
            println!(
                "panel-worker: the Commander allowed `{}` on ticket {} once",
                target.target, target.ticket_id
            );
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
        project.verify.finalize_acceptance(command).await?;
        Ok(())
    }

    /// Offer the primary project's Stage 4 sign-off if every ticket it must land has landed.
    pub async fn accept_when_complete(
        &self,
        brief_id: &str,
    ) -> Result<Option<Stage4Acceptance>, DaemonError> {
        let project = self.primary_project().ok_or(DaemonError::Config {
            variable: PROJECT_ID_ENV,
            why: "no project is configured in this daemon",
        })?;
        self.accept_when_complete_for(&project.config.project_id, brief_id)
            .await
    }

    /// Offer Stage 4 sign-off for a specific configured `project_id` and `brief_id`.
    pub async fn accept_when_complete_for(
        &self,
        project_id: &str,
        brief_id: &str,
    ) -> Result<Option<Stage4Acceptance>, DaemonError> {
        let project = self
            .project_runtime(project_id)
            .ok_or(DaemonError::Config {
                variable: PROJECT_ID_ENV,
                why: "accept_when_complete_for targeted an unconfigured project_id",
            })?;
        let acceptance = project
            .verify
            .accept_when_complete(
                &project.config.project_id,
                brief_id,
                &project.config.target_branch,
                &project.config.acceptance_cmds,
            )
            .await?;
        if let Some(acceptance) = &acceptance {
            println!(
                "panel-worker: queued the acceptance bundle for {} at {}",
                acceptance.bundle.brief_id, acceptance.bundle.head_commit_sha
            );
        }
        Ok(acceptance)
    }

    /// Re-offer Stage 4 sign-offs for every configured project's un-offered complete briefs.
    pub fn reconcile_stage4(&self) {
        let projects = self
            .projects
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .all_ordered();
        for project in projects {
            let project_id = project.config.project_id.clone();
            for brief_id in project.verify.briefs_with_expectations(&project_id) {
                if project.verify.stage4_offered(&project_id, &brief_id) {
                    continue;
                }
                let verify = Arc::clone(&project.verify);
                let project_id = project_id.clone();
                let target_branch = project.config.target_branch.clone();
                let acceptance_cmds = project.config.acceptance_cmds.clone();
                tokio::spawn(async move {
                    match verify
                        .accept_when_complete(
                            &project_id,
                            &brief_id,
                            &target_branch,
                            &acceptance_cmds,
                        )
                        .await
                    {
                        Ok(Some(acceptance)) => println!(
                            "panel-worker: re-offered the acceptance bundle for {} at {}",
                            acceptance.bundle.brief_id, acceptance.bundle.head_commit_sha
                        ),
                        Ok(None) => {}
                        Err(error) => eprintln!(
                            "panel-worker: the startup Stage 4 reconcile for {brief_id} failed: {error}"
                        ),
                    }
                });
            }
        }
    }

    /// Drive the link: sync projects, scan baselines, reconcile Stage 4, consume
    /// `ReconcileDirective`s and Hub commands, reload `worker.toml` on `SIGHUP`, and shut down
    /// cleanly (aborting every active session and stopping the loopback IPC server).
    pub async fn run<F>(self, shutdown: F)
    where
        F: std::future::Future<Output = ()>,
    {
        self.emit_project_sync();
        self.report_all_baselines().await;
        self.reconcile_stage4();

        // Subscribe to `ReconcileDirective` BEFORE starting `link.run` so the initial startup
        // reconcile directive is never missed.
        let mut reconcile_rx = self.link.subscribe_reconcile();
        let (commands_tx, mut commands_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let link = Arc::clone(&self.link);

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
    async fn spawn_stage2(&self, project: Arc<ProjectRuntime>, request: Stage2RunRequest) {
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
            return;
        }

        let runner = Arc::clone(&project.runner);
        let sessions = Arc::clone(&self.sessions);
        let link = Arc::clone(&self.link);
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
        link.track_session(report);

        let handle = tokio::spawn(async move {
            let mut cleanup = SessionCleanupGuard::new(tracked.clone(), sessions, link);
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };
            cleanup.emit_running_heartbeat();
            match runner.run(request).await {
                Ok(outcome) => {
                    cleanup.final_state = AgentRunState::Completed;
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
        });
        if !self.sessions.try_track(session_id.clone(), handle) {
            // A concurrent duplicate won the race; leave its tracking intact.
            eprintln!(
                "panel-worker: Stage 2 session `{session_id}` raced with an active runner; \
                 dropped duplicate"
            );
        }
    }

    /// Open the requirement's integration branch and run one ticket in the background, bounded by
    /// `session_semaphore` and tracked in both `SessionRegistry` and `HubLink`.
    async fn spawn_ticket(
        &self,
        project: Arc<ProjectRuntime>,
        stage3: Stage3Request,
        ticket: panel_protocol::TicketSpec,
        resume: Option<AttentionResolution>,
    ) {
        let session_id = crate::verify_loop::stage3_session_id(&ticket.brief_id, &ticket.ticket_id);
        let verify = Arc::clone(&project.verify);
        let sanitizer = project.sanitizer.clone();
        let sessions = Arc::clone(&self.sessions);
        let link = Arc::clone(&self.link);
        let semaphore = Arc::clone(&self.session_semaphore);
        let project_id = project.config.project_id.clone();
        let landed_brief_id = ticket.brief_id.clone();
        let ticket_id = ticket.ticket_id.clone();
        let target_branch = project.config.target_branch.clone();
        let acceptance_cmds = project.config.acceptance_cmds.clone();
        let tracked = session_id.clone();

        let report = ActiveSessionReport {
            session_id: session_id.clone(),
            scope: SessionScope::ManagedTicket,
            brief_id: Some(ticket.brief_id.clone()),
            proposal_round: None,
            ticket_id: Some(ticket.ticket_id.clone()),
            state: AgentRunState::Running,
            started_at_ms: now_unix_millis(),
        };
        link.track_session(report);

        let handle = tokio::spawn(async move {
            let mut cleanup =
                SessionCleanupGuard::new(tracked.clone(), sessions, Arc::clone(&link));
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };
            cleanup.emit_running_heartbeat();
            if let Err(error) = verify.start_stage3(&stage3).await {
                cleanup.final_state = AgentRunState::Failed;
                eprintln!(
                    "panel-worker: could not open the integration branch for {}: {error}",
                    stage3.brief_id
                );
                let mut event = WorkerEvent::TicketFailed(TicketFailedEvent {
                    brief_id: Some(landed_brief_id.clone()),
                    ticket_id: ticket_id.clone(),
                    reason: format!("could not open Stage 3 integration branch: {error}"),
                });
                if sanitizer.scrub_and_validate(&mut event).is_ok() {
                    let _ = link.enqueue(event);
                }
                return;
            }
            match verify
                .run_ticket(stage3_run_request(&project_id, ticket, resume))
                .await
            {
                Ok(landed) => {
                    cleanup.final_state = AgentRunState::Completed;
                    if let Some(failure) = landed.worktree_teardown_failure {
                        eprintln!(
                            "panel-worker: ticket {} landed but its worktree leaked: {failure}",
                            landed.ticket_id
                        );
                    }
                    match verify
                        .accept_when_complete(
                            &project_id,
                            &landed_brief_id,
                            &target_branch,
                            &acceptance_cmds,
                        )
                        .await
                    {
                        Ok(Some(acceptance)) => println!(
                            "panel-worker: queued the acceptance bundle for {} at {}",
                            acceptance.bundle.brief_id, acceptance.bundle.head_commit_sha
                        ),
                        Ok(None) => {}
                        Err(error) => eprintln!(
                            "panel-worker: the Stage 4 sign-off for {landed_brief_id} failed: {error}"
                        ),
                    }
                }
                // `run_ticket` already queued `TicketFailed` for both budget and non-budget errors.
                Err(error) => {
                    cleanup.final_state = AgentRunState::Failed;
                    eprintln!("panel-worker: ticket session {tracked} failed: {error}");
                }
            }
        });
        if !self.sessions.try_track(session_id.clone(), handle) {
            eprintln!(
                "panel-worker: Stage 3 session `{session_id}` raced with an active runner; \
                 dropped duplicate"
            );
        }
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

async fn repo_has_commit(repo_root: &Path, expr: &str) -> bool {
    tokio::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", "--quiet", expr])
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
    let prior_context = match grill_ledger {
        Some(ledger)
            if !ledger.exposed_files.is_empty()
                || !ledger.qa_history.is_empty()
                || !ledger.commander_notes.is_empty() =>
        {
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
                        format!(
                            "- [Grill {}.{}: {}] {} => {}",
                            effective_grill_round.min(entry.grill_round),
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
                "\nPrior `/grill-with-docs` context (carry forward and build on these):\n\
                 Exposed files from prior rounds:\n{files}\n\
                 Prior Q&A decisions:\n{qa}\n\
                 Commander notes:\n{notes}\n"
            )
        }
        _ => String::new(),
    };
    format!(
        "You are the local Stage 2.1 explorer for project `{project_id}`, requirement `{brief_id}` \
         (round {proposal_round}.{effective_grill_round}, HEAD `{head_commit_sha}`): {title}.\n\
         Goal: {goal}\n\
         Target modules: {modules}\n\
         Constraints:\n{constraints}\n\
         {prior_context}\n\
         Work inside this read-only snapshot only. Inspect files with read/grep/find/ls and use \
         the `git_ro_query` tool for read-only Git queries (status, log, show, diff, blame).\n\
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
         If critical architectural, scope, or contract ambiguities remain that the Commander \
         should clarify before blind MCP solving, include them in `grill_questions` (each with \
         clear `options` and `mandatory`). If all decisions have converged, omit `grill_questions` \
         (or pass `[]`).\n\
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
         `TicketDAGDraft` in `execution_plan`) by calling the `submit_stage2_compare` tool.\n\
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
        worker_json = worker_json,
        external_section = external_section,
        is_fast_track = is_fast_track,
        is_degraded_single = is_degraded_single,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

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

        // Standard dual-proposal compare carries all 7 fields for BOTH proposals.
        let compared = stage2_compare_prompt(&brief, 2, head, &worker_prop, Some(&mcp_prop));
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
        let degraded = stage2_compare_prompt(&brief, 2, head, &worker_prop, None);
        assert!(degraded.contains("degraded_single_proposal: true"));
        assert!(degraded.contains("fast_track: false"));

        // Fast-track (fast_track == true && mcp_proposal == None).
        let mut fast_brief = brief;
        fast_brief.fast_track = true;
        let fast = stage2_compare_prompt(&fast_brief, 1, head, &worker_prop, None);
        assert!(fast.contains("fast_track: true"));
        assert!(fast.contains("degraded_single_proposal: false"));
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

    // -- Scripted driver for daemon-level concurrency, steering & dedupe ---

    struct HoldingDriver {
        spawn_count: AtomicUsize,
        active_count: AtomicUsize,
        max_active_seen: AtomicUsize,
        feedback_received: Mutex<Vec<(String, String)>>,
        spawned_notify: Notify,
    }

    impl HoldingDriver {
        fn new() -> Self {
            Self {
                spawn_count: AtomicUsize::new(0),
                active_count: AtomicUsize::new(0),
                max_active_seen: AtomicUsize::new(0),
                feedback_received: Mutex::new(Vec::new()),
                spawned_notify: Notify::new(),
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
    async fn blocking_tier2_decision_reply_wakes_held_gate_check_in_place() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;

        let mut gate_sub = daemon.ipc().subscribe_tier2_gates();
        let ipc_url = daemon.ipc().base_url();
        let ipc_token = daemon.ipc().token().to_string();

        // Issue a real `POST /ipc/v1/tier2/gate-check` for a Tier 2 shell command (`git push`).
        let gate_request = tokio::spawn(async move {
            let client = reqwest::Client::new();
            let body = panel_protocol::LocalIpcRequest::Tier2GateCheck(
                panel_protocol::Tier2GateCheckRequest {
                    session_id: "stage3-brief-7-T1".to_string(),
                    brief_id: Some("brief-7".to_string()),
                    ticket_id: Some("T1".to_string()),
                    tool_name: "bash".to_string(),
                    target: "git push origin feature".to_string(),
                    owned_paths: vec!["src/**".to_string()],
                },
            );
            client
                .post(format!("{ipc_url}/ipc/v1/tier2/gate-check"))
                .header(crate::local_ipc::IPC_TOKEN_HEADER, ipc_token)
                .json(&body)
                .send()
                .await
                .expect("gate-check HTTP call")
                .json::<panel_protocol::LocalIpcResponse>()
                .await
                .expect("gate-check JSON response")
        });

        let gate_id = tokio::time::timeout(Duration::from_secs(5), gate_sub.recv())
            .await
            .expect("gate waiter registered")
            .expect("gate id");
        assert_eq!(daemon.ipc().pending_tier2_gates(), 1);

        // Hub sends `DecisionReply` with `answer_to: Some({ session_id, ask_id: Some(gate_id) })`.
        daemon
            .execute(HubCommand::DecisionReply(
                panel_protocol::DecisionReplyCommand {
                    resolutions: vec![AttentionResolution {
                        card_id: "card_tier2_live".to_string(),
                        answer_to: Some(panel_protocol::HumanAskIdentity {
                            session_id: "stage3-brief-7-T1".to_string(),
                            ask_id: Some(gate_id),
                        }),
                        tier2_approval: Some(panel_protocol::Tier2ApprovalTarget {
                            brief_id: Some("brief-7".to_string()),
                            ticket_id: "T1".to_string(),
                            tool_name: "bash".to_string(),
                            target: "git push origin feature".to_string(),
                        }),
                        resolution_kind: panel_protocol::AttentionResolutionKind::Resolved,
                        chosen_option_id: Some(
                            panel_protocol::CARD_OPTION_TIER2_APPROVE.to_string(),
                        ),
                        open_question_answers: vec![],
                        note: "approved in place".to_string(),
                        resolved_by: "commander".to_string(),
                        resolved_at_ms: 1_732_000_000_000,
                    }],
                },
            ))
            .await;

        let response = tokio::time::timeout(Duration::from_secs(5), gate_request)
            .await
            .expect("held gate-check wakes immediately")
            .expect("task joins");
        assert!(
            matches!(
                response,
                panel_protocol::LocalIpcResponse::Tier2GateResolved(ref decision)
                    if decision.decision == crate::local_ipc::Tier2Decision::Allow
            ),
            "expected in-place Allow, got {response:?}"
        );
        // Must NOT double-arm the fallback ledger when the held waiter was woken in place.
        assert_eq!(daemon.ipc().pending_tier2_approvals(), 0);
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
        let sanitizer = Sanitizer::new(SanitizerConfig::new("/mnt/c/Users/dev/repo", "/home/dev"));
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
                    seq_id,
                    state: AgentRunState::Running,
                    active_tool: None,
                    cwd: None,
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
    async fn a_dispatched_ticket_records_all_ticket_ids_as_expected_before_the_agent_runs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        let ticket = panel_protocol::TicketSpec {
            brief_id: "brief-7".to_string(),
            ticket_id: "T1".to_string(),
            title: "T1".to_string(),
            objective: "T1".to_string(),
            depends_on: vec![],
            owned_paths: vec![],
            shared_readonly_paths: vec![],
            verify_cmds: vec!["true".to_string()],
            acceptance_criteria: vec!["T1 is done".to_string()],
            integration_branch: "panel/brief-7/integration".to_string(),
            max_verify_retries: 1,
        };
        daemon
            .dispatch(HubCommandEnvelope {
                cmd_id: "cmd_ticket".to_string(),
                worker_id: "work-wsl-01".to_string(),
                seq_id: 1,
                issued_at_ms: 1_732_000_000_000,
                command: HubCommand::DispatchTicket(panel_protocol::DispatchTicketCommand {
                    all_ticket_ids: vec![
                        "T1".to_string(),
                        "T2".to_string(),
                        "T3".to_string(),
                        "T4".to_string(),
                    ],
                    ticket,
                    integration_head_sha: "0".repeat(40),
                    resume: None,
                }),
            })
            .await;

        let fresh = crate::verify_loop::VerifyLoop::new(
            crate::worktree_mgr::WorktreeManager::with_worktrees_dir(
                &daemon.config().repo_root,
                daemon.config().worktrees_dir(),
            ),
            Arc::new(PiDriver::new()),
            Arc::clone(&link) as Arc<dyn OutboundEventSink>,
            daemon.config().sanitizer(),
            AgentSpawnDefaults {
                ipc_url: daemon.ipc().base_url(),
                ipc_token: daemon.ipc().token().to_string(),
                pi_binary_path: daemon.config().pi_binary_path.clone(),
            },
        );
        assert_eq!(
            fresh.expected_ticket_ids("project-7", "brief-7"),
            vec![
                "T1".to_string(),
                "T2".to_string(),
                "T3".to_string(),
                "T4".to_string()
            ],
            "all_ticket_ids must be written into expected/ on the very first dispatch"
        );
        assert_eq!(
            daemon.hub_link().pending_acks(),
            vec!["cmd_ticket".to_string()]
        );
    }

    #[tokio::test]
    async fn a_redispatched_ticket_runs_when_its_session_ended_and_is_ignored_while_one_is_live() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;
        let repo = daemon.config().repo_root.clone();
        let head_sha = git_stdout(&repo, &["rev-parse", "HEAD"]);
        let session_id = crate::verify_loop::stage3_session_id("brief-7", "T1");
        let ticket = panel_protocol::TicketSpec {
            brief_id: "brief-7".to_string(),
            ticket_id: "T1".to_string(),
            title: "T1".to_string(),
            objective: "T1".to_string(),
            depends_on: vec![],
            owned_paths: vec![],
            shared_readonly_paths: vec![],
            verify_cmds: vec!["true".to_string()],
            acceptance_criteria: vec!["T1 is done".to_string()],
            integration_branch: "panel/brief-7/integration".to_string(),
            max_verify_retries: 1,
        };
        let directive = |cmd_id: &str, seq_id: u64, resume: bool| HubCommandEnvelope {
            cmd_id: cmd_id.to_string(),
            worker_id: "work-wsl-01".to_string(),
            seq_id,
            issued_at_ms: 1_732_000_000_000,
            command: HubCommand::DispatchTicket(panel_protocol::DispatchTicketCommand {
                all_ticket_ids: vec![],
                ticket: ticket.clone(),
                integration_head_sha: head_sha.clone(),
                resume: resume.then(|| AttentionResolution {
                    card_id: "card_tier2".to_string(),
                    answer_to: Some(panel_protocol::HumanAskIdentity {
                        session_id: session_id.clone(),
                        ask_id: None,
                    }),
                    tier2_approval: None,
                    resolution_kind: panel_protocol::AttentionResolutionKind::Resolved,
                    chosen_option_id: Some("approve".to_string()),
                    open_question_answers: Vec::new(),
                    note: "approved".to_string(),
                    resolved_by: "commander".to_string(),
                    resolved_at_ms: 1_732_000_000_000,
                }),
            }),
        };

        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let live = tokio::spawn(async move {
            let _ = held.await;
        });
        daemon.sessions.track(session_id.clone(), live);
        daemon.dispatch(directive("cmd_duplicate", 1, false)).await;
        let quiet = std::time::Instant::now() + Duration::from_millis(300);
        while std::time::Instant::now() < quiet {
            assert!(!branch_exists(&repo, "panel/brief-7/integration"));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(release.send(()).is_ok());

        daemon.sessions.abort(&session_id);
        assert!(!daemon.sessions.is_running(&session_id));
        daemon.dispatch(directive("cmd_resume", 2, true)).await;

        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !branch_exists(&repo, "panel/brief-7/integration") {
            assert!(
                std::time::Instant::now() < deadline,
                "the resumed ticket never opened its integration branch: {:?}",
                daemon.running_sessions()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(daemon.hub_link().pending_acks().len() >= 2);
    }

    #[test]
    fn a_dispatch_ticket_carries_its_answer_into_the_run_request() {
        let ticket = panel_protocol::TicketSpec {
            brief_id: "brief-7".to_string(),
            ticket_id: "T1".to_string(),
            title: "T1".to_string(),
            objective: "T1".to_string(),
            depends_on: vec![],
            owned_paths: vec!["src/**".to_string()],
            shared_readonly_paths: vec![],
            verify_cmds: vec!["true".to_string()],
            acceptance_criteria: vec!["T1 is done".to_string()],
            integration_branch: "panel/brief-7/integration".to_string(),
            max_verify_retries: 1,
        };
        let answer = AttentionResolution {
            card_id: "card_tier2".to_string(),
            answer_to: None,
            tier2_approval: None,
            resolution_kind: panel_protocol::AttentionResolutionKind::Resolved,
            chosen_option_id: Some("tier2_approve".to_string()),
            open_question_answers: Vec::new(),
            note: "approved".to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 1_732_000_000_000,
        };

        assert_eq!(
            stage3_run_request("project-7", ticket.clone(), None).resume,
            None
        );
        let resumed = stage3_run_request("project-7", ticket, Some(answer.clone()));
        assert_eq!(resumed.resume, Some(answer));
    }

    #[tokio::test]
    async fn a_tier2_approval_on_the_resume_arms_the_gate_and_a_refusal_does_not() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;
        let repo = daemon.config().repo_root.clone();
        let head_sha = git_stdout(&repo, &["rev-parse", "HEAD"]);
        let ticket = panel_protocol::TicketSpec {
            brief_id: "brief-7".to_string(),
            ticket_id: "T1".to_string(),
            title: "T1".to_string(),
            objective: "T1".to_string(),
            depends_on: vec![],
            owned_paths: vec![],
            shared_readonly_paths: vec![],
            verify_cmds: vec!["true".to_string()],
            acceptance_criteria: vec!["T1 is done".to_string()],
            integration_branch: "panel/brief-7/integration".to_string(),
            max_verify_retries: 1,
        };
        let resolution =
            |approved: Option<panel_protocol::Tier2ApprovalTarget>| AttentionResolution {
                card_id: "card_tier2".to_string(),
                answer_to: Some(panel_protocol::HumanAskIdentity {
                    session_id: "stage3-brief-7-T1".to_string(),
                    ask_id: None,
                }),
                tier2_approval: approved,
                resolution_kind: panel_protocol::AttentionResolutionKind::Resolved,
                chosen_option_id: Some("tier2_deny".to_string()),
                open_question_answers: Vec::new(),
                note: "decided".to_string(),
                resolved_by: "commander".to_string(),
                resolved_at_ms: 1_732_000_000_000,
            };
        let resume = |resume: Option<AttentionResolution>| {
            HubCommand::DispatchTicket(panel_protocol::DispatchTicketCommand {
                all_ticket_ids: vec![],
                ticket: ticket.clone(),
                integration_head_sha: head_sha.clone(),
                resume,
            })
        };

        daemon.execute(resume(Some(resolution(None)))).await;
        assert_eq!(daemon.ipc().pending_tier2_approvals(), 0);

        daemon
            .execute(resume(Some(resolution(Some(
                panel_protocol::Tier2ApprovalTarget {
                    brief_id: Some("brief-7".to_string()),
                    ticket_id: "T1".to_string(),
                    tool_name: "bash".to_string(),
                    target: "git push origin main".to_string(),
                },
            )))))
            .await;
        assert_eq!(daemon.ipc().pending_tier2_approvals(), 1);
    }

    #[tokio::test]
    async fn a_tier2_approval_on_a_reply_arms_the_gate_and_answers_no_ask() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;

        daemon
            .execute(HubCommand::DecisionReply(
                panel_protocol::DecisionReplyCommand {
                    resolutions: vec![AttentionResolution {
                        card_id: "card_tier2".to_string(),
                        answer_to: Some(panel_protocol::HumanAskIdentity {
                            session_id: "stage3-brief-7-T1".to_string(),
                            ask_id: None,
                        }),
                        tier2_approval: Some(panel_protocol::Tier2ApprovalTarget {
                            brief_id: None,
                            ticket_id: "T1".to_string(),
                            tool_name: "bash".to_string(),
                            target: "git push origin main".to_string(),
                        }),
                        resolution_kind: panel_protocol::AttentionResolutionKind::Resolved,
                        chosen_option_id: Some("tier2_approve".to_string()),
                        open_question_answers: Vec::new(),
                        note: "allowed once".to_string(),
                        resolved_by: "commander".to_string(),
                        resolved_at_ms: 1_732_000_000_000,
                    }],
                },
            ))
            .await;

        assert_eq!(daemon.ipc().pending_tier2_approvals(), 1);
        assert_eq!(daemon.ipc().pending_human_asks(), 0);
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
}
