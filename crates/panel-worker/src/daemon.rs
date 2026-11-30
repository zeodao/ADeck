//! The `panel-worker` daemon: the composition root that turns the crate's modules into the M4
//! process the specs describe.
//!
//! `docs/specs/m4-panel-worker.md` §"Solution" describes one long-lived binary on the work PC. This
//! module is the only place that knows how the pieces fit together, and it owns exactly four
//! responsibilities:
//!
//! 1. **Configuration** — [`DaemonConfig::from_env`] reads the Hub URL, the `Node Token`, the
//!    project/repository binding and the agent binary path from the environment, and derives every
//!    other path from `~/.panel`. A missing `HOME` is fatal: without it there is nowhere private for
//!    the offline event buffer or the IPC token.
//! 2. **Assembly** — [`Daemon::start`] builds one [`HubLink`] (the outbound WAL queue and long
//!    poll), one [`LocalIpcServer`] (the loopback bridge surface), one [`WorktreeManager`], one
//!    [`PiDriver`], and the two executors over them: [`ExploreCompareRunner`] for Stage 2 and
//!    [`VerifyLoop`] for Stage 3/4. Every outbound payload goes through the *same* [`Sanitizer`]
//!    instance, so there is one `<REPO_ROOT>` rewriting policy in the process.
//! 3. **Dispatch** — [`Daemon::dispatch`] maps one [`HubCommand`] onto the executor that owns it.
//!    This is what makes the protocol's directives real: before this module existed nothing matched
//!    a `HubCommand` variant outside tests, so `DispatchExplore`, `DispatchTicket`, `ScanBaseline`,
//!    `DecisionReply` and `FinalizeAcceptance` were never acted on. A `DispatchTicket` for a ticket
//!    whose session is already live here is the one directive answered with nothing: the Hub
//!    re-sends it after an answered escalation, because it cannot know whether the run ended
//!    (`docs/adr/0006-…`), and replacing a live session would kill an agent mid-ticket
//!    ([`SessionRegistry::is_running`]).
//! 4. **Lifecycle** — [`Daemon::run`] drives [`HubLink::run`] (reconcile → 25 s long poll → flush →
//!    backoff) and applies every directive it delivers, tracking in-flight sessions so
//!    `AbortSession` can actually stop one.
//! 5. **Stage 4 triggering** — no `HubCommand` asks for an `AcceptanceBundle`, so the daemon decides
//!    when a requirement is complete: every `DispatchTicket` is recorded durably as one of the
//!    brief's expected tickets, and [`Daemon::accept_when_complete`] builds and queues the bundle as
//!    soon as all of them have landed — after each landing, and again for every recorded requirement
//!    at startup (a restart is often the only thing between a complete requirement and its card).
//!    A successful offer is recorded too (`VerifyLoop::record_stage4_offer`), so the startup pass
//!    skips requirements whose bundle is already queued instead of rebuilding it every boot.
//!
//! # What the daemon reports on its own
//!
//! * `BaselineScanned` at startup (and on every `ScanBaseline`), so Stage 1/2 always start from
//!   accurate repository facts — master plan §4 Scenario 1 step 1's "Worker scans the temp Git repo
//!   and uploads sanitized `RepoBaselineFacts`".
//! * `Stage2Failed` from the runner when a Stage 2 session dies or times out, so the Hub's
//!   `FailedDegraded` / `DegradedRecovery` path is reachable.
//! * `TicketSucceeded` / `TicketFailed` from [`VerifyLoop`], and `AcceptanceBundleReady` from the
//!   Stage 4 trigger above.
//!
//! Everything is queued through the WAL, so a dead Hub only delays a report — it never loses one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use panel_protocol::{
    HubCommand, HubCommandEnvelope, ProposalBody, RepoBaselineFacts, RequirementBrief, WorkerEvent,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::baseline_scanner::{BaselineScanError, BaselineScanner};
use crate::drivers::PiDriver;
use crate::explore_compare_runner::{ExploreCompareRunner, Stage2RunRequest};
use crate::hub_link::{HubLink, HubLinkConfig, HubLinkError, OutboundEventSink};
use crate::local_ipc::{LocalIpcConfig, LocalIpcError, RunningLocalIpc};
use crate::panel_home_dir;
use crate::sanitizer::{Sanitizer, SanitizerConfig};
use crate::verify_loop::{
    AgentSpawnDefaults, Stage3Request, Stage4Acceptance, TicketRunRequest, VerifyLoop,
    VerifyLoopError,
};
use crate::worktree_mgr::{WorktreeError, WorktreeManager};
use panel_protocol::FinalizeAcceptanceCommand;

/// The Hub base URL, e.g. `https://hub.example.com`.
pub const HUB_URL_ENV: &str = "PANEL_HUB_URL";
/// The Worker identity the Hub deduplicates `(worker_id, seq_id)` by.
pub const WORKER_ID_ENV: &str = "PANEL_WORKER_ID";
/// The Worker `Node Token` the Hub issued (stored only as a SHA-256 digest on the Hub).
pub const NODE_TOKEN_ENV: &str = "PANEL_NODE_TOKEN";
/// The bound repository the daemon scans, snapshots and merges.
pub const REPO_ROOT_ENV: &str = "PANEL_REPO_ROOT";
/// The `project_id` this Worker's repository is bound to on the Hub.
pub const PROJECT_ID_ENV: &str = "PANEL_PROJECT_ID";
/// The resolved absolute path of the `pi` executable the drivers spawn.
pub const PI_BINARY_ENV: &str = "PANEL_PI_BINARY";
/// Optional PEM file with the corporate root CA that terminates the enterprise TLS proxy.
pub const HUB_CA_CERT_ENV: &str = "PANEL_HUB_CA_CERT";
/// Optional loopback port for the IPC server; `0` (the default) picks an ephemeral one.
pub const IPC_PORT_ENV: &str = "PANEL_IPC_PORT";
/// Optional local branch a Stage 4 sign-off merges into.
pub const TARGET_BRANCH_ENV: &str = "PANEL_TARGET_BRANCH";
/// Optional comma-separated `global_acceptance_cmds` run for Stage 4.
pub const ACCEPTANCE_CMDS_ENV: &str = "PANEL_ACCEPTANCE_CMDS";

/// Offset added to one hub detection: the process-wide mpsc depth for delivered directives.
const COMMAND_CHANNEL_CAPACITY: usize = 64;

