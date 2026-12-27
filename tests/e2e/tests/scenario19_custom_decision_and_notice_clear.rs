//! Scenario 19 — ADR-0025 `custom_decision` in-place wake & notice-only bulk clear.
//!
//! Proven end-to-end against real `panel-hub` + real `panel-worker` (`Daemon` + `LocalIpcServer`):
//! 1. An unmanaged agent calls `POST /ipc/v1/human/ask` opening `UnmanagedHumanQuestion`; the
//!    Commander resolves the card via `POST /api/v1/attention-inbox/{card_id}/resolve` with
//!    `{ chosen_option_id: "custom_decision", note: "..." }` (and empty note is rejected with 400).
//!    The blocked IPC call returns in place with `resolution.chosen_option_id == "custom_decision"`
//!    and the trimmed Commander directive note.
//! 2. With cross-project pure notices (`UnmanagedNotification`, read-only Antigravity/OpenCode
//!    `UnmanagedInteractiveIdle`) alongside replyable `pi` `UnmanagedInteractiveIdle` and
//!    `UnmanagedLongTool`, `POST /api/v1/attention-inbox/dismiss-notices` clears **only** the pure
//!    notices while keeping the `pi` reply card and operational alert `Open`.

use std::fs;

use panel_e2e::support::fixtures::mcp_proposal;
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    anonymous_project_id, AgentRunState, AgentRuntimeKind, HumanAskRequest, LocalIpcRequest,
    LocalIpcResponse, UnmanagedHeartbeatRequest, UnmanagedNotifyRequest,
    CARD_OPTION_CUSTOM_DECISION, IPC_TOKEN_HEADER,
};
use serde_json::{json, Value};

