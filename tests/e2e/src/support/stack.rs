//! The booted platform: one temporary repository, one Hub over TLS, one `solution-mcp`, one Worker.
//!
//! [`Stack::boot`] assembles the real components in the order a deployment would — the external MCP
//! server first (the Hub needs its URL), then the Hub, then a Commander session that binds the
//! repository to the Worker — and leaves the Worker to the scenario, because a scenario decides what
//! the agent is going to do before the first Stage 2 session starts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use panel_protocol::{ProposalBody, TicketStatus, CARD_OPTION_FINISH_GRILL};
use panel_worker::{DaemonConfig, ProjectConfig, DEFAULT_MAX_CONCURRENT_SESSIONS};

use crate::support::gate::TcpGate;
use crate::support::hub::{CommanderClient, HubServer};
use crate::support::mcp::McpStand;
use crate::support::pi_script::{PiScript, SCRIPT_FILE_NAME, STATE_DIR_ENV, STATE_DIR_NAME};
use crate::support::repo::TempRepo;
use crate::support::worker::Worker;

/// The Worker identity the Hub knows.
pub const WORKER_NAME: &str = "work-e2e-01";
/// The Worker `Node Token` the Hub issues and the Worker is configured with.
pub const NODE_TOKEN: &str = "node_e2e_01_8f2b6c41";

/// Whether this test binary has already booted a [`Stack`].
///
/// [`Stack::boot`] publishes the agent's state directory through `PANEL_E2E_DIR` (the scripted child
/// inherits this process's environment, and that variable is the only channel into a child the
/// production spawn code builds), which mutates process-global state. That is sound here for exactly
/// one reason: **one [`Stack`] per test binary** — every scenario is its own binary with exactly one
/// `#[tokio::test]`, so nothing races a second boot. This flag states the invariant where it is
/// relied on and fails loudly if a future scenario adds a second `Stack` to one binary.
static STACK_BOOTED: AtomicBool = AtomicBool::new(false);

/// Everything a scenario drives.
pub struct Stack {
    /// The temporary multi-module repository.
    pub repo: TempRepo,
    /// The controlled `solution-mcp` endpoint.
    pub mcp: McpStand,
    /// The Hub, served over TLS.
    pub hub: HubServer,
    /// The severable network path between the Worker and the Hub.
    pub gate: TcpGate,
    /// A logged-in Commander session (the console's REST identity).
    pub commander: CommanderClient,
    /// The project the repository is bound to.
    pub project_id: String,
    /// `<temp>/.panel-e2e`, where the agent script and its records live.
    pub state_root: PathBuf,
    /// The Worker daemon, once a scenario starts it.
    pub worker: Option<Worker>,
}

impl Stack {
    /// Boot the platform up to (but not including) the Worker.
    pub async fn boot(mcp_proposal: ProposalBody) -> Self {
        assert!(
            !STACK_BOOTED.swap(true, Ordering::SeqCst),
            "one Stack per test binary: PANEL_E2E_DIR is process-global, so a second boot would \
             repoint the first stack's agent child at the wrong state directory"
        );
        let repo = TempRepo::init();
        let state_root = repo.temp_dir().join(STATE_DIR_NAME);
        std::fs::create_dir_all(&state_root).expect("state dir");
        // The agent child inherits the harness's environment, and this is the fallback that keeps a
        // reclaimed working directory from looking like an agent that never spoke. Process-global,
        // which is why `STACK_BOOTED` above enforces one Stack per binary.
        std::env::set_var(STATE_DIR_ENV, &state_root);

        let mcp = McpStand::start(mcp_proposal).await;
        let db_path = repo.temp_dir().join("panel-hub.sqlite3");
        let hub = HubServer::boot(
            repo.temp_dir(),
            db_path.clone(),
            WORKER_NAME,
            NODE_TOKEN,
            &mcp.url,
            &mcp.token,
        )
        .await;
        let gate = TcpGate::start(([127, 0, 0, 1], hub.port()).into()).await;
        let commander = hub.commander().await;

        let (status, project) = commander
            .post(
                "/api/v1/projects",
                serde_json::json!({ "name": "panel-e2e", "worker_id": hub.worker_id }),
            )
            .await;
        assert!(
            (200..300).contains(&status),
            "the project must bind to the Worker: {status} {project}"
        );
        let project_id = project["project_id"]
            .as_str()
            .expect("the project route answers an id")
            .to_string();
        assert!(
            project_id.starts_with("project_")
                && project_id.len() == "project_".len() + 16
                && project_id["project_".len()..]
                    .chars()
                    .all(|ch| ch.is_ascii_hexdigit()),
            "the Hub must mint a real `project_<16 hex>` identifier, got `{project_id}`"
        );

        Self {
            repo,
            mcp,
            hub,
            gate,
            commander,
            project_id,
            state_root,
            worker: None,
        }
    }