/// Everything the daemon needs, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    /// The Hub base URL.
    pub hub_base_url: String,
    /// This Worker's identity.
    pub worker_id: String,
    /// This Worker's `Node Token`.
    pub node_token: String,
    /// The bound repository.
    pub repo_root: PathBuf,
    /// The project the repository is bound to on the Hub.
    pub project_id: String,
    /// The `pi` executable every managed session is spawned from.
    pub pi_binary_path: PathBuf,
    /// `~/.panel` — where the offline queue, the IPC token and the worktrees live.
    pub panel_dir: PathBuf,
    /// Optional corporate root CA PEM.
    pub custom_ca_cert_path: Option<PathBuf>,
    /// Loopback port for the IPC server; `0` means ephemeral.
    pub ipc_port: u16,
    /// The local branch a Stage 4 sign-off merges into.
    pub target_branch: String,
    /// The `global_acceptance_cmds` Stage 4 runs on the integration branch.
    pub global_acceptance_cmds: Vec<String>,
}

/// Why the daemon could not be configured or started.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// A required environment variable is missing or empty.
    #[error("`{variable}` must be set: {why}")]
    Config {
        /// The variable that is missing.
        variable: &'static str,
        /// Why the daemon cannot proceed without it.
        why: &'static str,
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
    /// Read the configuration from the process environment.
    pub fn from_env() -> Result<Self, DaemonError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// [`Self::from_env`] against an injected environment, so the parsing is testable.
    pub fn from_lookup<F>(lookup: F) -> Result<Self, DaemonError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let panel_dir = panel_home_dir().ok_or(DaemonError::Config {
            variable: "HOME",
            why: "the daemon keeps its offline event queue, its IPC token and its worktrees under \
                  ~/.panel, and refuses to fall back to the working directory",
        })?;

        let repo_root = PathBuf::from(required(&lookup, REPO_ROOT_ENV, "the bound repository")?);
        let global_acceptance_cmds = lookup(ACCEPTANCE_CMDS_ENV)
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        Ok(Self {
            hub_base_url: required(&lookup, HUB_URL_ENV, "the Hub this Worker reports to")?,
            worker_id: required(&lookup, WORKER_ID_ENV, "the Hub deduplicates by this id")?,
            node_token: required(
                &lookup,
                NODE_TOKEN_ENV,
                "every Worker route authenticates by it",
            )?,
            repo_root,
            project_id: required(
                &lookup,
                PROJECT_ID_ENV,
                "events are attributed to a project",
            )?,
            pi_binary_path: PathBuf::from(required(
                &lookup,
                PI_BINARY_ENV,
                "every managed session spawns it, and there is deliberately no PATH default",
            )?),
            panel_dir,
            custom_ca_cert_path: lookup(HUB_CA_CERT_ENV).map(PathBuf::from),
            ipc_port: lookup(IPC_PORT_ENV)
                .and_then(|raw| raw.parse::<u16>().ok())
                .unwrap_or(0),
            target_branch: lookup(TARGET_BRANCH_ENV).unwrap_or_else(|| "main".to_string()),
            global_acceptance_cmds,
        })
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
        let home = self.repo_root.parent().map(Path::to_path_buf)?;
        Some(
            LocalIpcConfig::new(self.ipc_token_path(), self.repo_root.clone(), home)
                .with_bind_addr(std::net::SocketAddr::from((
                    std::net::Ipv4Addr::LOCALHOST,
                    self.ipc_port,
                ))),
        )
    }

    /// The sanitizer every outbound payload in this process passes through.
    pub fn sanitizer(&self) -> Sanitizer {
        Sanitizer::new(SanitizerConfig::new(
            self.repo_root.clone(),
            self.repo_root
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.repo_root.clone()),
        ))
    }
}

/// One required environment value.
fn required<F>(lookup: &F, variable: &'static str, why: &'static str) -> Result<String, DaemonError>
where
    F: Fn(&str) -> Option<String>,
{
    match lookup(variable) {
        Some(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Err(DaemonError::Config { variable, why }),
    }
}

/// The in-flight managed sessions, so `AbortSession` can stop one.
///
/// A Stage 2 round or a Stage 3 ticket runs inside a task that owns its `ManagedAgentSession`, so
/// aborting that task is what releases the session (its `PiManagedSession` is `kill_on_drop`). The
/// registry is keyed by the session id the Hub also knows, which is what lets an `AbortSession`
/// directive — including a reconcile-discovered orphan — name its victim.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    running: Mutex<HashMap<String, JoinHandle<()>>>,
}

impl SessionRegistry {
    /// Register the task serving `session_id`, replacing a stale entry.
    pub fn track(&self, session_id: impl Into<String>, handle: JoinHandle<()>) {
        let session_id = session_id.into();
        let mut running = self.lock();
        if let Some(previous) = running.insert(session_id, handle) {
            previous.abort();
        }
    }

    /// Forget `session_id` once its task finished on its own.
    pub fn forget(&self, session_id: &str) {
        self.lock().remove(session_id);
    }

    /// Abort the session the Hub asked to stop. Returns whether a live session was found.
    pub fn abort(&self, session_id: &str) -> bool {
        match self.lock().remove(session_id) {
            Some(handle) => {
                handle.abort();
                true
            }
            None => false,
        }
    }

    /// Whether a live task serves `session_id`.
    ///
    /// A tracked handle whose task has already finished is not a session: it only means the registry
    /// was not told (a task forgets itself on its own paths, and one that panicked never does).
    /// This is the question a re-dispatched `DispatchTicket` asks — a ticket whose previous session
    /// ended must run again, and one that is still running must not be replaced.
    pub fn is_running(&self, session_id: &str) -> bool {
        self.lock()
            .get(session_id)
            .map(|handle| !handle.is_finished())
            .unwrap_or(false)
    }