async fn inbox_cards(stack: &Stack) -> Vec<Value> {
    stack
        .commander
        .inbox()
        .await
        .get("cards")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

async fn post_ipc(
    http: &reqwest::Client,
    ipc_url: &str,
    ipc_token: &str,
    path: &str,
    req: &LocalIpcRequest,
) {
    assert_eq!(
        http.post(format!("{ipc_url}{path}"))
            .header(IPC_TOKEN_HEADER, ipc_token)
            .json(req)
            .send()
            .await
            .unwrap_or_else(|err| panic!("post {path}: {err}"))
            .status(),
        200,
        "expected HTTP 200 from {path}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn custom_decision_and_notice_only_bulk_dismiss_e2e() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    std::env::set_var("HOME", stack.repo.temp_dir());
    let mut wcfg = stack.worker_config();
    wcfg.idle_notify_min_turn_secs = Some(1);
    wcfg.long_tool_threshold_secs = Some(1);
    wcfg.sanitizer_enabled = true;
    let home_dir = wcfg.home_dir();
    let scratch_dir = home_dir.join("scratch-adr0025");
    fs::create_dir_all(&scratch_dir).expect("create scratch dir");

    stack.start_worker_with(wcfg).await;

    let ipc_url = stack.worker().ipc_base_url().to_string();
    let ipc_token = stack.worker().ipc_token().to_string();
    let http = reqwest::Client::new();
    let anon_id = anonymous_project_id(&stack.hub.worker_id);

    // 1. Unmanaged human ask resolved in place via `custom_decision`.
    let ask_req = LocalIpcRequest::HumanAsk(HumanAskRequest {
        session_id: "unm-custom-1".to_string(),
        client_ask_id: Some("ask-custom-1".to_string()),
        agent_kind: Some(AgentRuntimeKind::OpenCode),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("custom-session".to_string()),
        ticket_id: None,
        question: "Which caching backend should we pick?".to_string(),
        options: vec!["Redis".to_string(), "Memcached".to_string()],
        recommended_option: "Redis".to_string(),
        context: "Need shared cache across workers.".to_string(),
    });
    let ask_http = http.clone();
    let ask_url = format!("{ipc_url}/ipc/v1/human/ask");
    let ask_token = ipc_token.clone();
    let ask_task = tokio::spawn(async move {
        ask_http
            .post(ask_url)
            .header(IPC_TOKEN_HEADER, ask_token)
            .json(&ask_req)
            .send()
            .await
            .expect("human ask request")
            .json::<LocalIpcResponse>()
            .await
            .expect("human ask response json")
    });

    wait_for("UnmanagedHumanQuestion open", STEP_TIMEOUT, || async {
        inbox_cards(&stack)
            .await
            .iter()
            .any(|c| c.get("kind").and_then(Value::as_str) == Some("unmanaged_human_question"))
    })
    .await;

    let ask_card = inbox_cards(&stack)
        .await
        .into_iter()
        .find(|c| c.get("kind").and_then(Value::as_str) == Some("unmanaged_human_question"))
        .expect("question card");
    let ask_card_id = ask_card["card_id"].as_str().expect("card_id").to_string();

    // Blank custom_decision note MUST be rejected with HTTP 400.
    let (blank_status, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{ask_card_id}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_CUSTOM_DECISION,
                "note": "   "
            }),
        )
        .await;
    assert_eq!(blank_status, 400);

    // Non-empty custom_decision resolves the blocked ask in place.
    let directive = "Use embedded SQLite WAL cache instead of external Redis or Memcached.";
    let (resolve_status, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{ask_card_id}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_CUSTOM_DECISION,
                "note": directive
            }),
        )
        .await;
    assert_eq!(resolve_status, 200);

    let ask_reply = ask_task.await.expect("ask task join");
    match ask_reply {
        LocalIpcResponse::HumanAnswered(ans) => {
            assert_eq!(
                ans.resolution.chosen_option_id.as_deref(),
                Some(CARD_OPTION_CUSTOM_DECISION)
            );
            assert_eq!(ans.resolution.note, directive);
        }
        other => panic!("expected HumanAnswered, got {other:?}"),
    }

    // 2. Notice-only cross-project bulk clear (`POST /api/v1/attention-inbox/dismiss-notices`).
    //    a) Bound project pure notification.
    let bound_notify = LocalIpcRequest::UnmanagedNotify(UnmanagedNotifyRequest {
        session_id: "unm-bound-notify".to_string(),
        agent_kind: Some(AgentRuntimeKind::Antigravity),
        cwd: Some(stack.repo.root().to_string_lossy().to_string()),
        session_label: Some("bound-agy".to_string()),
        title: "Bound notify".to_string(),
        message: "Pure notice on bound project.".to_string(),
        reported_at_ms: Some(1_732_100_000_100),
    });
    post_ipc(
        &http,
        &ipc_url,
        &ipc_token,
        "/ipc/v1/unmanaged/notify",
        &bound_notify,
    )
    .await;

    //    b) Anonymous project read-only Antigravity Idle notice.
    let agy_idle = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-agy-idle".to_string(),
        agent_kind: Some(AgentRuntimeKind::Antigravity),
        pid: Some(std::process::id()),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("agy-idle".to_string()),
        agent_session_id: None,
        state: AgentRunState::Idle,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: Some(2_000),
        turn_summary: Some("AGY turn finished.".to_string()),
        seq_id: 1,
        reported_at_ms: 1_732_100_000_200,
    });
    post_ipc(
        &http,
        &ipc_url,
        &ipc_token,
        "/ipc/v1/unmanaged/heartbeat",
        &agy_idle,
    )
    .await;

    //    c) Anonymous project read-only OpenCode Idle notice.
    let opencode_idle = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-opencode-idle".to_string(),
        agent_kind: Some(AgentRuntimeKind::OpenCode),
        pid: Some(std::process::id()),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("opencode-idle".to_string()),
        agent_session_id: None,
        state: AgentRunState::Idle,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: Some(2_000),
        turn_summary: Some("OpenCode turn finished.".to_string()),
        seq_id: 1,
        reported_at_ms: 1_732_100_000_250,
    });
    post_ipc(
        &http,
        &ipc_url,
        &ipc_token,
        "/ipc/v1/unmanaged/heartbeat",
        &opencode_idle,
    )
    .await;

    //    d) Anonymous project replyable `pi` Idle card (MUST NOT be bulk-cleared).
    let pi_idle = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-pi-idle".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        pid: Some(std::process::id()),
        cwd: Some(scratch_dir.to_string_lossy().to_string()),
        session_label: Some("pi-idle".to_string()),
        agent_session_id: None,
        state: AgentRunState::Idle,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: Some(2_000),
        turn_summary: Some("Pi waiting for follow-up.".to_string()),
        seq_id: 1,
        reported_at_ms: 1_732_100_000_300,
    });
    post_ipc(
        &http,
        &ipc_url,
        &ipc_token,
        "/ipc/v1/unmanaged/heartbeat",
        &pi_idle,
    )
    .await;

    //    e) Bound project `UnmanagedLongTool` alert (MUST NOT be bulk-cleared).
    let long_tool = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-long-tool".to_string(),
        agent_kind: Some(AgentRuntimeKind::Pi),
        pid: Some(std::process::id()),
        cwd: Some(stack.repo.root().to_string_lossy().to_string()),
        session_label: Some("long-tool".to_string()),
        agent_session_id: None,
        state: AgentRunState::Running,
        active_tool: Some("bash".to_string()),
        tool_call_id: Some("call-long-1".to_string()),
        tool_started_at_ms: Some(1_732_100_000_000),
        last_turn_duration_ms: None,
        turn_summary: None,
        seq_id: 1,
        reported_at_ms: 1_732_100_005_000,
    });
    post_ipc(
        &http,
        &ipc_url,
        &ipc_token,
        "/ipc/v1/unmanaged/heartbeat",
        &long_tool,
    )
    .await;

    wait_for("all 5 notice/alert cards open", STEP_TIMEOUT, || async {
        let cards = inbox_cards(&stack).await;
        let has_notify = cards
            .iter()
            .any(|c| c["kind"] == "unmanaged_notification" && c["project_id"] == stack.project_id);
        let has_agy_idle = cards.iter().any(|c| {
            c["kind"] == "unmanaged_interactive_idle"
                && c["project_id"] == anon_id
                && c["agent_kind"] == "antigravity"
        });
        let has_opencode_idle = cards.iter().any(|c| {
            c["kind"] == "unmanaged_interactive_idle"
                && c["project_id"] == anon_id
                && c["agent_kind"] == "opencode"
        });
        let has_pi_idle = cards.iter().any(|c| {
            c["kind"] == "unmanaged_interactive_idle"
                && c["project_id"] == anon_id
                && c["agent_kind"] == "pi"
        });
        let has_long_tool = cards.iter().any(|c| c["kind"] == "unmanaged_long_tool");
        has_notify && has_agy_idle && has_opencode_idle && has_pi_idle && has_long_tool
    })
    .await;

    let before = inbox_cards(&stack).await;
    let notify_id = before
        .iter()
        .find(|c| c["kind"] == "unmanaged_notification")
        .expect("notify")["card_id"]
        .as_str()
        .expect("id")
        .to_string();
    let agy_idle_id = before
        .iter()
        .find(|c| c["kind"] == "unmanaged_interactive_idle" && c["agent_kind"] == "antigravity")
        .expect("agy idle")["card_id"]
        .as_str()
        .expect("id")
        .to_string();
    let opencode_idle_id = before
        .iter()
        .find(|c| c["kind"] == "unmanaged_interactive_idle" && c["agent_kind"] == "opencode")
        .expect("opencode idle")["card_id"]
        .as_str()
        .expect("id")
        .to_string();
    let pi_idle_id = before
        .iter()
        .find(|c| c["kind"] == "unmanaged_interactive_idle" && c["agent_kind"] == "pi")
        .expect("pi idle")["card_id"]
        .as_str()
        .expect("id")
        .to_string();
    let long_tool_id = before
        .iter()
        .find(|c| c["kind"] == "unmanaged_long_tool")
        .expect("long tool")["card_id"]
        .as_str()
        .expect("id")
        .to_string();

    // Even when protected IDs are explicitly passed in `card_ids`, Hub MUST keep them open.
    let (dismiss_status, dismiss_body) = stack
        .commander
        .post(
            "/api/v1/attention-inbox/dismiss-notices",
            json!({
                "card_ids": [notify_id, agy_idle_id, opencode_idle_id, pi_idle_id, long_tool_id]
            }),
        )
        .await;
    assert_eq!(dismiss_status, 200);
    let resolved_ids: Vec<String> = dismiss_body["resolved_card_ids"]
        .as_array()
        .expect("resolved_card_ids")
        .iter()
        .map(|v| v.as_str().expect("id string").to_string())
        .collect();
    assert_eq!(resolved_ids.len(), 3);
    assert!(resolved_ids.contains(&notify_id));
    assert!(resolved_ids.contains(&agy_idle_id));
    assert!(resolved_ids.contains(&opencode_idle_id));

    let after = inbox_cards(&stack).await;
    let remaining_ids: Vec<&str> = after.iter().filter_map(|c| c["card_id"].as_str()).collect();
    assert!(!remaining_ids.contains(&notify_id.as_str()));
    assert!(!remaining_ids.contains(&agy_idle_id.as_str()));
    assert!(!remaining_ids.contains(&opencode_idle_id.as_str()));
    assert!(remaining_ids.contains(&pi_idle_id.as_str()));
    assert!(remaining_ids.contains(&long_tool_id.as_str()));
}