    /// The script file the agent child reads.
    pub fn script_path(&self) -> PathBuf {
        self.state_root.join(SCRIPT_FILE_NAME)
    }

    /// The L1 bridge entry point the scripted agent runs to submit Stage 2.
    ///
    /// `packages/pi-panel-bridge` is the shipped extension; this entry point loads it with the
    /// session's own `PANEL_*` environment. It lives in the pnpm package (`tests/e2e/web`), which is
    /// the suite's TypeScript half, so `pnpm -r typecheck` covers it at the console's own bar.
    pub fn bridge_entry() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("web")
            .join("bridge")
            .join("submit_stage2.ts")
    }

    /// The L1 bridge entry point the scripted agent runs to ask the `tool_call` hook about a write.
    ///
    /// Same extension, same `PANEL_*` environment; it executes the hook `pi` would have run before
    /// the write instead of a tool.
    pub fn gate_entry() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("web")
            .join("bridge")
            .join("tool_call_gate.ts")
    }

    /// Write (or replace) the script the next managed session will execute.
    ///
    /// Both L1 entry points are filled in here rather than by each scenario: every Stage 2 submission
    /// goes through `packages/pi-panel-bridge` and every out-of-bounds write attempt is judged by its
    /// hook, so no scenario can forget either.
    pub fn write_script(&self, mut script: PiScript) {
        script.bridge_cli = Some(Self::bridge_entry());
        script.gate_cli = Some(Self::gate_entry());
        std::fs::write(
            self.script_path(),
            serde_json::to_string_pretty(&script).expect("the script serialises"),
        )
        .expect("write the agent script");
    }

    /// Read the current script, hand it to `edit`, and write it back.
    ///
    /// A scenario that adds behaviour mid-run (a second requirement's ticket scripts) goes through the
    /// same accessor the writer uses, so the child never sees a script no test wrote and no test
    /// hand-parses the file the child reads.
    pub fn edit_script<F>(&self, edit: F)
    where
        F: FnOnce(&mut PiScript),
    {
        let raw = std::fs::read_to_string(self.script_path()).expect("the agent script is on disk");
        let mut script: PiScript = serde_json::from_str(&raw).expect("the agent script parses");
        edit(&mut script);
        self.write_script(script);
    }

    /// The directory the agent child records what it did in.
    pub fn agent_state(&self) -> PathBuf {
        self.state_root.join("state")
    }

    /// The `pi` binary the Worker spawns: this crate's `scripted-pi`.
    pub fn pi_binary() -> PathBuf {
        if let Ok(path) = std::env::var("CARGO_BIN_EXE_scripted-pi") {
            return PathBuf::from(path);
        }
        // A direct `cargo run --test` invocation does not export it; fall back to the profile dir
        // beside the running test binary.
        let exe = std::env::current_exe().expect("the test binary path");
        exe.parent()
            .and_then(Path::parent)
            .map(|profile| profile.join("scripted-pi"))
            .expect("a cargo target profile directory")
    }

    /// The Worker configuration for this stack.
    pub fn worker_config(&self) -> DaemonConfig {
        let acceptance_cmds =
            vec!["bash scripts/check.sh crates/delta/src/lib.rs delta_feature".to_string()];
        let project = ProjectConfig {
            project_id: self.project_id.clone(),
            name: "panel-e2e".to_string(),
            repo_root: self.repo.root().to_path_buf(),
            target_branch: "main".to_string(),
            acceptance_cmds: acceptance_cmds.clone(),
            sandbox_writable_paths: Vec::new(),
            max_acceptance_fix_attempts: None,
        };
        DaemonConfig {
            hub_base_url: self.gate.base_url(),
            worker_id: self.hub.worker_id.clone(),
            node_token: self.hub.node_token.clone(),
            repo_root: self.repo.root().to_path_buf(),
            project_id: self.project_id.clone(),
            pi_binary_path: Self::pi_binary(),
            panel_dir: self.repo.temp_dir().join("panel-home"),
            custom_ca_cert_path: Some(self.hub.ca_cert_path.clone()),
            ipc_port: 0,
            target_branch: "main".to_string(),
            global_acceptance_cmds: acceptance_cmds,
            projects: vec![project],
            max_concurrent_sessions: DEFAULT_MAX_CONCURRENT_SESSIONS,
            bridge_extension_path: None,
            worker_config_path: None,
            worktrees_dir: Some(self.repo.temp_dir().join("worktrees")),
            implement_flow_timeout: None,
            idle_notify_min_turn_secs: None,
            long_tool_threshold_secs: None,
            sanitizer_enabled: false,
            worktree_exclude_symlinks: vec!["target".to_string()],
            sandbox_mode: panel_worker::SandboxMode::Off,
            sandbox_writable_paths: Vec::new(),
            max_acceptance_fix_attempts: panel_worker::daemon::DEFAULT_MAX_ACCEPTANCE_FIX_ATTEMPTS,
        }
    }

    /// Start the Worker daemon; its startup `ProjectSync` and baseline scan run inside
    /// [`panel_worker::Daemon::run`].
    pub async fn start_worker(&mut self) {
        self.start_worker_with(self.worker_config()).await;
    }

    /// Start the Worker daemon with an explicit [`DaemonConfig`].
    pub async fn start_worker_with(&mut self, config: DaemonConfig) {
        if self.worker.is_some() {
            return;
        }
        let worker = Worker::start(config).await;
        self.worker = Some(worker);
    }

    /// Detach the running [`Worker`] handle (for shutdown or crash-abort tests).
    pub fn take_worker(&mut self) -> Option<Worker> {
        self.worker.take()
    }

    /// The running Worker, panicking when the scenario forgot to start it.
    pub fn worker(&self) -> &Worker {
        self.worker
            .as_ref()
            .expect("the scenario must start the Worker first")
    }
}

