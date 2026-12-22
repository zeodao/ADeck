//! Scenario 17 — Worker Harness Hardening (`ADR-0022`):
//!
//! * **Scenario A:** Stage 3 global acceptance red -> bounded live self-repair -> green Stage 4 bundle.
//! * **Scenario B:** Stage 3 global acceptance budget exhausted -> red Stage 4 bundle fallback.
//! * **Scenario C:** Unified Linux `Landlock` sandbox (`__sandbox-exec`): cross-directory read
//!   allowed, worktree & `.git` writable, `<repo_root>` business files write-protected (`EACCES`).
//! * **Scenario D:** Cloud-initiated `POST /api/v1/projects/{project_id}/inspect` reports
//!   deterministic `ProjectHealthFinding`s without opening any `AttentionCard`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use panel_e2e::support::fixtures::mcp_proposal;
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{AcceptanceGatePhase, ProjectHealthCode, WorkerEvent, WorkerEventEnvelope};
use panel_worker::drivers::{
    AgentDriver, AgentTelemetryEvent, DriverError, ManagedAgentSession, PiSessionIdentity,
    SpawnConfig,
};
use panel_worker::implement_flow_runner::{
    AgentSpawnDefaults, ImplementFlowMode, ImplementFlowRunOutcome, ImplementFlowRunner,
};
use panel_worker::{
    wrap_command, HubLinkError, ManagedSandboxSpec, OutboundEventSink, SandboxMode,
    SandboxProbeStatus, Sanitizer, SanitizerConfig, WorktreeManager,
};
use serde_json::{json, Value};
use tokio::sync::broadcast;

fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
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

fn init_temp_git_repo(repo: &Path) {
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn base() -> u32 { 1 }\n").unwrap();
    git_in(repo, &["init", "-b", "main"]);
    git_in(repo, &["config", "user.email", "e2e@example.com"]);
    git_in(repo, &["config", "user.name", "E2E"]);
    git_in(repo, &["add", "-A"]);
    git_in(repo, &["commit", "-m", "initial"]);
}

struct ScriptedTurn {
    action: Box<dyn FnOnce(&Path) + Send>,
}

struct ScriptedSession {
    cwd: PathBuf,
    events: broadcast::Sender<AgentTelemetryEvent>,
    turns: StdMutex<VecDeque<ScriptedTurn>>,
    session_id: String,
}

impl ManagedAgentSession for ScriptedSession {
    fn send_prompt<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        _message: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self.events.send(AgentTelemetryEvent::SessionStarted {
                session_id: self.session_id.clone(),
            });
            if let Some(turn) = self.turns.lock().unwrap().pop_front() {
                (turn.action)(&self.cwd);
            }
            let _ = self.events.send(AgentTelemetryEvent::SessionSettled {
                session_id: self.session_id.clone(),
                aborted: false,
            });
            Ok(())
        })
    }

    fn inject_feedback<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        _message: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self.events.send(AgentTelemetryEvent::SessionStarted {
                session_id: self.session_id.clone(),
            });
            if let Some(turn) = self.turns.lock().unwrap().pop_front() {
                (turn.action)(&self.cwd);
            }
            let _ = self.events.send(AgentTelemetryEvent::SessionSettled {
                session_id: self.session_id.clone(),
                aborted: false,
            });
            Ok(())
        })
    }

    fn abort<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self.events.send(AgentTelemetryEvent::ProcessExited {
                session_id: self.session_id.clone(),
            });
            Ok(())
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
        self.events.subscribe()
    }

    fn session_identity<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<PiSessionIdentity>, DriverError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { Ok(None) })
    }
}

struct ScriptedDriver {
    turns: StdMutex<VecDeque<ScriptedTurn>>,
}