    /// Every session id whose task is still live, in ascending order.
    ///
    /// "Running" is [`Self::is_running`]'s rule, not "has an entry": the registry keeps a handle
    /// until its task forgets itself, and one that panicked never does. The two readings are
    /// deliberately the same predicate, so a reader comparing them cannot find the same data
    /// answering "is this session up?" two ways.
    pub fn running(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .lock()
            .iter()
            .filter(|(_, handle)| !handle.is_finished())
            .map(|(session_id, _)| session_id.clone())
            .collect();
        ids.sort();
        ids
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, JoinHandle<()>>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The Stage 3 run one `DispatchTicket` directive asks for.
///
/// `resume` is the Commander's answer on an **Escalation Resume** (`GLOSSARY.md` §4) and `None` on a
/// first dispatch. It travels into the request because the session this directive starts replaces
/// the one that asked: it must be prompted from the decision, not left to re-ask it.
fn stage3_run_request(
    project_id: &str,
    ticket: panel_protocol::TicketSpec,
    resume: Option<panel_protocol::AttentionResolution>,
) -> TicketRunRequest {
    let request = TicketRunRequest::new(project_id, ticket);
    match resume {
        Some(answer) => request.with_resume(answer),
        None => request,
    }
}

/// The assembled daemon.
pub struct Daemon {
    config: DaemonConfig,
    link: Arc<HubLink>,
    ipc: Arc<RunningLocalIpc>,
    runner: Arc<ExploreCompareRunner>,
    verify: Arc<VerifyLoop>,
    baseline: BaselineScanner,
    sanitizer: Sanitizer,
    sessions: Arc<SessionRegistry>,
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("hub_base_url", &self.config.hub_base_url)
            .field("worker_id", &self.config.worker_id)
            .field("project_id", &self.config.project_id)
            .field("repo_root", &self.config.repo_root)
            .field("ipc", &self.ipc.base_url())
            .field("running_sessions", &self.sessions.running())
            .finish_non_exhaustive()
    }
}

impl Daemon {
    /// Assemble the daemon from `config`: WAL queue, TLS client, loopback IPC, worktrees, driver,
    /// Stage 2 runner and Stage 3/4 verify loop over one sanitizer.
    pub async fn start(config: DaemonConfig) -> Result<Self, DaemonError> {
        let sanitizer = config.sanitizer();
        let link = Arc::new(HubLink::new(config.hub_link_config())?);

        // The IPC server is started before the executors because both hand the agent a URL and a
        // token for in-turn validation; a Stage 2 round cannot run without one.
        let ipc_config = config
            .ipc_config()
            .ok_or(DaemonError::Config {
                variable: REPO_ROOT_ENV,
                why: "the IPC token and the worktrees live beside the repository's home directory",
            })?
            .with_sanitizer(sanitizer.clone());
        let ipc = Arc::new(
            crate::local_ipc::LocalIpcServer::start(
                ipc_config,
                Arc::clone(&link) as Arc<dyn OutboundEventSink>,
            )
            .await?,
        );

        // The worktree root is the daemon's own `~/.panel/worktrees`, never the repository: a Stage 2
        // snapshot or a ticket worktree must not appear in the developer's `git worktree list`.
        let worktrees =
            WorktreeManager::with_worktrees_dir(&config.repo_root, config.worktrees_dir());
        let driver: Arc<dyn crate::drivers::AgentDriver> = Arc::new(PiDriver::new());
        let agent = AgentSpawnDefaults {
            ipc_url: ipc.base_url(),
            ipc_token: ipc.token().to_string(),
            pi_binary_path: config.pi_binary_path.clone(),
        };

        let outbound: Arc<dyn OutboundEventSink> = Arc::clone(&link) as Arc<dyn OutboundEventSink>;
        let runner = Arc::new(
            ExploreCompareRunner::new(
                worktrees.clone(),
                Arc::clone(&driver),
                Arc::clone(&ipc) as Arc<dyn crate::explore_compare_runner::Stage2IpcEndpoint>,
                Arc::clone(&outbound),
                config.pi_binary_path.clone(),
            )
            .with_sanitizer(sanitizer.clone()),
        );
        // The WSL `/mnt/<drive>` guard is a startup check, not a per-round one: a repository on a 9P
        // Windows mount slows every worktree add and every `cargo`/`pnpm` build the daemon starts, so
        // the Commander is told once, in a structured line, before the first Stage 2 round.
        if let Some(warning) = worktrees.report_wsl_warning() {
            eprintln!(
                "panel-worker: repository is on the WSL 9P mount {} ({})",
                warning.mount_root.display(),
                warning.remediation
            );
        }

        let verify = Arc::new(VerifyLoop::new(
            worktrees,
            driver,
            outbound,
            sanitizer.clone(),
            agent,
        ));

        Ok(Self {
            baseline: BaselineScanner::new(config.project_id.clone()),
            config,
            link,
            ipc,
            runner,
            verify,
            sanitizer,
            sessions: Arc::new(SessionRegistry::default()),
        })
    }

    /// The configuration this daemon runs with.
    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    /// The loopback IPC server, for the daemon's own diagnostics.
    pub fn ipc(&self) -> &RunningLocalIpc {
        &self.ipc
    }

    /// The outbound link, for the daemon's own diagnostics: its lifecycle state, its queue depth and
    /// what it is about to acknowledge.
    pub fn hub_link(&self) -> &HubLink {
        &self.link
    }

    /// The sessions this daemon is running right now.
    pub fn running_sessions(&self) -> Vec<String> {
        self.sessions.running()
    }

    /// Scan the bound repository and queue the sanitized facts for the Hub.
    ///
    /// Called once at startup and again on every `HubCommand::ScanBaseline`, which is what keeps
    /// Stage 1/2 anchored to the repository's current `HEAD`.
    pub async fn report_baseline(&self) -> Result<RepoBaselineFacts, DaemonError> {
        let scanner = self.baseline.clone();
        let repo_root = self.config.repo_root.clone();
        let facts = tokio::task::spawn_blocking(move || scanner.scan(&repo_root))
            .await
            .expect("the baseline scan task does not panic")?;
        self.emit(WorkerEvent::BaselineScanned(
            panel_protocol::BaselineScannedEvent {
                facts: facts.clone(),
            },
        ));
        Ok(facts)
    }

    /// Apply one directive from the Hub.
    ///
    /// A directive that fails is logged and its own module reports the failure where the protocol
    /// has an event for it (`Stage2Failed`, `TicketFailed`): the daemon never silently drops work,
    /// and it never turns a local failure into a panic that would take the whole Work PC down.
    pub async fn dispatch(&self, envelope: HubCommandEnvelope) {
        let cmd_id = envelope.cmd_id.clone();
        self.execute(envelope.command).await;
        // The Hub retires a command by `cmd_id` on the next upload, so the ack is the Worker's
        // promise that it did the work — and it is queued *after* the work, never before. Acking
        // first left a crash mid-execution with a retired command and a ticket stuck in `Running`,
        // because reconcile only re-delivers unacked commands. What makes the promise safe even for
        // work that outlives this call (a Stage 3 ticket session) is that the durable progress it
        // rests on — the landed-ticket ledger and the expected-ticket record — is written first.
        self.link.ack_command(cmd_id);
    }