/// Poll `check` until it is true, or panic with `what` after `timeout`.
///
/// Every transition in this platform is asynchronous (a long poll waking, a Stage 2 round finishing,
/// a ticket landing), so the scenarios wait on observable state rather than sleeping for a fixed
/// budget: the assertion is the condition, and the timeout only bounds the failure.
pub async fn wait_for<F, Fut>(what: &str, timeout: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out after {timeout:?} waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The card ids in the inbox, by kind, for the kind a scenario is waiting on.
pub async fn open_cards_of_kind(stack: &Stack, kind: &str) -> Vec<String> {
    stack
        .commander
        .inbox()
        .await
        .get("cards")
        .and_then(serde_json::Value::as_array)
        .map(|cards| {
            cards
                .iter()
                .filter(|card| card.get("kind").and_then(|value| value.as_str()) == Some(kind))
                .filter_map(|card| card.get("card_id").and_then(|value| value.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Wait for a `stage2_grill` card and resolve it with `CARD_OPTION_WRAP_UP_GRILL` (or legacy `CARD_OPTION_FINISH_GRILL`).
pub async fn wait_and_finish_grill(stack: &Stack) {
    wait_for("stage2_grill card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(stack, "stage2_grill").await.is_empty()
    })
    .await;
    let cards = stack
        .commander
        .inbox()
        .await
        .get("cards")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let card = cards
        .into_iter()
        .find(|c| c.get("kind").and_then(|v| v.as_str()) == Some("stage2_grill"))
        .expect("stage2_grill card");
    let grill_card = card
        .get("card_id")
        .and_then(|v| v.as_str())
        .expect("card_id")
        .to_string();
    let has_wrap_up = card
        .get("options")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|opts| {
            opts.iter().any(|o| {
                o.get("option_id").and_then(|v| v.as_str())
                    == Some(panel_protocol::CARD_OPTION_WRAP_UP_GRILL)
            })
        });
    let option_id = if has_wrap_up {
        panel_protocol::CARD_OPTION_WRAP_UP_GRILL
    } else {
        CARD_OPTION_FINISH_GRILL
    };
    let (status, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{grill_card}/resolve"),
            serde_json::json!({ "chosen_option_id": option_id }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "{option_id} must succeed: {status} {res}"
    );
}

/// The default budget for one asynchronous transition (a long poll wake-up, a Stage 2 round, a
/// ticket landing). Generous enough for a loaded CI host, small enough to fail a hung suite.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(90);

/// Read the hub's persisted ticket rows for `brief_id` as `(ticket_id, status)` pairs.
///
/// The status is the typed [`TicketStatus`], not its `Debug` spelling: an assertion written against
/// a renamed variant then fails to compile instead of passing on a string nobody compares.
pub async fn ticket_statuses(stack: &Stack, brief_id: &str) -> Vec<(String, TicketStatus)> {
    stack
        .hub
        .db
        .tickets(brief_id)
        .await
        .expect("read the ticket rows")
        .into_iter()
        .map(|row| (row.ticket_id, row.status))
        .collect()
}