impl AgentDriver for ScriptedDriver {
    fn spawn<'life0, 'async_trait>(
        &'life0 self,
        cfg: SpawnConfig,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Box<dyn ManagedAgentSession>, DriverError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let (events, _) = broadcast::channel(32);
            let turns = std::mem::take(&mut *self.turns.lock().unwrap());
            Ok(Box::new(ScriptedSession {
                cwd: cfg.cwd,
                events,
                turns: StdMutex::new(turns),
                session_id: cfg.session_id,
            }) as Box<dyn ManagedAgentSession>)
        })
    }
}

struct RecordingSink {
    events: StdMutex<Vec<WorkerEvent>>,
}

impl OutboundEventSink for RecordingSink {
    fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
        let mut guard = self.events.lock().unwrap();
        let seq_id = (guard.len() + 1) as u64;
        guard.push(event.clone());
        Ok(WorkerEventEnvelope {
            seq_id,
            worker_id: "worker-e2e".to_string(),
            emitted_at_ms: 1_732_000_000_000,
            event,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenario_a_and_b_stage3_acceptance_self_repair_and_circuit_breaker() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    init_temp_git_repo(&repo);

    let project_id = "proj-wh";
    let brief_id = "brief-wh-a";
    let worktrees = WorktreeManager::with_worktrees_dir(&repo, dir.path().join("wt"));
    let integration_branch = format!("panel/{brief_id}/integration");
    let wt = worktrees
        .ensure_integration_worktree(project_id, brief_id, "main", None)
        .await
        .unwrap();
    let spec_path = wt.join(format!(".scratch/{brief_id}/spec.md"));
    fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
    fs::write(&spec_path, "# Spec\n").unwrap();

    // Scenario A: initial complete fails `test -f gate_ok.txt`, repair creates it and passes.
    let driver_a = Arc::new(ScriptedDriver {
        turns: StdMutex::new(VecDeque::from(vec![
            ScriptedTurn {
                action: Box::new(|cwd| {
                    let flow_dir = cwd.join(".pi/matt-implement/brief-wh-a");
                    fs::create_dir_all(&flow_dir).unwrap();
                    fs::write(
                        flow_dir.join("ledger.md"),
                        "---\nstate: complete\nfinal: ready (r1)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                    )
                    .unwrap();
                }),
            },
            ScriptedTurn {
                action: Box::new(|cwd| {
                    fs::write(cwd.join("gate_ok.txt"), "ok\n").unwrap();
                    git_in(cwd, &["add", "gate_ok.txt"]);
                    git_in(cwd, &["commit", "-m", "fix gate"]);
                    let flow_dir = cwd.join(".pi/matt-implement/brief-wh-a");
                    fs::write(
                        flow_dir.join("ledger.md"),
                        "---\nstate: complete\nfinal: ready (r2)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                    )
                    .unwrap();
                }),
            },
        ])),
    });
    let sink_a = Arc::new(RecordingSink {
        events: StdMutex::new(Vec::new()),
    });
    let runner_a = ImplementFlowRunner::new(
        worktrees.clone(),
        driver_a,
        sink_a.clone(),
        Sanitizer::new(SanitizerConfig::new(&repo, dir.path())),
        AgentSpawnDefaults {
            ipc_url: "http://127.0.0.1:1".to_string(),
            ipc_token: "tok".to_string(),
            pi_binary_path: PathBuf::from("/bin/true"),
        },
    )
    .with_ledger_poll_interval(Duration::from_millis(5))
    .with_agent_turn_timeout(Duration::from_secs(5))
    .with_max_acceptance_fix_attempts(2);

    let outcome_a = runner_a
        .run_session(
            project_id,
            brief_id,
            spec_path.to_str().unwrap(),
            &integration_branch,
            "main",
            &["test -f gate_ok.txt".to_string()],
            ImplementFlowMode::Initial,
        )
        .await
        .expect("scenario A run_session");
    match outcome_a {
        ImplementFlowRunOutcome::Completed { bundle, .. } => {
            assert!(bundle.unwrap().global_verify_report.passed);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    let phases: Vec<AcceptanceGatePhase> = sink_a
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            WorkerEvent::ImplementFlowLedgerUpdated(u) => {
                u.snapshot.acceptance_gate.map(|g| g.phase)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        phases,
        vec![
            AcceptanceGatePhase::Checking,
            AcceptanceGatePhase::Repairing,
            AcceptanceGatePhase::Checking,
        ]
    );

    // Scenario B: budget exhausted -> red AcceptanceBundle emitted cleanly without infinite loop.
    let brief_b = "brief-wh-b";
    let wt_b = worktrees
        .ensure_integration_worktree(project_id, brief_b, "main", None)
        .await
        .unwrap();
    let spec_b = wt_b.join(format!(".scratch/{brief_b}/spec.md"));
    fs::create_dir_all(spec_b.parent().unwrap()).unwrap();
    fs::write(&spec_b, "# Spec B\n").unwrap();

    let driver_b = Arc::new(ScriptedDriver {
        turns: StdMutex::new(VecDeque::from(vec![
            ScriptedTurn {
                action: Box::new(|cwd| {
                    let flow_dir = cwd.join(".pi/matt-implement/brief-wh-b");
                    fs::create_dir_all(&flow_dir).unwrap();
                    fs::write(
                        flow_dir.join("ledger.md"),
                        "---\nstate: complete\nfinal: ready (r1)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                    )
                    .unwrap();
                }),
            },
            ScriptedTurn {
                action: Box::new(|cwd| {
                    fs::write(cwd.join("still_red.txt"), "1\n").unwrap();
                    git_in(cwd, &["add", "still_red.txt"]);
                    git_in(cwd, &["commit", "-m", "attempt 1"]);
                    let flow_dir = cwd.join(".pi/matt-implement/brief-wh-b");
                    fs::write(
                        flow_dir.join("ledger.md"),
                        "---\nstate: complete\nfinal: ready (r2)\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                    )
                    .unwrap();
                }),
            },
        ])),
    });
    let sink_b = Arc::new(RecordingSink {
        events: StdMutex::new(Vec::new()),
    });
    let runner_b = ImplementFlowRunner::new(
        worktrees,
        driver_b,
        sink_b,
        Sanitizer::new(SanitizerConfig::new(&repo, dir.path())),
        AgentSpawnDefaults {
            ipc_url: "http://127.0.0.1:1".to_string(),
            ipc_token: "tok".to_string(),
            pi_binary_path: PathBuf::from("/bin/true"),
        },
    )
    .with_ledger_poll_interval(Duration::from_millis(5))
    .with_agent_turn_timeout(Duration::from_secs(5))
    .with_max_acceptance_fix_attempts(1);

    let outcome_b = runner_b
        .run_session(
            project_id,
            brief_b,
            spec_b.to_str().unwrap(),
            &format!("panel/{brief_b}/integration"),
            "main",
            &["false".to_string()],
            ImplementFlowMode::Initial,
        )
        .await
        .expect("scenario B run_session");
    match outcome_b {
        ImplementFlowRunOutcome::Completed { bundle, .. } => {
            assert!(!bundle.unwrap().global_verify_report.passed);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn scenario_c_landlock_sandbox_allows_cross_dir_read_and_protects_repo_root() {
    let probe = SandboxProbeStatus::probe();
    if !probe.supported {
        eprintln!("skipping scenario C: {}", probe.detail);
        return;
    }

    let target_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target");
    let worker_bin = target_root.join("debug").join("panel-worker");
    if !worker_bin.exists() {
        let status = std::process::Command::new("cargo")
            .args(["build", "-p", "panel-worker", "--bin", "panel-worker"])
            .status()
            .expect("cargo build panel-worker");
        assert!(status.success());
    }
    let tmp = tempfile::Builder::new()
        .prefix("e2e-landlock-")
        .tempdir_in(&target_root)
        .unwrap();

    let repo = tmp.path().join("repo");
    let worktrees = tmp.path().join("worktrees");
    let sibling = tmp.path().join("sibling-docs");
    let home = tmp.path().join("home");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn untouched() {}\n").unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("spec.txt"), "sibling-readable\n").unwrap();

    let mut spec = ManagedSandboxSpec::new(
        SandboxMode::Required,
        repo.clone(),
        worktrees.clone(),
        "proj-e2e",
        Some("brief-c".to_string()),
    );
    spec.worker_binary = worker_bin;
    spec.home_dir = Some(home);

    let wt_file = worktrees.join("proj-e2e/wt.txt");
    let git_file = repo.join(".git/e2e-marker");
    let blocked_file = repo.join("src/lib.rs");
    let script = format!(
        "set -e
         cat '{sibling}' >/dev/null
         cat '{blocked}' >/dev/null
         echo ok > '{wt}'
         echo ok > '{git}'
         echo hacked > '{blocked}' 2>/dev/null && exit 99
         exit 0",
        sibling = sibling.join("spec.txt").display(),
        blocked = blocked_file.display(),
        wt = wt_file.display(),
        git = git_file.display(),
    );

    let (prog, args) = wrap_command(
        Some(&spec),
        std::ffi::OsStr::new("/bin/sh"),
        &[OsString::from("-c"), OsString::from(script)],
    )
    .unwrap();
    let output = std::process::Command::new(prog)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "landlock child failed ({}): stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(wt_file.exists());
    assert!(git_file.exists());
    assert_eq!(
        fs::read_to_string(&blocked_file).unwrap(),
        "pub fn untouched() {}\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenario_d_cloud_project_inspect_reports_health_findings_without_cards() {
    let mut stack = Stack::boot(mcp_proposal()).await;

    // Create an oversized AGENTS.md with a broken relative link on main.
    let mut bloated = String::from("# Agents\nSee [missing](docs/does-not-exist.md).\n");
    for i in 0..310 {
        bloated.push_str(&format!("line {i}\n"));
    }
    stack.repo.write("AGENTS.md", &bloated);
    stack
        .repo
        .commit_all("add bloated agents doc with broken link");

    let mut cfg = stack.worker_config();
    cfg.projects[0].acceptance_cmds.clear();
    cfg.global_acceptance_cmds.clear();
    stack.start_worker_with(cfg).await;

    let (before_status, before_inbox): (u16, Value) =
        stack.commander.get("/api/v1/attention-inbox").await;
    assert_eq!(before_status, 200);
    let before_count = before_inbox["cards"].as_array().unwrap().len();

    let (inspect_status, inspect_body) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/inspect", stack.project_id),
            json!({}),
        )
        .await;
    assert_eq!(inspect_status, 202, "{inspect_body}");
    assert_eq!(inspect_body["queued"], true);

    wait_for(
        "health_findings populated on project detail",
        STEP_TIMEOUT,
        || async {
            let (st, detail) = stack
                .commander
                .get(&format!("/api/v1/projects/{}", stack.project_id))
                .await;
            if st != 200 {
                return false;
            }
            let Some(findings) = detail["project"]["baseline_facts"]["health_findings"].as_array()
            else {
                return false;
            };
            let codes: Vec<&str> = findings.iter().filter_map(|f| f["code"].as_str()).collect();
            codes.contains(&"agents_doc_bloat")
                && codes.contains(&"agents_doc_broken_link")
                && codes.contains(&"missing_acceptance_cmds")
        },
    )
    .await;

    let (_, after_inbox): (u16, Value) = stack.commander.get("/api/v1/attention-inbox").await;
    assert_eq!(
        after_inbox["cards"].as_array().unwrap().len(),
        before_count,
        "inspect must not open any AttentionCard"
    );
    let _ = ProjectHealthCode::AgentsDocBloat;
}
