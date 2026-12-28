//! End-to-end verification of event-driven Worker ledger watching (`notify`), SSE broadcast,
//! duplicate-write zero-report suppression, and Hub ticket DAG status projection with `#01` -> `01`
//! normalization (`ARB-T4`, spec D3–D4).
//!
//! Full flow against real `panel-hub`, real `solution-mcp`, real `panel-worker`, real Git, and
//! `scripted-pi`:
//! 1. Start a Brief and advance through Stage 2 Grill into Stage 3 `implement-flow` with
//!    `await_steer_feedback: true` so the orchestrator stays alive while the test writes to
//!    `.pi/matt-implement/<brief_id>/ledger.md`.
//! 2. Subscribe to real HTTP SSE (`GET /api/v1/events/stream`).
//! 3. Write `#01` status transitions (`pending` -> `running` -> `done`) using both direct write
//!    and atomic temp-file rename.
//! 4. Assert each transition is detected rapidly (< 2s, strictly faster than the 5s safety-net
//!    backoff timer), reported via `ImplementFlowLedgerUpdated`, broadcast as
//!    `implement_flow_ledger_updated` SSE, and projected in `GET /api/v1/briefs/{brief_id}` as
//!    normalized ticket `"01"` (`pending` -> `running` -> `succeeded`).
//! 5. Repeatedly write identical content to `ledger.md` and assert zero redundant
//!    `ImplementFlowLedgerUpdated` Worker uploads and zero redundant SSE frames are emitted.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use panel_e2e::support::brief_helpers::{build_brief_script, find_card_for};
use panel_e2e::support::fixtures::{mcp_proposal, requirement_brief};
use panel_e2e::support::pi_script::PiScript;
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_WRAP_UP_GRILL};
use serde_json::{json, Value};

const BRIEF_ID: &str = "arb-dag-watch";
/// Strictly below `DEFAULT_LEDGER_BACKOFF_SCHEDULE[0]` (5s) so passing proves `notify` fired.
const FAST_WATCH_TIMEOUT: Duration = Duration::from_millis(2500);

fn format_ledger(
    brief_id: &str,
    branch: &str,
    ticket_status: &str,
    review: &str,
    notes: &str,
) -> String {
    format!(
        "# Implement Flow Ledger: {brief_id}\n\
         - state: running\n\
         - branch: {branch}\n\n\
         | Ticket | Status | Review | Notes |\n\
         | :--- | :--- | :--- | :--- |\n\
         | #01 | {ticket_status} | {review} | {notes} |\n"
    )
}

fn write_ledger_atomic(flow_dir: &Path, content: &str) {
    let tmp = flow_dir.join("ledger.md.tmp");
    let target = flow_dir.join("ledger.md");
    fs::write(&tmp, content).expect("write temp ledger");
    fs::rename(&tmp, &target).expect("atomic rename ledger.md");
}

fn count_worker_ledger_events(stack: &Stack, brief_id: &str) -> usize {
    stack
        .hub
        .tap
        .bodies_for("/api/v1/worker/events")
        .into_iter()
        .filter_map(|body| serde_json::from_str::<Value>(&body).ok())
        .flat_map(|batch| {
            batch["events"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .filter(|env| {
            let ev = &env["event"];
            ev["type"] == "implement_flow_ledger_updated"
                && ev["data"]["snapshot"]["brief_id"] == brief_id
        })
        .count()
}

fn spawn_sse_collector(
    mut response: reqwest::Response,
    frames: Arc<Mutex<Vec<(String, Value)>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = String::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            let text = String::from_utf8_lossy(&chunk).replace("\r\n", "\n");
            buf.push_str(&text);
            while let Some(boundary) = buf.find("\n\n") {
                let block = buf[..boundary].to_string();
                buf.drain(..boundary + 2);
                let mut event_name: Option<String> = None;
                let mut data_lines: Vec<String> = Vec::new();
                for line in block.lines() {
                    if let Some(rest) = line.strip_prefix("event:") {
                        event_name = Some(rest.trim().to_string());
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        data_lines.push(rest.trim().to_string());
                    }
                }
                if let Some(name) = event_name {
                    let data = data_lines.join("\n");
                    if let Ok(json_val) = serde_json::from_str::<Value>(&data) {
                        frames
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push((name, json_val));
                    }
                }
            }
        }
    })
}

fn ledger_sse_frames(frames: &Arc<Mutex<Vec<(String, Value)>>>, brief_id: &str) -> Vec<Value> {
    frames
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|(name, payload)| {
            name == "implement_flow_ledger_updated"
                && payload["data"]["snapshot"]["brief_id"] == brief_id
        })
        .map(|(_, payload)| payload.clone())
        .collect()
}

