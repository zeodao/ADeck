//! Scenario 18 — First-Class Acceptance Guide Projection & Graded Unseal (`ADR-0023`):
//!
//! Verifies that `.scratch/<brief_id>/acceptance-guide.md` is read verbatim from disk by
//! `ImplementFlowRunner` (exempt from `Sanitizer` redaction even when `sanitizer.enabled = true`),
//! survives Stage 3 completion and Stage 4 `Reject & Rework` unseal/re-seal cycles, and is
//! projected verbatim onto `panel-hub`'s `GET /api/v1/briefs/{brief_id}` response alongside the
//! updated `head_commit_sha`.

use std::collections::VecDeque;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use panel_e2e::support::fixtures::mcp_proposal;
use panel_e2e::support::stack::Stack;
use panel_protocol::wire::WorkerEventBatch;
use panel_protocol::{WorkerEvent, WorkerEventEnvelope};
use panel_worker::drivers::{
    AgentDriver, AgentTelemetryEvent, DriverError, ManagedAgentSession, PiSessionIdentity,
    SpawnConfig,
};
use panel_worker::implement_flow_runner::{
    AgentSpawnDefaults, ImplementFlowMode, ImplementFlowRunOutcome, ImplementFlowRunner,
};
use panel_worker::{HubLinkError, OutboundEventSink, Sanitizer, SanitizerConfig, WorktreeManager};
use serde_json::{json, Value};
use tokio::sync::broadcast;

fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "E2E")
        .env("GIT_AUTHOR_EMAIL", "e2e@example.com")
        .env("GIT_COMMITTER_NAME", "E2E")
        .env("GIT_COMMITTER_EMAIL", "e2e@example.com")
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
        Box::pin(async move { Ok(()) })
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
            let turn = self.turns.lock().unwrap().pop_front();
            let turns = turn.into_iter().collect();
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
    next_seq: StdMutex<u64>,
    events: StdMutex<Vec<WorkerEventEnvelope>>,
}

impl RecordingSink {
    fn drain(&self) -> Vec<WorkerEventEnvelope> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl OutboundEventSink for RecordingSink {
    fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
        let mut seq = self.next_seq.lock().unwrap();
        *seq += 1;
        let seq_id = *seq;
        let mut guard = self.events.lock().unwrap();
        let envelope = WorkerEventEnvelope {
            seq_id,
            worker_id: "worker-e2e".to_string(),
            emitted_at_ms: 1_732_000_000_000 + seq_id as i64,
            event,
        };
        guard.push(envelope.clone());
        Ok(envelope)
    }
}

