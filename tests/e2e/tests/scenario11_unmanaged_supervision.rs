//! Scenario 11 — ADR-0018 Unmanaged Agent Attention, `AnonymousProject` & PID Supervision.
//!
//! Proven end-to-end against real `panel-hub` + real `panel-worker` (`Daemon` + `LocalIpcServer`):
//! 1. Bound repo & manual Git worktree -> bound `Project` (`<REPO_ROOT>`), while `~/scratch-demo`
//!    -> `anon:<worker_id>` (`Anonymous Project`, `<HOME>/scratch-demo`) and `POST .../briefs` -> 422.
//! 2. `ask_human_decision` 422 self-repair (empty options + secret), blocking `UnmanagedHumanQuestion`,
//!    and resolution without Stage 3 Cold Resume.
//! 3. `notify_human` (`UnmanagedNotification`), `Running -> Idle` (`UnmanagedInteractiveIdle` +
//!    auto-supersede on next `Running` turn), and `long_tool_threshold_secs` (`UnmanagedLongTool`
//!    with live PID + `CARD_OPTION_SNOOZE_LONG_TOOL` + auto-supersede on tool completion).
//! 4. Graceful `Completed` exit vs `SIGKILL` crash (superseding pending ask and opening
//!    `UnmanagedUnexpectedStop` quoting the question).

use std::fs;
use std::process::Command;

use panel_e2e::support::fixtures::mcp_proposal;
use panel_e2e::support::stack::{open_cards_of_kind, wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    anonymous_project_id, AgentRunState, AgentRuntimeKind, HumanAskRequest, LocalIpcRequest,
    LocalIpcResponse, UnmanagedHeartbeatRequest, UnmanagedNotifyRequest,
    CARD_OPTION_SNOOZE_LONG_TOOL, IPC_TOKEN_HEADER,
};
use serde_json::{json, Value};