    /// Apply one directive, without acknowledging it.
    ///
    /// Split out of [`Self::dispatch`] so "the ack comes after the work" is an assertable property
    /// rather than a comment: this half never acks, and the only caller acks unconditionally after
    /// it returns.
    pub async fn execute(&self, command: HubCommand) {
        match command {
            HubCommand::ScanBaseline(command) => {
                if command.project_id != self.config.project_id {
                    // Answered rather than retried forever: the caller acks it either way, because a
                    // directive for a project this Worker does not own is not work it owes anyone.
                    eprintln!(
                        "panel-worker: ignoring ScanBaseline for project `{}` (this Worker owns `{}`)",
                        command.project_id, self.config.project_id
                    );
                } else if let Err(error) = self.report_baseline().await {
                    eprintln!("panel-worker: baseline scan failed: {error}");
                }
            }
            HubCommand::DispatchExplore(command) => {
                let request = Stage2RunRequest::explore(
                    self.config.project_id.clone(),
                    command.brief.brief_id.clone(),
                    command.proposal_round,
                    command.head_commit_sha.clone(),
                    stage2_explore_prompt(&command.brief),
                );
                self.spawn_stage2(request).await;
            }
            HubCommand::DispatchCompare(command) => {
                let request = Stage2RunRequest::compare(
                    self.config.project_id.clone(),
                    command.brief.brief_id.clone(),
                    command.proposal_round,
                    command.head_commit_sha.clone(),
                    stage2_compare_prompt(
                        &command.brief,
                        &command.worker_proposal,
                        command.mcp_proposal.as_ref(),
                    ),
                );
                self.spawn_stage2(request).await;
            }
            HubCommand::DispatchTicket(command) => {
                let panel_protocol::DispatchTicketCommand {
                    ticket,
                    integration_head_sha,
                    resume,
                    ..
                } = command;
                let request = Stage3Request {
                    project_id: self.config.project_id.clone(),
                    brief_id: ticket.brief_id.clone(),
                    base_commit_sha: integration_head_sha,
                };
                // The Escalation Resume is a Tier 2 gate's only delivery path, and it is recorded
                // before the session question below: an approval is for that ticket's operation, so
                // the session it reaches does not depend on whether the asking one is still here.
                self.grant_tier2_approval(resume.as_ref());
                // The Hub re-sends a ticket it resumed after an answered escalation, because it
                // cannot know whether the session that asked is still here (a Tier 2 gate registers
                // no waiter; `/ipc/v1/human/ask` can time out). When that session is alive, a Stage 3
                // question's answer travels as `DecisionReply` and this directive is a duplicate —
                // replacing the session would kill an agent mid-ticket, which
                // `SessionRegistry::track` would happily do.
                let session_id =
                    crate::verify_loop::stage3_session_id(&request.brief_id, &ticket.ticket_id);
                if self.sessions.is_running(&session_id) {
                    eprintln!(
                        "panel-worker: ticket {} is already running here (session `{session_id}`); \
                         the resumed dispatch is ignored, and the Commander's answer reaches that \
                         session as a `DecisionReply` (or, for a Tier 2 approval, as the one-shot \
                         approval just recorded)",
                        ticket.ticket_id
                    );
                    return;
                }
                // The expectation is durable before the agent runs, so a crash mid-ticket leaves a
                // requirement that still owes a ticket rather than one that silently completes.
                if let Err(error) = self.verify.record_expected_ticket(
                    &request.project_id,
                    &request.brief_id,
                    &ticket.ticket_id,
                ) {
                    eprintln!(
                        "panel-worker: could not record ticket {} as expected: {error}",
                        ticket.ticket_id
                    );
                }
                self.spawn_ticket(request, ticket, resume).await;
            }
            HubCommand::DecisionReply(command) => {
                for resolution in command.resolutions {
                    // A resolution that allows a Tier 2 operation has no ask to be delivered to: the
                    // gate answered synchronously and registered nothing. It is the approval itself,
                    // so it goes to the gate's ledger and never to the ask inbox — delivering it
                    // there would answer whichever `/ipc/v1/human/ask` that session happens to have
                    // open (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
                    //
                    // Unreachable from the shipped Hub, deliberately kept: `reply_to_worker` sends
                    // no `DecisionReply` for a `Tier2ApprovalGate` card and such a card cannot join
                    // a Quick Batch, so an approval always travels on the Escalation Resume. This
                    // arm is what keeps a reply that ever did carry one out of the ask inbox.
                    if resolution.tier2_approval.is_some() {
                        self.grant_tier2_approval(Some(&resolution));
                        continue;
                    }
                    // The resolution carries the identity the card was opened with — the asking
                    // session and its local ask id — which is the only thing the waiting
                    // `/ipc/v1/human/ask` can be matched by. `card_id` is Hub-generated and this
                    // process has never seen it.
                    if !self.ipc.resolve_human_ask(resolution.clone()) {
                        eprintln!(
                            "panel-worker: Commander decision for card `{}` arrived with no waiting \
                             `human/ask` ({})",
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
                }
            }
            HubCommand::AbortSession(command) => {
                if !self.sessions.abort(&command.session_id) {
                    eprintln!(
                        "panel-worker: abort requested for `{}` ({}), which is not running here",
                        command.session_id, command.reason
                    );
                }
            }
            HubCommand::FinalizeAcceptance(command) => {
                if let Err(error) = self.finalize(command).await {
                    eprintln!("panel-worker: finalizing the acceptance failed: {error}");
                }
            }
            HubCommand::InjectFeedback(command) => {
                // Steering a live `PiSession` arrives with the daemon's fleet work (ticket 28).
                // Until then this arm only observes the directive locally, in stderr: nothing is
                // forwarded to the session and nothing is reported back to the Hub, so a Commander
                // seeing the command leave the outbox has no evidence the agent received it.
                eprintln!(
                    "panel-worker: inject_feedback for session `{}` dropped ({} bytes): live \
                     steering is not wired into this Worker build yet",
                    command.session_id,
                    command.message.len()
                );
            }
        }
    }

    /// Record the Commander's Tier 2 approval a resolution carries, if it carries one.
    ///
    /// `AttentionResolution::tier2_approval` is `Some` **only** when the Commander allowed the
    /// operation, so a refusal grants nothing and that command keeps gating. The grant is one-shot and
    /// keyed by `(ticket_id, command signature)`: the resumed session re-issues the identical command
    /// once, and any other command still needs its own approval
    /// (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
    fn grant_tier2_approval(&self, resolution: Option<&panel_protocol::AttentionResolution>) {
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

    /// Run one accepted requirement's Stage 4 sign-off when the Hub asks for it.
    pub async fn finalize(&self, command: FinalizeAcceptanceCommand) -> Result<(), DaemonError> {
        self.verify.finalize_acceptance(command).await?;
        Ok(())
    }

    /// Offer the requirement's Stage 4 sign-off if every ticket it must land has landed.
    ///
    /// The expected set is the daemon's own durable record of the tickets the Hub dispatched
    /// ([`VerifyLoop::expected_ticket_ids`]), not a list handed in by a caller: no `HubCommand` asks
    /// for a bundle, so the worker has to decide for itself when a brief is complete — after each
    /// landing and once at startup. `Ok(None)` means "not complete yet".
    pub async fn accept_when_complete(
        &self,
        brief_id: &str,
    ) -> Result<Option<Stage4Acceptance>, DaemonError> {
        let acceptance = self
            .verify
            .accept_when_complete(
                &self.config.project_id,
                brief_id,
                &self.config.target_branch,
                &self.config.global_acceptance_cmds,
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

    /// Re-offer the sign-off for every requirement with a durable expectation that has not been
    /// offered yet.
    ///
    /// The startup half of the Stage 4 trigger: a daemon that restarted after the last ticket landed
    /// has nothing left to react to, and the Hub would otherwise wait on `AcceptanceBundleReady`
    /// forever. A requirement whose offer is already durable is skipped rather than re-bundled
    /// ([`VerifyLoop::stage4_offered`]): its event is in the outbound queue and the Hub's applied-event
    /// ledger is the retry path, so a second offer would only re-run the brief's
    /// `global_acceptance_cmds`. Run in the background, because building a bundle executes those
    /// commands and the poll loop must keep draining the Hub meanwhile.
    pub fn reconcile_stage4(&self) {
        for brief_id in self
            .verify
            .briefs_with_expectations(&self.config.project_id)
        {
            if self
                .verify
                .stage4_offered(&self.config.project_id, &brief_id)
            {
                continue;
            }
            let verify = Arc::clone(&self.verify);
            let project_id = self.config.project_id.clone();
            let target_branch = self.config.target_branch.clone();
            let acceptance_cmds = self.config.global_acceptance_cmds.clone();
            tokio::spawn(async move {
                match verify
                    .accept_when_complete(&project_id, &brief_id, &target_branch, &acceptance_cmds)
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

    /// Drive the link: reconcile, long poll, flush, back off — applying every directive it delivers.
    pub async fn run<F>(self, shutdown: F)
    where
        F: std::future::Future<Output = ()>,
    {
        if let Err(error) = self.report_baseline().await {
            eprintln!("panel-worker: the startup baseline scan failed: {error}");
        }
        // A restart may be the only thing standing between a complete requirement and its sign-off
        // card, because no directive asks for a bundle. This is that second chance.
        self.reconcile_stage4();

        let (commands_tx, mut commands_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let link = Arc::clone(&self.link);
        let ipc = Arc::clone(&self.ipc);

        // The link and the command consumer run side by side: the poll loop must keep draining the
        // Hub while a directive is being executed, exactly as the offline-queue contract assumes.
        // `shutdown` is handed to the link itself — passing an already-resolved future here would
        // end `HubLink::run` on its first `select!` and stop the poll loop the daemon exists for.
        let consumer = async {
            while let Some(envelope) = commands_rx.recv().await {
                self.dispatch(envelope).await;
            }
        };
        tokio::select! {
            _ = link.run(commands_tx, shutdown) => {}
            _ = consumer => {}
        }

        // Stop the loopback server last: an in-flight bridge submission is finished rather than
        // severed, and the 0600 token file outlives the process for the next boot.
        if let Ok(ipc) = Arc::try_unwrap(ipc) {
            ipc.shutdown().await;
        }
    }

    /// Queue one sanitized event for the Hub.
    fn emit(&self, event: WorkerEvent) {
        let mut event = event;
        if let Err(error) = self.sanitizer.scrub_and_validate(&mut event) {
            eprintln!("panel-worker: refusing to queue an unsanitized event: {error}");
            return;
        }
        if let Err(error) = self.link.enqueue(event) {
            eprintln!("panel-worker: could not queue an event for the Hub: {error}");
        }
    }

    /// Run one Stage 2 round in the background, tracked so `AbortSession` can stop it.
    async fn spawn_stage2(&self, request: Stage2RunRequest) {
        let session_id = request.session_id();
        let runner = Arc::clone(&self.runner);
        let sessions = Arc::clone(&self.sessions);
        let tracked = session_id.clone();
        let handle = tokio::spawn(async move {
            match runner.run(request).await {
                Ok(outcome) => {
                    if let Some(failure) = outcome.snapshot_teardown_failure {
                        eprintln!(
                            "panel-worker: Stage 2 session {} completed but its snapshot leaked: {failure}",
                            outcome.session_id
                        );
                    }
                }
                // The runner has already queued `Stage2Failed`; the error only needs to reach the log.
                Err(error) => eprintln!("panel-worker: Stage 2 session {tracked} failed: {error}"),
            }
            sessions.forget(&tracked);
        });
        self.sessions.track(session_id, handle);
    }

    /// Open the requirement's integration branch and run one ticket in the background.
    async fn spawn_ticket(
        &self,
        stage3: Stage3Request,
        ticket: panel_protocol::TicketSpec,
        resume: Option<panel_protocol::AttentionResolution>,
    ) {
        let session_id = crate::verify_loop::stage3_session_id(&ticket.brief_id, &ticket.ticket_id);
        let verify = Arc::clone(&self.verify);
        let sessions = Arc::clone(&self.sessions);
        let project_id = self.config.project_id.clone();
        let landed_brief_id = ticket.brief_id.clone();
        let target_branch = self.config.target_branch.clone();
        let acceptance_cmds = self.config.global_acceptance_cmds.clone();
        let tracked = session_id.clone();
        let handle = tokio::spawn(async move {
            if let Err(error) = verify.start_stage3(&stage3).await {
                eprintln!(
                    "panel-worker: could not open the integration branch for {}: {error}",
                    stage3.brief_id
                );
                sessions.forget(&tracked);
                return;
            }
            match verify
                .run_ticket(stage3_run_request(&project_id, ticket, resume))
                .await
            {
                Ok(landed) => {
                    if let Some(failure) = landed.worktree_teardown_failure {
                        eprintln!(
                            "panel-worker: ticket {} landed but its worktree leaked: {failure}",
                            landed.ticket_id
                        );
                    }
                    // The Stage 4 trigger: a landing may be the last one, and nothing in the
                    // protocol asks for the bundle, so the Worker offers it here.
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
                // `run_ticket` already queued `TicketFailed` when the budget ran out.
                Err(error) => eprintln!("panel-worker: ticket session {tracked} failed: {error}"),
            }
            sessions.forget(&tracked);
        });
        self.sessions.track(session_id, handle);
    }
}

/// The Stage 2.1 prompt: what to explore, and the exact declaration that must be submitted.
pub fn stage2_explore_prompt(brief: &RequirementBrief) -> String {
    format!(
        "You are the local Stage 2.1 explorer for requirement `{brief_id}`: {title}.\n\
         Goal: {goal}\n\
         Target modules: {modules}\n\
         Constraints:\n{constraints}\n\
         \n\
         Work inside this read-only snapshot only. Explore the code, then submit a sanitized \
         `RepoBaselineFacts` plus your own `ProposalBody` with `POST $PANEL_IPC_URL/ipc/v1/stage2/\
         submit-explore`, carrying the `X-Panel-Ipc-Token` header and `session_id` = $PANEL_SESSION_ID. \
         Cite repository paths as `<REPO_ROOT>/...`; a `422` answer names the exact violations to fix \
         in the same turn.",
        brief_id = brief.brief_id,
        title = brief.title,
        goal = brief.goal,
        modules = brief.target_modules.join(", "),
        constraints = brief
            .constraints
            .iter()
            .map(|constraint| format!("- {constraint}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The Stage 2.3 prompt: compare the two proposals and decompose the ticket DAG.
pub fn stage2_compare_prompt(
    brief: &RequirementBrief,
    worker_proposal: &ProposalBody,
    mcp_proposal: Option<&ProposalBody>,
) -> String {
    let external = match mcp_proposal {
        Some(proposal) => format!(
            "The blind external proposal (authored from sanitized facts alone):\n{understanding}\n",
            understanding = proposal.understanding
        ),
        None => "This requirement is on the fast track: no blind external proposal exists, so \
                 synthesize from your own exploration alone.\n"
            .to_string(),
    };
    format!(
        "You are the local Stage 2.3 comparer for requirement `{brief_id}`: {title}.\n\
         Goal: {goal}\n\
         Your Stage 2.1 proposal:\n{understanding}\n\
         {external}\
         \n\
         Compare both against the real code, adopt or reject each idea with evidence, and submit the \
         validated decision package (including the executable `TicketDAGDraft`) with `POST \
         $PANEL_IPC_URL/ipc/v1/stage2/submit-compare`, carrying the `X-Panel-Ipc-Token` header and \
         `session_id` = $PANEL_SESSION_ID. Every rejection needs a code reference, and a `422` answer \
         names the exact violations to fix.",
        brief_id = brief.brief_id,
        title = brief.title,
        goal = brief.goal,
        understanding = worker_proposal.understanding,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    #[test]
    fn a_missing_required_variable_names_itself_and_why_it_matters() {
        let error = DaemonConfig::from_lookup(env(&[])).expect_err("nothing is configured");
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

        let error = DaemonConfig::from_lookup(env(&[(REPO_ROOT_ENV, "/repo")]))
            .expect_err("the Hub URL is still missing");
        assert!(error.to_string().contains(HUB_URL_ENV), "{error}");

        let error = DaemonConfig::from_lookup(env(&[
            (REPO_ROOT_ENV, "/repo"),
            (HUB_URL_ENV, "https://hub.example.com"),
            (WORKER_ID_ENV, "work-wsl-01"),
            (NODE_TOKEN_ENV, "node-token"),
            (PROJECT_ID_ENV, "project-1"),
        ]))
        .expect_err("the agent binary has no default");
        assert!(error.to_string().contains(PI_BINARY_ENV), "{error}");
    }

    #[test]
    fn the_configuration_derives_every_path_from_the_panel_directory() {
        let config = DaemonConfig::from_lookup(env(&[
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
        ]))
        .expect("a fully configured daemon");

        assert_eq!(config.repo_root, PathBuf::from("/work/repo"));
        assert!(config.state_db_path().ends_with(".panel/worker-state.db"));
        assert!(config.ipc_token_path().ends_with(".panel/ipc.token"));
        assert_eq!(config.ipc_port, 43117);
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
    fn the_stage2_prompts_state_the_requirement_and_the_submission_call() {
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
        let proposal = ProposalBody {
            understanding: "the Hub needs a blind second opinion".to_string(),
            architecture_changes: vec![],
            interface_and_data_flow: "Worker -> Hub -> Stage 2.3".to_string(),
            ux_or_interaction_design: "no change".to_string(),
            assumptions: vec![],
            risks_and_mitigations: vec![],
            estimated_scope: panel_protocol::EstimatedScope {
                complexity: panel_protocol::ScopeComplexity::Small,
                modules_touched: vec![],
                estimated_ticket_count: 1,
            },
        };

        let explore = stage2_explore_prompt(&brief);
        assert!(explore.contains("brief-7"));
        assert!(explore.contains("deliver the blind proposal pipeline"));
        assert!(explore.contains("<REPO_ROOT>/crates/panel-hub"));
        assert!(explore.contains("/ipc/v1/stage2/submit-explore"));
        assert!(explore.contains("PANEL_SESSION_ID"));

        let compare = stage2_compare_prompt(&brief, &proposal, None);
        assert!(
            compare.contains("fast track"),
            "no external proposal means fast track"
        );
        assert!(compare.contains("the Hub needs a blind second opinion"));
        assert!(compare.contains("/ipc/v1/stage2/submit-compare"));

        let compared = stage2_compare_prompt(&brief, &proposal, Some(&proposal));
        assert!(compared.contains("blind external proposal"));
    }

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

    /// A finished task is not a session: the difference is what lets a re-dispatched ticket run again
    /// while a live one keeps its agent.
    #[tokio::test]
    async fn only_a_live_task_counts_as_a_running_session() {
        let registry = SessionRegistry::default();
        assert!(!registry.is_running("stage3-brief-7-T1"));

        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let live = tokio::spawn(async move {
            let _ = held.await;
        });
        registry.track("stage3-brief-7-T1", live);
        assert!(
            registry.is_running("stage3-brief-7-T1"),
            "a task still holding its session is running"
        );

        let ended = tokio::spawn(async {});
        for _ in 0..1_000 {
            if ended.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        registry.track("stage3-brief-7-T2", ended);
        assert!(
            !registry.is_running("stage3-brief-7-T2"),
            "a handle whose task ended is a leftover entry, not a session"
        );
        assert_eq!(
            registry.running(),
            vec!["stage3-brief-7-T1".to_string()],
            "the listing agrees with the predicate: only the live task is a session"
        );
        drop(release);
    }

    // -- the dispatch surface, against a real WAL queue ---------------------

    /// A daemon whose only live dependency is the WAL queue: every executor would spawn `pi`, so the
    /// dispatch assertions read the durable event queue instead. That is exactly the daemon's
    /// contract for the baseline report — the event is queued, and `hub_link` delivers it later.
    async fn queued_daemon(dir: &Path) -> (Daemon, Arc<HubLink>) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).expect("repo dir");
        for args in [
            vec!["init", "--initial-branch=main", "--quiet"],
            vec!["add", "-A"],
        ] {
            let _ = args;
        }
        run_git(&repo, &["init", "--initial-branch=main", "--quiet"]);
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("manifest");
        std::fs::write(repo.join("src/lib.rs"), "pub fn base() -> u8 {\n    1\n}\n")
            .expect("source");
        run_git(&repo, &["add", "-A"]);
        run_git(
            &repo,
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

        let config = DaemonConfig {
            hub_base_url: "https://hub.invalid".to_string(),
            worker_id: "work-wsl-01".to_string(),
            node_token: "node-token".to_string(),
            repo_root: repo.clone(),
            project_id: "project-7".to_string(),
            pi_binary_path: PathBuf::from("/bin/true"),
            panel_dir: dir.join(".panel"),
            custom_ca_cert_path: None,
            ipc_port: 0,
            target_branch: "main".to_string(),
            global_acceptance_cmds: vec![],
        };
        let link = Arc::new(HubLink::new(config.hub_link_config()).expect("the WAL queue opens"));

        // The executors are assembled over the real link and loopback server; no test dispatches a
        // directive that would spawn `pi`.
        let daemon = Daemon::start(config).await.expect("the daemon assembles");
        (daemon, link)
    }

    /// The events sitting in the daemon's own WAL queue, read the way `hub_link` sees them.
    fn queued_events(link: &Arc<HubLink>) -> Vec<panel_protocol::WorkerEventEnvelope> {
        let worker_id = link.config().worker_id.clone();
        let queue = link.queue();
        queue
            .pending(&worker_id, 64)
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

    /// The trimmed stdout of one `git` command in `repo`.
    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Whether `repo` has the local branch `branch`.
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
        assert!(
            !event.facts.head_commit_sha.is_empty(),
            "the scan reports the repository's HEAD"
        );
        for module in &event.facts.module_topology {
            assert!(
                !module.path.contains(dir.path().to_str().expect("utf-8")),
                "the facts are scrubbed of the local path: {module:?}"
            );
        }
        assert_eq!(
            link.state(),
            crate::hub_link::HubLinkState::Connecting,
            "queueing an event never moves the link's lifecycle"
        );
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

        assert!(
            queued_events(&link).is_empty(),
            "a Worker never reports another project's baseline"
        );
    }

    /// The daemon's own loop: it scans the baseline at startup, drives `hub_link` (which here only
    /// ever reaches an unreachable host and backs off), and stops when the shutdown signal resolves
    /// — including the loopback server it owns.
    #[tokio::test]
    async fn the_daemon_runs_the_link_until_it_is_told_to_stop() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        let started = std::time::Instant::now();
        let stopped = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            daemon.run(async {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }),
        )
        .await;
        assert!(
            stopped.is_ok(),
            "the daemon stops when its shutdown signal resolves"
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "the link keeps running until the shutdown signal, not for one poll iteration: {:?}",
            started.elapsed()
        );

        // The startup baseline scan is the first thing the link owes the Hub, even with the Hub
        // unreachable: the event is durable in the WAL queue.
        let queued = queued_events(&link);
        assert!(
            queued
                .iter()
                .any(|envelope| matches!(envelope.event, WorkerEvent::BaselineScanned(_))),
            "the startup baseline scan is queued: {queued:?}"
        );
    }

    /// The ack is the Worker's promise that a directive was executed, so it is queued after the
    /// work and never before: a crash with a retired command but no durable progress would leave the
    /// Hub believing a ticket is running forever, because reconcile only re-delivers unacked ones.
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
        assert!(
            daemon.hub_link().pending_acks().is_empty(),
            "the work alone promises nothing to the Hub"
        );
        assert_eq!(
            queued_events(&link).len(),
            1,
            "the work's own durable effect is the queued event"
        );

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
            vec!["cmd_scan".to_string()],
            "the full dispatch acks exactly the directive it executed"
        );

        // A directive for another project is answered rather than retried forever.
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

    /// The Stage 4 trigger's first half: a dispatched ticket is recorded as *expected* durably, so a
    /// crash mid-ticket leaves a requirement that still owes it instead of one that silently
    /// completes and never produces a sign-off card.
    #[tokio::test]
    async fn a_dispatched_ticket_is_persisted_as_expected_before_the_agent_runs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, link) = queued_daemon(dir.path()).await;

        // The ticket itself is deliberately unrunnable (no `owned_paths`), so the background session
        // fails immediately instead of spawning an agent; what this test is about happened before it.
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
                    all_ticket_ids: vec![],
                    ticket,
                    integration_head_sha: "0".repeat(40),
                    resume: None,
                }),
            })
            .await;

        // Read the expectation from a *fresh* loop over the same worktrees: it is on disk, not in
        // the dispatching process's memory.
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
            vec!["T1".to_string()],
            "the dispatched ticket is expected by a process that never saw the directive"
        );
        assert_eq!(
            daemon.hub_link().pending_acks(),
            vec!["cmd_ticket".to_string()]
        );
    }

    /// An answered escalation re-dispatches its ticket (`panel_hub::web_api::TicketScheduler::
    /// dispatch_resumes`), because the Hub cannot know whether the session that asked is still here.
    /// The directive must therefore start a session when the previous one ended and change nothing
    /// while one is still alive — a second `track` aborts the first task, which would kill an agent
    /// in the middle of a ticket.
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
        // The resumed directive carries the Commander's answer, exactly as the Hub sends it
        // (`panel_hub::web_api::TicketScheduler::dispatch_resumes`).
        let directive = |cmd_id: &str, seq_id: u64, resume: bool| HubCommandEnvelope {
            cmd_id: cmd_id.to_string(),
            worker_id: "work-wsl-01".to_string(),
            seq_id,
            issued_at_ms: 1_732_000_000_000,
            command: HubCommand::DispatchTicket(panel_protocol::DispatchTicketCommand {
                all_ticket_ids: vec![],
                ticket: ticket.clone(),
                integration_head_sha: head_sha.clone(),
                resume: resume.then(|| panel_protocol::AttentionResolution {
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

        // A live session for the ticket: the Commander's answer reaches it as a `DecisionReply`, so
        // the resume is a duplicate and must not replace it.
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let live = tokio::spawn(async move {
            let _ = held.await;
        });
        daemon.sessions.track(session_id.clone(), live);
        daemon.dispatch(directive("cmd_duplicate", 1, false)).await;
        // A bypassed duplicate would replace the tracked handle (aborting the live task) and run
        // `start_stage3`, which opens the requirement's integration branch. Give it every chance to
        // show itself before asserting it did not.
        let quiet = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < quiet {
            assert!(
                !branch_exists(&repo, "panel/brief-7/integration"),
                "the duplicate dispatch started a second session for a live ticket"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            release.send(()).is_ok(),
            "the duplicate dispatch aborted the live session"
        );

        // The session ends while the card is still open (a Tier 2 gate registers no waiter, so the
        // run returns and the session is gone). The same directive now starts a fresh one.
        daemon.sessions.abort(&session_id);
        assert!(!daemon.sessions.is_running(&session_id));
        daemon.dispatch(directive("cmd_resume", 2, true)).await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !branch_exists(&repo, "panel/brief-7/integration") {
            assert!(
                std::time::Instant::now() < deadline,
                "the resumed ticket never opened its integration branch: {:?}",
                daemon.running_sessions()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            daemon.hub_link().pending_acks().len() >= 2,
            "both directives are acked once the work they name is under way"
        );
    }

    /// The answer on an Escalation Resume reaches the run the directive starts, and a first
    /// dispatch's request carries none: the two halves of `panel_hub::web_api::TicketScheduler::
    /// dispatch_resumes`' payload, at the daemon's own seam.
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
        let answer = panel_protocol::AttentionResolution {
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
            None,
            "a first dispatch starts from the plain ticket contract"
        );
        let resumed = stage3_run_request("project-7", ticket, Some(answer.clone()));
        assert_eq!(
            resumed.resume,
            Some(answer),
            "an Escalation Resume starts from the Commander's answer"
        );
    }

    /// A Tier 2 approval reaches the gate on the Escalation Resume, which is that card's only
    /// delivery path: an approval is for that ticket's operation, so it is recorded before the
    /// live-session question — a session that is still up gets it too.
    ///
    /// This is the daemon half of `docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`: what the
    /// Hub sends is turned into the Worker's one-shot grant, and the gate check the resumed session
    /// then makes is answered from it.
    #[tokio::test]
    async fn a_tier2_approval_on_the_resume_arms_the_gate_and_a_refusal_does_not() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;
        let repo = daemon.config().repo_root.clone();
        let head_sha = git_stdout(&repo, &["rev-parse", "HEAD"]);
        // Deliberately unrunnable (no `owned_paths`), so the session a resume starts fails at once
        // instead of spawning an agent; what this test reads happened before it.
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
        let resolution = |approved: Option<panel_protocol::Tier2ApprovalTarget>| {
            panel_protocol::AttentionResolution {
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
            }
        };
        let resume = |resume: Option<panel_protocol::AttentionResolution>| {
            HubCommand::DispatchTicket(panel_protocol::DispatchTicketCommand {
                all_ticket_ids: vec![],
                ticket: ticket.clone(),
                integration_head_sha: head_sha.clone(),
                resume,
            })
        };

        // A refusal carries no approved operation: nothing is armed and the gate keeps gating.
        daemon.execute(resume(Some(resolution(None)))).await;
        assert_eq!(
            daemon.ipc().pending_tier2_approvals(),
            0,
            "a decision that said no never makes a command executable"
        );

        // The approval does, keyed by ticket and command.
        daemon
            .execute(resume(Some(resolution(Some(
                panel_protocol::Tier2ApprovalTarget {
                    brief_id: None,
                    ticket_id: "T1".to_string(),
                    tool_name: "bash".to_string(),
                    target: "git push origin main".to_string(),
                },
            )))))
            .await;
        assert_eq!(
            daemon.ipc().pending_tier2_approvals(),
            1,
            "the resumed directive's approval is the Worker's one-shot grant"
        );
    }

    /// A `DecisionReply` that carries an approval is the grant, not an answer: a Tier 2 card has no
    /// ask waiter, so delivering it to the session's oldest open `/ipc/v1/human/ask` would answer
    /// somebody else's question (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
    ///
    /// Defence in depth, not a production path: the shipped Hub sends no `DecisionReply` for a
    /// `Tier2ApprovalGate` card at all (`TicketScheduler::reply_to_worker` returns early for that
    /// kind) and a Tier 2 card can never enter a Quick Batch, so the approval always arrives on the
    /// Escalation Resume. The arm is kept because a Hub that did reply would otherwise deliver a
    /// Commander's approval into an unrelated ask; this test is what pins that down.
    #[tokio::test]
    async fn a_tier2_approval_on_a_reply_arms_the_gate_and_answers_no_ask() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (daemon, _link) = queued_daemon(dir.path()).await;

        daemon
            .execute(HubCommand::DecisionReply(
                panel_protocol::DecisionReplyCommand {
                    resolutions: vec![panel_protocol::AttentionResolution {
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
        assert_eq!(
            daemon.ipc().pending_human_asks(),
            0,
            "the approval neither waits on nor answers an ask"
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
}