async fn post_worker_events(stack: &Stack, events: Vec<WorkerEventEnvelope>) {
    let ca_pem = fs::read(&stack.hub.ca_cert_path).expect("read hub ca cert");
    let cert = reqwest::Certificate::from_pem(&ca_pem).expect("parse ca pem");
    let client = reqwest::Client::builder()
        .add_root_certificate(cert)
        .build()
        .expect("build tls client");
    let worker_id = stack.hub.worker_id.clone();
    let events: Vec<WorkerEventEnvelope> = events
        .into_iter()
        .map(|mut ev| {
            ev.worker_id = worker_id.clone();
            ev
        })
        .collect();
    let batch = WorkerEventBatch {
        worker_id,
        ack_cmd_ids: vec![],
        events,
    };
    let resp = client
        .post(format!("{}/api/v1/worker/events", stack.hub.base_url))
        .bearer_auth(&stack.hub.node_token)
        .json(&batch)
        .send()
        .await
        .expect("post worker events");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(status.is_success(), "status={status} body={body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acceptance_guide_closed_loop_through_hub_and_stage4_rework() {
    let stack = Stack::boot(mcp_proposal()).await;
    let project_id = stack.project_id.clone();

    let repo = stack.repo.root().to_path_buf();
    let head_sha = git_in(&repo, &["rev-parse", "HEAD"]);
    let brief_id = "brief-ag-e2e".to_string();

    // Create a brief on Hub so REST/SSE ledger projection attaches to a real row.
    let (create_status, created): (u16, Value) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{project_id}/briefs"),
            json!({
                "brief": {
                    "project_id": project_id,
                    "brief_id": brief_id,
                    "title": "Acceptance Guide Closed Loop",
                    "goal": "Verify verbatim acceptance guide projection across rework",
                    "target_modules": ["<REPO_ROOT>/src"],
                    "constraints": [],
                    "fast_track": true,
                    "created_at_ms": 1_732_000_000_000_i64
                },
                "head_commit_sha": head_sha
            }),
        )
        .await;
    assert_eq!(create_status, 201, "{created}");
    stack
        .hub
        .db
        .set_brief_stage(&brief_id, panel_protocol::WorkflowStage::Implement)
        .await
        .expect("move brief to implement");

    let dir = tempfile::tempdir().unwrap();
    let worktrees = WorktreeManager::with_worktrees_dir(&repo, dir.path().join("wt"));
    let integration_branch = format!("panel/{brief_id}/integration");
    let wt = worktrees
        .ensure_integration_worktree(&project_id, &brief_id, "main", None)
        .await
        .unwrap();
    let spec_path = wt.join(format!(".scratch/{brief_id}/spec.md"));
    fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
    fs::write(&spec_path, "# Spec\n").unwrap();

    // Build a >15-line guide with localhost URL & repo path to prove Sanitizer exemption.
    let mut guide_v1 =
        "## 模块：Stage 4 签收\n- [ ] 打开 http://127.0.0.1:8080 验收\n```sh\n".to_string();
    for i in 0..20 {
        guide_v1.push_str(&format!("echo \"verify step {i} at {}\"\n", repo.display()));
    }
    guide_v1.push_str("```\n");

    let guide_v2 = "## 模块：Stage 4 返工后\n- [ ] 确认新版指南与新 commit 同步\n".to_string();

    let b1 = brief_id.clone();
    let g1 = guide_v1.clone();
    let b2 = brief_id.clone();
    let g2 = guide_v2.clone();
    let driver = Arc::new(ScriptedDriver {
        turns: StdMutex::new(VecDeque::from(vec![
            ScriptedTurn {
                action: Box::new(move |cwd| {
                    let scratch = cwd.join(".scratch").join(&b1);
                    let flow_dir = cwd.join(".pi/matt-implement").join(&b1);
                    fs::create_dir_all(&scratch).unwrap();
                    fs::create_dir_all(&flow_dir).unwrap();
                    fs::write(scratch.join("acceptance-guide.md"), &g1).unwrap();
                    fs::write(cwd.join("v1.txt"), "v1\n").unwrap();
                    git_in(cwd, &["add", "v1.txt"]);
                    git_in(cwd, &["commit", "-m", "feat: v1"]);
                    fs::write(
                        flow_dir.join("events.jsonl"),
                        "{\"seq\":1,\"type\":\"final\",\"payload\":{\"finalVerdict\":\"ready\"}}\n{\"seq\":2,\"type\":\"close\",\"outcome\":\"completed\"}\n",
                    )
                    .unwrap();
                    fs::write(
                        flow_dir.join("ledger.md"),
                        "---\nstate: complete\nfinal: ready (r1)\noutcome: completed\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                    )
                    .unwrap();
                }),
            },
            ScriptedTurn {
                action: Box::new(move |cwd| {
                    let flow_dir = cwd.join(".pi/matt-implement").join(&b2);
                    let lg = fs::read_to_string(flow_dir.join("ledger.md")).unwrap();
                    assert!(
                        lg.contains("state: running") && lg.contains("final: none"),
                        "rework must unseal ledger before turn starts: {lg}"
                    );
                    let scratch = cwd.join(".scratch").join(&b2);
                    fs::write(scratch.join("acceptance-guide.md"), &g2).unwrap();
                    fs::write(cwd.join("v2.txt"), "v2\n").unwrap();
                    git_in(cwd, &["add", "v2.txt"]);
                    git_in(cwd, &["commit", "-m", "feat: v2 rework"]);
                    fs::write(
                        flow_dir.join("ledger.md"),
                        "---\nstate: complete\nfinal: ready (r2)\noutcome: completed\n---\n\n| Ticket | Status |\n| :--- | :--- |\n| 01 | done |\n",
                    )
                    .unwrap();
                }),
            },
        ])),
    });

    let mut san_cfg = SanitizerConfig::new(&repo, dir.path());
    san_cfg.enabled = true;
    let sink = Arc::new(RecordingSink {
        next_seq: StdMutex::new(0),
        events: StdMutex::new(Vec::new()),
    });
    let runner = ImplementFlowRunner::new(
        worktrees,
        driver,
        sink.clone(),
        Sanitizer::new(san_cfg),
        AgentSpawnDefaults {
            ipc_url: "http://127.0.0.1:1".to_string(),
            ipc_token: "tok".to_string(),
            pi_binary_path: PathBuf::from("/bin/true"),
        },
    )
    .with_ledger_poll_interval(Duration::from_millis(5))
    .with_agent_turn_timeout(Duration::from_secs(5));

    // 1. Initial Stage 3 run writes guide v1 and seals ledger.
    let out1 = runner
        .run_session(
            &project_id,
            &brief_id,
            spec_path.to_str().unwrap(),
            &integration_branch,
            "main",
            &["test -f v1.txt".to_string()],
            ImplementFlowMode::Initial,
        )
        .await
        .expect("initial run");
    let head1 = match out1 {
        ImplementFlowRunOutcome::Completed {
            head_commit_sha, ..
        } => head_commit_sha,
        other => panic!("expected Completed, got {other:?}"),
    };
    post_worker_events(&stack, sink.drain()).await;

    let (st1, detail1): (u16, Value) = stack
        .commander
        .get(&format!("/api/v1/briefs/{brief_id}"))
        .await;
    assert_eq!(st1, 200, "{detail1}");
    assert_eq!(
        detail1["implement_flow_ledger"]["acceptance_guide_excerpt"],
        json!(guide_v1)
    );

    // 2. Simulate Stage 4 Reject & Rework transition back to Implement.
    stack
        .hub
        .db
        .set_brief_stage(&brief_id, panel_protocol::WorkflowStage::Implement)
        .await
        .expect("rework transitions brief to implement");
    let out2 = runner
        .run_session(
            &project_id,
            &brief_id,
            spec_path.to_str().unwrap(),
            &integration_branch,
            "main",
            &["test -f v2.txt".to_string()],
            ImplementFlowMode::Stage4Rework {
                feedback: "请更新验收指南并补充 v2.txt".to_string(),
            },
        )
        .await
        .expect("rework run");
    let head2 = match out2 {
        ImplementFlowRunOutcome::Completed {
            head_commit_sha, ..
        } => head_commit_sha,
        other => panic!("expected Completed, got {other:?}"),
    };
    assert_ne!(head1, head2, "rework must produce a new commit SHA");
    post_worker_events(&stack, sink.drain()).await;

    let (st2, detail2): (u16, Value) = stack
        .commander
        .get(&format!("/api/v1/briefs/{brief_id}"))
        .await;
    assert_eq!(st2, 200, "{detail2}");
    assert_eq!(
        detail2["implement_flow_ledger"]["acceptance_guide_excerpt"],
        json!(guide_v2)
    );
    let (bst, bundle_body): (u16, Value) = stack
        .commander
        .get(&format!("/api/v1/briefs/{brief_id}/acceptance-bundle"))
        .await;
    assert_eq!(bst, 200, "{bundle_body}");
    assert_eq!(bundle_body["bundle"]["head_commit_sha"], json!(head2));
}