async fn ticket_01_status(stack: &Stack, brief_id: &str) -> Option<String> {
    let detail = stack.commander.brief(brief_id).await;
    detail["tickets"]
        .as_array()
        .and_then(|arr| arr.iter().find(|t| t["ticket_id"] == "01"))
        .and_then(|t| t["status"].as_str())
        .map(str::to_string)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_driven_ledger_watcher_sse_and_dag_projection_e2e() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let fake_home = stack.repo.temp_dir().join("fake-home");
    let subagents_temp = stack.repo.temp_dir().join("pi-subagents-temp");
    fs::create_dir_all(&fake_home).expect("fake home");
    fs::create_dir_all(&subagents_temp).expect("subagents temp root");

    std::env::set_var("HOME", &fake_home);
    std::env::set_var("PI_SUBAGENTS_TEMP_ROOT", &subagents_temp);

    let worktrees_dir = stack.repo.temp_dir().join("worktrees");
    let project_wt_dir = worktrees_dir.join(&stack.project_id);
    let head = stack.repo.head_sha();
    let branch = format!("panel/{BRIEF_ID}/integration");

    let mut briefs = BTreeMap::new();
    briefs.insert(
        BRIEF_ID.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_ID,
            &head,
            &format!("{BRIEF_ID}: finish after watcher test"),
            "finalized",
            true,
        ),
    );

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: branch.clone(),
        briefs,
        ..PiScript::default()
    });

    let mut cfg = stack.worker_config();
    cfg.worktrees_dir = Some(worktrees_dir.clone());
    stack.start_worker_with(cfg).await;

    wait_for("initial baseline sync", STEP_TIMEOUT, || async {
        let (_, detail) = stack
            .commander
            .get(&format!("/api/v1/projects/{}", stack.project_id))
            .await;
        detail["project"]["baseline_commit_sha"].as_str() == Some(head.as_str())
    })
    .await;

    // Subscribe to real SSE before driving Stage 3 transitions.
    let sse_frames: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let sse_task = spawn_sse_collector(stack.commander.event_stream().await, sse_frames.clone());

    // Advance brief through Stage 2 into Stage 3.
    let brief = requirement_brief(&stack.project_id, BRIEF_ID);
    let (st, body) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({ "brief": brief, "head_commit_sha": head }),
        )
        .await;
    assert!((200..300).contains(&st), "create brief: {st} {body}");

    wait_for("stage2_grill card", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_ID, "stage2_grill")
            .await
            .is_some()
    })
    .await;
    let grill_id = find_card_for(&stack, BRIEF_ID, "stage2_grill")
        .await
        .expect("stage2_grill card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{grill_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
        )
        .await;
    assert!((200..300).contains(&st), "wrap up grill: {st} {res}");

    wait_for("stage2_spec_gate card", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_ID, "stage2_spec_gate")
            .await
            .is_some()
    })
    .await;
    let gate_id = find_card_for(&stack, BRIEF_ID, "stage2_spec_gate")
        .await
        .expect("stage2_spec_gate card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate_id}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                "open_question_answers": [{
                    "question_id": "q-delta-module",
                    "answer": "yes, add crates/delta"
                }]
            }),
        )
        .await;
    assert!((200..300).contains(&st), "approve spec gate: {st} {res}");

    // Wait for `scripted-pi` to create flow_dir and block on steer stdin inside Stage 3.
    let flow_dir = project_wt_dir
        .join(format!("{BRIEF_ID}-integration"))
        .join(".pi")
        .join("matt-implement")
        .join(BRIEF_ID);
    let session_record = stack
        .agent_state()
        .join("sessions")
        .join(format!("implement-flow-{BRIEF_ID}.json"));
    wait_for(
        "Stage 3 implement-flow session active",
        STEP_TIMEOUT,
        || async { flow_dir.is_dir() && session_record.exists() },
    )
    .await;

    // Allow `FlowDirWatcher` to finish registering on `flow_dir`.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Ensure initial DAG projection shows normalized ticket "01" as pending.
    assert_eq!(
        ticket_01_status(&stack, BRIEF_ID).await.as_deref(),
        Some("pending"),
        "ticket #01 must normalize to id `01` in pending state before ledger updates"
    );

    // 1. Write `#01` -> `pending` ledger snapshot and verify rapid SSE emission.
    let pending_md = format_ledger(BRIEF_ID, &branch, "pending", "pending", "queued");
    let t0 = Instant::now();
    fs::write(flow_dir.join("ledger.md"), &pending_md).expect("write pending ledger.md");
    wait_for(
        "SSE implement_flow_ledger_updated (#01 pending)",
        FAST_WATCH_TIMEOUT,
        || async {
            ledger_sse_frames(&sse_frames, BRIEF_ID).iter().any(|f| {
                f["data"]["snapshot"]["tickets"]
                    .as_array()
                    .is_some_and(|ts| {
                        ts.iter()
                            .any(|t| t["ticket_id"] == "#01" && t["status"] == "pending")
                    })
            })
        },
    )
    .await;
    assert!(
        t0.elapsed() < FAST_WATCH_TIMEOUT,
        "expected notify-driven pending detection, took {:?}",
        t0.elapsed()
    );
    assert_eq!(
        ticket_01_status(&stack, BRIEF_ID).await.as_deref(),
        Some("pending")
    );

    // 2. Write `#01` -> `running` (direct write) and verify fast SSE + DAG projection.
    let running_md = format_ledger(BRIEF_ID, &branch, "running", "pending", "coding");
    let t1 = Instant::now();
    fs::write(flow_dir.join("ledger.md"), &running_md).expect("write running ledger.md");
    wait_for(
        "SSE implement_flow_ledger_updated (#01 running)",
        FAST_WATCH_TIMEOUT,
        || async {
            ledger_sse_frames(&sse_frames, BRIEF_ID).iter().any(|f| {
                f["data"]["snapshot"]["tickets"]
                    .as_array()
                    .is_some_and(|ts| {
                        ts.iter()
                            .any(|t| t["ticket_id"] == "#01" && t["status"] == "running")
                    })
            })
        },
    )
    .await;
    assert!(
        t1.elapsed() < FAST_WATCH_TIMEOUT,
        "expected notify-driven running detection, took {:?}",
        t1.elapsed()
    );
    assert_eq!(
        ticket_01_status(&stack, BRIEF_ID).await.as_deref(),
        Some("running"),
        "GET /api/v1/briefs/{{brief_id}} must project #01 running -> ticket 01 running"
    );

    // 3. Repeatedly write IDENTICAL content and verify zero redundant uploads / SSE broadcasts.
    let worker_events_before_dup = count_worker_ledger_events(&stack, BRIEF_ID);
    let sse_count_before_dup = ledger_sse_frames(&sse_frames, BRIEF_ID).len();
    assert!(
        worker_events_before_dup >= 2,
        "expected tap to observe Worker ImplementFlowLedgerUpdated uploads for pending & running, got {worker_events_before_dup}"
    );
    for _ in 0..3 {
        fs::write(flow_dir.join("ledger.md"), &running_md).expect("rewrite identical ledger.md");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let worker_events_after_dup = count_worker_ledger_events(&stack, BRIEF_ID);
    let sse_count_after_dup = ledger_sse_frames(&sse_frames, BRIEF_ID).len();
    assert_eq!(
        worker_events_after_dup, worker_events_before_dup,
        "identical ledger.md rewrites must NOT emit redundant ImplementFlowLedgerUpdated events"
    );
    assert_eq!(
        sse_count_after_dup, sse_count_before_dup,
        "identical ledger.md rewrites must NOT broadcast redundant SSE frames"
    );

    // 4. Write `#01` -> `done` via ATOMIC RENAME and verify fast SSE + `succeeded` projection.
    let done_md = format_ledger(BRIEF_ID, &branch, "done", "passed", "verified");
    let t2 = Instant::now();
    write_ledger_atomic(&flow_dir, &done_md);
    wait_for(
        "SSE implement_flow_ledger_updated (#01 done via atomic rename)",
        FAST_WATCH_TIMEOUT,
        || async {
            ledger_sse_frames(&sse_frames, BRIEF_ID).iter().any(|f| {
                f["data"]["snapshot"]["tickets"]
                    .as_array()
                    .is_some_and(|ts| {
                        ts.iter()
                            .any(|t| t["ticket_id"] == "#01" && t["status"] == "done")
                    })
            })
        },
    )
    .await;
    assert!(
        t2.elapsed() < FAST_WATCH_TIMEOUT,
        "expected notify-driven done detection after atomic rename, took {:?}",
        t2.elapsed()
    );
    assert_eq!(
        ticket_01_status(&stack, BRIEF_ID).await.as_deref(),
        Some("succeeded"),
        "GET /api/v1/briefs/{{brief_id}} must project #01 done -> ticket 01 succeeded"
    );

    // Seed a minimal acceptance-guide.md so ADR-0023 does not trigger a GuideOnly unseal after steer.
    let guide_path = project_wt_dir
        .join(format!("{BRIEF_ID}-integration"))
        .join(".scratch")
        .join(BRIEF_ID)
        .join("acceptance-guide.md");
    if let Some(parent) = guide_path.parent() {
        fs::create_dir_all(parent).expect("create .scratch/<brief_id>");
    }
    fs::write(&guide_path, "# Acceptance Guide\n\nWatcher E2E verified.\n")
        .expect("write acceptance-guide.md");

    // Steer scripted-pi to finish cleanly so no child lingers.
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/sessions/implement-flow-{BRIEF_ID}/feedback"),
            json!({ "message": "watcher verification complete, finalize run" }),
        )
        .await;
    assert!((200..300).contains(&st), "steer finish: {st} {res}");

    wait_for("stage4_sign_off card after steer", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_ID, "stage4_sign_off")
            .await
            .is_some()
    })
    .await;

    sse_task.abort();
}