async fn inbox_cards_of_kind(stack: &Stack, kind: &str) -> Vec<Value> {
    stack
        .commander
        .inbox()
        .await
        .get("cards")
        .and_then(Value::as_array)
        .map(|cards| {
            cards
                .iter()
                .filter(|c| c.get("kind").and_then(Value::as_str) == Some(kind))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unmanaged_supervision_and_anonymous_project_e2e() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    std::env::set_var("HOME", stack.repo.temp_dir());
    let mut wcfg = stack.worker_config();
    wcfg.idle_notify_min_turn_secs = Some(1);
    wcfg.long_tool_threshold_secs = Some(1);
    wcfg.sanitizer_enabled = true;
    let home_dir = wcfg.home_dir();
    let scratch_dir = home_dir.join("scratch-demo");
    fs::create_dir_all(&scratch_dir).expect("create ~/scratch-demo");

    // Create a manual git worktree outside `repo_root` pointing back to `repo_root/.git`.
    let manual_wt = stack.repo.temp_dir().join("manual-dev-wt");
    let wt_out = Command::new("git")
        .arg("-C")
        .arg(stack.repo.root())
        .args(["worktree", "add", "--detach"])
        .arg(&manual_wt)
        .output()
        .expect("git worktree add");
    assert!(
        wt_out.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&wt_out.stderr)
    );

    stack.start_worker_with(wcfg).await;

    let ipc_url = stack.worker().ipc_base_url().to_string();
    let ipc_token = stack.worker().ipc_token().to_string();
    let http = reqwest::Client::new();

    // 1a. Manual Git worktree resolves to bound project (<REPO_ROOT>).
    let wt_hb = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-wt-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        pid: Some(std::process::id()),
        cwd: Some(manual_wt.to_string_lossy().to_string()),
        session_label: Some("manual-wt".to_string()),
        agent_session_id: None,
        state: AgentRunState::Running,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: None,
        turn_summary: None,
        seq_id: 1,
        reported_at_ms: 1_732_000_000_100,
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/unmanaged/heartbeat"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&wt_hb)
            .send()
            .await
            .expect("wt heartbeat")
            .status(),
        200
    );

    let wt_ask = LocalIpcRequest::UnmanagedNotify(UnmanagedNotifyRequest {
        session_id: "unm-wt-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        cwd: Some(manual_wt.to_string_lossy().to_string()),
        session_label: Some("manual-wt".to_string()),
        title: "Worktree notice".to_string(),
        message: "Manual worktree attached to bound project.".to_string(),
        reported_at_ms: Some(1_732_000_000_150),
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/unmanaged/notify"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&wt_ask)
            .send()
            .await
            .expect("wt notify")
            .status(),
        200
    );
    wait_for(
        "bound worktree UnmanagedNotification",
        STEP_TIMEOUT,
        || async {
            !inbox_cards_of_kind(&stack, "unmanaged_notification")
                .await
                .is_empty()
        },
    )
    .await;
    let wt_cards = inbox_cards_of_kind(&stack, "unmanaged_notification").await;
    assert_eq!(wt_cards[0]["project_id"], stack.project_id);
    assert_eq!(wt_cards[0]["session_cwd"], "<REPO_ROOT>");

    // End wt session gracefully.
    let wt_end = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-wt-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        pid: Some(std::process::id()),
        cwd: Some(manual_wt.to_string_lossy().to_string()),
        session_label: Some("manual-wt".to_string()),
        agent_session_id: None,
        state: AgentRunState::Completed,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: None,
        turn_summary: None,
        seq_id: 2,
        reported_at_ms: 1_732_000_000_200,
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/unmanaged/heartbeat"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&wt_end)
            .send()
            .await
            .expect("wt end")
            .status(),
        200
    );

    // 1b. Unbound ~/scratch-demo -> AnonymousProject (`anon:<worker_id>`), `<HOME>/scratch-demo`.
    let notify_bad = LocalIpcRequest::UnmanagedNotify(UnmanagedNotifyRequest {
        session_id: "unm-anon-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::OpenCode),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("scratch".to_string()),
        title: "Secret leak".to_string(),
        message: "Token sk-1234567890abcdefghijklmnop leaked".to_string(),
        reported_at_ms: Some(1_732_000_001_000),
    });
    let bad_resp = http
        .post(format!("{ipc_url}/ipc/v1/unmanaged/notify"))
        .header(IPC_TOKEN_HEADER, &ipc_token)
        .json(&notify_bad)
        .send()
        .await
        .expect("bad notify");
    assert_eq!(bad_resp.status(), 422);

    let notify_ok = LocalIpcRequest::UnmanagedNotify(UnmanagedNotifyRequest {
        session_id: "unm-anon-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::OpenCode),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("scratch".to_string()),
        title: "Build finished".to_string(),
        message: "All targets compiled cleanly.".to_string(),
        reported_at_ms: Some(1_732_000_001_100),
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/unmanaged/notify"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&notify_ok)
            .send()
            .await
            .expect("ok notify")
            .status(),
        200
    );

    let anon_id = anonymous_project_id(&stack.hub.worker_id);
    wait_for(
        "AnonymousProject UnmanagedNotification",
        STEP_TIMEOUT,
        || async {
            inbox_cards_of_kind(&stack, "unmanaged_notification")
                .await
                .iter()
                .any(|c| c.get("project_id").and_then(Value::as_str) == Some(anon_id.as_str()))
        },
    )
    .await;
    let anon_notif = inbox_cards_of_kind(&stack, "unmanaged_notification")
        .await
        .into_iter()
        .find(|c| c["project_id"] == anon_id)
        .expect("anon notification");
    assert_eq!(anon_notif["session_cwd"], "<HOME>/scratch-demo");

    // AnonymousProject cannot host RequirementBrief (422).
    let (brief_status, _) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{anon_id}/briefs"),
            json!({
                "brief": {
                    "project_id": anon_id,
                    "brief_id": "brief-forbidden",
                    "title": "Nope",
                    "goal": "Should fail",
                    "target_modules": [],
                    "constraints": [],
                    "fast_track": true,
                    "created_at_ms": 1
                },
                "head_commit_sha": "abc123"
            }),
        )
        .await;
    assert_eq!(brief_status, 422);

    // 2. Empty options -> 422; valid ask -> UnmanagedHumanQuestion -> resolve without Cold Resume.
    let empty_ask = LocalIpcRequest::HumanAsk(HumanAskRequest {
        session_id: "unm-anon-1".to_string(),
        client_ask_id: Some("c-empty".to_string()),
        agent_kind: Some(AgentRuntimeKind::OpenCode),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("scratch".to_string()),
        ticket_id: None,
        question: "Proceed?".to_string(),
        options: vec![],
        recommended_option: String::new(),
        context: "ctx".to_string(),
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/human/ask"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&empty_ask)
            .send()
            .await
            .expect("empty ask")
            .status(),
        422
    );

    let ask_url = format!("{ipc_url}/ipc/v1/human/ask");
    let ask_tok = ipc_token.clone();
    let scratch_str = scratch_dir.to_string_lossy().to_string();
    let ask_handle = tokio::spawn(async move {
        let client = reqwest::Client::new();
        let req = LocalIpcRequest::HumanAsk(HumanAskRequest {
            session_id: "unm-anon-1".to_string(),
            client_ask_id: Some("c-valid-1".to_string()),
            agent_kind: Some(AgentRuntimeKind::OpenCode),
            cwd: Some(scratch_str),
            session_label: Some("scratch".to_string()),
            ticket_id: None,
            question: "Pick strategy".to_string(),
            options: vec!["fast".to_string(), "safe".to_string()],
            recommended_option: "safe".to_string(),
            context: "both pass".to_string(),
        });
        client
            .post(ask_url)
            .header(IPC_TOKEN_HEADER, ask_tok)
            .json(&req)
            .send()
            .await
            .expect("ask")
            .json::<LocalIpcResponse>()
            .await
            .expect("parse ask answer")
    });

    wait_for("UnmanagedHumanQuestion card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "unmanaged_human_question")
            .await
            .is_empty()
    })
    .await;
    let ask_card = inbox_cards_of_kind(&stack, "unmanaged_human_question").await;
    assert!(ask_card[0]["brief_id"].is_null());
    let ask_card_id = ask_card[0]["card_id"].as_str().expect("card_id");
    let (dec_status, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{ask_card_id}/resolve"),
            json!({ "chosen_option_id": "safe" }),
        )
        .await;
    assert_eq!(dec_status, 200);

    let ask_reply = tokio::time::timeout(STEP_TIMEOUT, ask_handle)
        .await
        .expect("ask finishes")
        .expect("join ask");
    match ask_reply {
        LocalIpcResponse::HumanAnswered(ans) => {
            assert_eq!(ans.resolution.chosen_option_id.as_deref(), Some("safe"));
        }
        other => panic!("expected HumanAnswered, got {other:?}"),
    }

    // 3. Interactive Idle -> auto-supersedes on next Running turn; LongTool with live PID -> snooze -> completes.
    let mut child = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep");
    let child_pid = child.id();

    let idle_hb = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-live-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        pid: Some(child_pid),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("live-pi".to_string()),
        agent_session_id: None,
        state: AgentRunState::Idle,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: Some(5_000),
        turn_summary: Some("Finished step 1".to_string()),
        seq_id: 1,
        reported_at_ms: 1_732_000_002_000,
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/unmanaged/heartbeat"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&idle_hb)
            .send()
            .await
            .expect("idle hb")
            .status(),
        200
    );
    wait_for("UnmanagedInteractiveIdle card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "unmanaged_interactive_idle")
            .await
            .is_empty()
    })
    .await;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as i64;
    let tool_hb = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-live-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        pid: Some(child_pid),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("live-pi".to_string()),
        agent_session_id: None,
        state: AgentRunState::Running,
        active_tool: Some("cargo_test".to_string()),
        tool_call_id: Some("tc-long".to_string()),
        tool_started_at_ms: Some(now_ms - 5_000),
        last_turn_duration_ms: None,
        turn_summary: None,
        seq_id: 2,
        reported_at_ms: now_ms,
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/unmanaged/heartbeat"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&tool_hb)
            .send()
            .await
            .expect("tool hb")
            .status(),
        200
    );

    wait_for("Idle auto-superseded", STEP_TIMEOUT, || async {
        open_cards_of_kind(&stack, "unmanaged_interactive_idle")
            .await
            .is_empty()
    })
    .await;

    wait_for("UnmanagedLongTool card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "unmanaged_long_tool")
            .await
            .is_empty()
    })
    .await;
    assert!(
        open_cards_of_kind(&stack, "unmanaged_unexpected_stop")
            .await
            .is_empty(),
        "live PID must not trigger UnexpectedStop"
    );

    let long_card_id = open_cards_of_kind(&stack, "unmanaged_long_tool").await[0].clone();
    let (snooze_status, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{long_card_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_SNOOZE_LONG_TOOL }),
        )
        .await;
    assert_eq!(snooze_status, 200);

    let tool_done_hb = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-live-1".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        pid: Some(child_pid),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("live-pi".to_string()),
        agent_session_id: None,
        state: AgentRunState::Running,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: None,
        turn_summary: None,
        seq_id: 3,
        reported_at_ms: now_ms + 1_000,
    });
    assert_eq!(
        http.post(format!("{ipc_url}/ipc/v1/unmanaged/heartbeat"))
            .header(IPC_TOKEN_HEADER, &ipc_token)
            .json(&tool_done_hb)
            .send()
            .await
            .expect("tool done hb")
            .status(),
        200
    );

    // 4. Park ask_human_decision on `unm-live-1`, SIGKILL child -> UnmanagedUnexpectedStop quoting question.
    let crash_ask_url = format!("{ipc_url}/ipc/v1/human/ask");
    let crash_ask_tok = ipc_token.clone();
    let scratch_str2 = scratch_dir.to_string_lossy().to_string();
    let _crash_ask = tokio::spawn(async move {
        let client = reqwest::Client::new();
        let req = LocalIpcRequest::HumanAsk(HumanAskRequest {
            session_id: "unm-live-1".to_string(),
            client_ask_id: Some("c-crash-1".to_string()),
            agent_kind: Some(AgentRuntimeKind::Pi),
            cwd: Some(scratch_str2),
            session_label: Some("live-pi".to_string()),
            ticket_id: None,
            question: "Should I delete temp files?".to_string(),
            options: vec!["yes".to_string(), "no".to_string()],
            recommended_option: "yes".to_string(),
            context: "before crash".to_string(),
        });
        let _ = client
            .post(crash_ask_url)
            .header(IPC_TOKEN_HEADER, crash_ask_tok)
            .json(&req)
            .send()
            .await;
    });

    wait_for("Pending ask before SIGKILL", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "unmanaged_human_question")
            .await
            .is_empty()
    })
    .await;

    let _ = child.kill();
    let _ = child.wait();

    wait_for("UnmanagedUnexpectedStop card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "unmanaged_unexpected_stop")
            .await
            .is_empty()
    })
    .await;
    let crash_cards = inbox_cards_of_kind(&stack, "unmanaged_unexpected_stop").await;
    assert!(
        crash_cards[0]["question"]
            .as_str()
            .unwrap_or_default()
            .contains("Should I delete temp files?"),
        "UnexpectedStop must quote pending ask: {}",
        crash_cards[0]["question"]
    );
    assert!(
        open_cards_of_kind(&stack, "unmanaged_human_question")
            .await
            .is_empty(),
        "pending ask must be superseded by UnexpectedStop"
    );

    // Clean up worker & manual worktree.
    let _ = Command::new("git")
        .arg("-C")
        .arg(stack.repo.root())
        .args(["worktree", "remove", "--force"])
        .arg(&manual_wt)
        .output();
    drop(stack.take_worker());
}
