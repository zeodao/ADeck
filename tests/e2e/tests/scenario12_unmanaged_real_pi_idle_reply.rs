//! Scenario 12 — ADR-0019 Real Local `pi` CLI Unmanaged Idle Message Push & Remote Reply.
//!
//! Spawns the real `@earendil-works/pi-coding-agent` CLI binary (`packages/pi-panel-bridge/node_modules/.bin/pi`)
//! in `--mode rpc` with `packages/pi-panel-bridge` loaded as an unmanaged session (no `PANEL_SESSION_ID`)
//! against an in-process `127.0.0.1` OpenAI-compatible mock LLM HTTP server + real `panel-worker` +
//! real `panel-hub`:
//! 1. Turn 1 (< 30s) returns a multi-paragraph reply with a >15-line implementation code block and a
//!    trailing question; `panel-worker` redacts L3 in place (no 422 drop) and `panel-hub` opens an
//!    `UnmanagedInteractiveIdle` card (`agent_kind == "pi"`) with `reply_unmanaged_pi` + `dismiss_notice`.
//! 2. Resolving that card with `reply_unmanaged_pi` + `note: "Proceed with plan A"` wakes the real
//!    `pi` process via `/ipc/v1/unmanaged/poll-input` -> `pi.sendUserMessage(..., { deliverAs: "followUp" })`,
//!    delivering Turn 2 to the mock LLM and opening a refreshed idle card.
//! 3. `POST /api/v1/sessions/{id}/feedback` delivers Turn 3 (`200 OK`), while an unmanaged OpenCode
//!    session gets `409 Conflict`.
//! 4. Clean `pi` exit stamps `agent_sessions.ended_at_ms` and supersedes the open idle card.

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use panel_e2e::support::fixtures::mcp_proposal;
use panel_e2e::support::pi_env::scrub_host_pi_env;
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    AgentRunState, AgentRuntimeKind, LocalIpcRequest, UnmanagedHeartbeatRequest,
    CARD_OPTION_DISMISS_NOTICE, CARD_OPTION_REPLY_UNMANAGED_PI, IPC_TOKEN_HEADER,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

#[derive(Clone)]
struct MockLlmState {
    turns_seen: Arc<Mutex<Vec<String>>>,
    replies: Arc<Vec<String>>,
}

async fn chat_completions(
    State(state): State<MockLlmState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let last_user = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        })
        .and_then(|m| match m.get("content") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Array(parts)) => Some(
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .unwrap_or_default();

    let turn_idx = {
        let mut seen = state.turns_seen.lock().unwrap();
        let idx = seen.len();
        seen.push(last_user);
        idx
    };

    let reply_text = state
        .replies
        .get(turn_idx)
        .cloned()
        .unwrap_or_else(|| "Fallback reply.".to_string());

    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if stream {
        let chunk1 = json!({
            "id": format!("chatcmpl-{turn_idx}"),
            "object": "chat.completion.chunk",
            "created": 1_732_000_000_i64,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": reply_text },
                "finish_reason": Value::Null
            }]
        });
        let chunk2 = json!({
            "id": format!("chatcmpl-{turn_idx}"),
            "object": "chat.completion.chunk",
            "created": 1_732_000_000_i64,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }]
        });
        let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/event-stream")],
            sse,
        )
            .into_response()
    } else {
        let resp = json!({
            "id": format!("chatcmpl-{turn_idx}"),
            "object": "chat.completion",
            "created": 1_732_000_000_i64,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": reply_text },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30 }
        });
        (StatusCode::OK, Json(resp)).into_response()
    }
}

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
#[ignore = "Uses real local pi CLI (mock 127.0.0.1 LLM); run explicitly with --ignored"]
async fn real_local_pi_unmanaged_idle_message_and_remote_reply_e2e() {
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let pi_bin = workspace_root
        .join("packages/pi-panel-bridge/node_modules/.bin/pi")
        .canonicalize()
        .unwrap();
    let bridge_dir = workspace_root
        .join("packages/pi-panel-bridge")
        .canonicalize()
        .unwrap();
    assert!(
        pi_bin.is_file(),
        "pi binary missing at {}",
        pi_bin.display()
    );

    // 1. Start in-process loopback OpenAI-compatible mock LLM server.
    let mut impl_lines = vec!["```rust".to_string(), "fn scan_workspace() {".to_string()];
    for idx in 0..20 {
        impl_lines.push(format!("    if idx == {idx} {{ return; }}"));
    }
    impl_lines.push("}".to_string());
    impl_lines.push("```".to_string());
    let turn1_reply = format!(
        "{}\nI finished scanning; should I apply plan A or plan B?",
        impl_lines.join("\n")
    );

    let llm_state = MockLlmState {
        turns_seen: Arc::new(Mutex::new(Vec::new())),
        replies: Arc::new(vec![
            turn1_reply,
            "Plan A applied cleanly.".to_string(),
            "Summary: all done.".to_string(),
        ]),
    };
    let llm_router = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .with_state(llm_state.clone());
    let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    let llm_task = tokio::spawn(async move {
        let _ = axum::serve(llm_listener, llm_router).await;
    });

    // 2. Boot Hub + Worker with default `idle_notify_min_turn_secs` (0s) and `panel_dir = $HOME/.panel`.
    let mut stack = Stack::boot(mcp_proposal()).await;
    let temp_home = stack.repo.temp_dir().to_path_buf();
    std::env::set_var("HOME", &temp_home);
    let wcfg = {
        let mut wcfg = stack.worker_config();
        wcfg.panel_dir = temp_home.join(".panel");
        wcfg.sanitizer_enabled = true;
        wcfg
    };
    stack.start_worker_with(wcfg).await;

    // Configure ~/.pi/agent/models.json for the mock loopback provider.
    let pi_agent_dir = temp_home.join(".pi/agent");
    fs::create_dir_all(&pi_agent_dir).unwrap();
    fs::write(
        pi_agent_dir.join("models.json"),
        serde_json::to_string_pretty(&json!({
            "providers": {
                "mock": {
                    "baseUrl": format!("http://{llm_addr}/v1"),
                    "api": "openai-completions",
                    "apiKey": "mock-key",
                    "models": [{ "id": "mock-model" }]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 3. Spawn real `pi` CLI in `--mode rpc` without `PANEL_SESSION_ID` (unmanaged mode).
    // `scrub_host_pi_env` strips the host's `PI_*`/`PANEL_*` variables so the spawned `pi`
    // always boots as a fresh unmanaged session, even under a `pi`-nested gate shell.
    let mut pi_command = Command::new(&pi_bin);
    pi_command
        .current_dir(stack.repo.root())
        .env("HOME", &temp_home)
        .args([
            "--mode",
            "rpc",
            "--no-extensions",
            "-e",
            bridge_dir.to_str().unwrap(),
            "--no-mcp",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--no-session",
            "--no-tools",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    scrub_host_pi_env(&mut pi_command);
    let mut pi_child = pi_command.spawn().expect("spawn real pi");

    let mut pi_stdin = pi_child.stdin.take().unwrap();
    let pi_stdout = pi_child.stdout.take().unwrap();
    let pi_stderr = pi_child.stderr.take().unwrap();
    let mut stdout_lines = BufReader::new(pi_stdout).lines();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(pi_stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("[pi stderr] {line}");
        }
    });

    // Wait for RPC readiness via get_state before sending Turn 1 prompt.
    pi_stdin
        .write_all(b"{\"type\":\"get_state\"}\n")
        .await
        .unwrap();
    pi_stdin.flush().await.unwrap();
    while let Ok(Some(line)) = tokio::time::timeout(STEP_TIMEOUT, stdout_lines.next_line())
        .await
        .expect("get_state response")
    {
        if line.contains("\"command\":\"get_state\"") {
            break;
        }
    }
    let stdout_task =
        tokio::spawn(async move { while let Ok(Some(_line)) = stdout_lines.next_line().await {} });

    // 4. Turn 1: send prompt via RPC stdin.
    pi_stdin
        .write_all(b"{\"type\":\"prompt\",\"message\":\"Scan the repo\"}\n")
        .await
        .unwrap();
    pi_stdin.flush().await.unwrap();

    // Wait for `pi` to register its unmanaged session in Fleet.
    wait_for("unmanaged pi session in fleet", STEP_TIMEOUT, || async {
        let (_status, sessions) = stack.commander.get("/api/v1/sessions").await;
        sessions
            .get("sessions")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|s| {
                    s.get("managed").and_then(Value::as_bool) == Some(false)
                        && s.get("agent_kind").and_then(Value::as_str) == Some("pi")
                })
            })
    })
    .await;
    let (_status, sessions) = stack.commander.get("/api/v1/sessions").await;
    let pi_session_id = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| {
            s.get("managed").and_then(Value::as_bool) == Some(false)
                && s.get("agent_kind").and_then(Value::as_str) == Some("pi")
        })
        .and_then(|s| s.get("session_id").and_then(Value::as_str))
        .expect("pi session id")
        .to_string();

    // Assert Turn 1 opens an UnmanagedInteractiveIdle card with L3 redaction + trailing question.
    wait_for(
        "Turn 1 UnmanagedInteractiveIdle card",
        STEP_TIMEOUT,
        || async {
            let cards = inbox_cards_of_kind(&stack, "unmanaged_interactive_idle").await;
            cards.iter().any(|c| {
                c.get("session_id").and_then(Value::as_str) == Some(pi_session_id.as_str())
            })
        },
    )
    .await;
    let card1 = inbox_cards_of_kind(&stack, "unmanaged_interactive_idle")
        .await
        .into_iter()
        .find(|c| c.get("session_id").and_then(Value::as_str) == Some(pi_session_id.as_str()))
        .expect("Turn 1 card");

    assert_eq!(card1["agent_kind"].as_str(), Some("pi"));
    let q1 = card1["question"].as_str().unwrap_or_default();
    assert!(
        q1.contains("[REDACTED_CODE_BLOCK:"),
        "expected L3 in-place redaction in Turn 1 card question, got: {q1}"
    );
    assert!(
        q1.ends_with("I finished scanning; should I apply plan A or plan B?"),
        "expected intact trailing question, got: {q1}"
    );
    let opts: Vec<&str> = card1["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["option_id"].as_str())
        .collect();
    assert_eq!(
        opts,
        vec![CARD_OPTION_REPLY_UNMANAGED_PI, CARD_OPTION_DISMISS_NOTICE]
    );

    // 5. Remote Reply via Hub REST (`reply_unmanaged_pi`) -> real `pi.sendUserMessage` Turn 2.
    let card1_id = card1["card_id"].as_str().unwrap().to_string();
    let (decide_status, decide_resp) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{card1_id}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_REPLY_UNMANAGED_PI,
                "note": "Proceed with plan A"
            }),
        )
        .await;
    assert_eq!(decide_status, 200, "decide failed: {decide_resp}");
    assert_eq!(
        decide_resp["chosen_option_id"],
        CARD_OPTION_REPLY_UNMANAGED_PI
    );

    wait_for(
        "Turn 2 refreshed UnmanagedInteractiveIdle card",
        STEP_TIMEOUT,
        || async {
            let cards = inbox_cards_of_kind(&stack, "unmanaged_interactive_idle").await;
            cards.iter().any(|c| {
                c.get("session_id").and_then(Value::as_str) == Some(pi_session_id.as_str())
                    && c.get("card_id").and_then(Value::as_str) != Some(card1_id.as_str())
                    && c.get("question")
                        .and_then(Value::as_str)
                        .is_some_and(|q| q.contains("Plan A applied cleanly."))
            })
        },
    )
    .await;
    let card2 = inbox_cards_of_kind(&stack, "unmanaged_interactive_idle")
        .await
        .into_iter()
        .find(|c| {
            c.get("session_id").and_then(Value::as_str) == Some(pi_session_id.as_str())
                && c.get("card_id").and_then(Value::as_str) != Some(card1_id.as_str())
        })
        .expect("Turn 2 card");
    let card2_id = card2["card_id"].as_str().unwrap().to_string();

    // 6. FleetMonitor `InjectFeedback` path -> Turn 3 (`200 OK`), while OpenCode gets `409 Conflict`.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let oc_hb = LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
        session_id: "unm-oc-guard".to_string(),
        agent_kind: Some(AgentRuntimeKind::OpenCode),
        pid: Some(std::process::id()),
        cwd: Some(temp_home.to_string_lossy().to_string()),
        session_label: Some("oc-guard".to_string()),
        agent_session_id: None,
        state: AgentRunState::Idle,
        active_tool: None,
        tool_call_id: None,
        tool_started_at_ms: None,
        last_turn_duration_ms: Some(1_000),
        turn_summary: Some("oc idle".to_string()),
        seq_id: 1,
        reported_at_ms: 1_732_000_010_000,
    });
    let oc_resp = http
        .post(format!(
            "{}{}",
            stack.worker().ipc_base_url(),
            oc_hb.endpoint()
        ))
        .header(IPC_TOKEN_HEADER, stack.worker().ipc_token())
        .json(&oc_hb)
        .send()
        .await
        .unwrap();
    assert_eq!(oc_resp.status().as_u16(), 200);

    wait_for(
        "opencode session visible in fleet",
        STEP_TIMEOUT,
        || async {
            let (_status, sessions) = stack.commander.get("/api/v1/sessions").await;
            sessions
                .get("sessions")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|s| s["session_id"] == "unm-oc-guard"))
        },
    )
    .await;

    let (oc_fb_status, _) = stack
        .commander
        .post(
            "/api/v1/sessions/unm-oc-guard/feedback",
            json!({ "message": "hello" }),
        )
        .await;
    assert_eq!(oc_fb_status, 409);

    let (pi_fb_status, _) = stack
        .commander
        .post(
            &format!("/api/v1/sessions/{pi_session_id}/feedback"),
            json!({ "message": "Wrap up and summarize" }),
        )
        .await;
    assert_eq!(pi_fb_status, 200);

    wait_for(
        "Turn 3 refreshed UnmanagedInteractiveIdle card",
        STEP_TIMEOUT,
        || async {
            let cards = inbox_cards_of_kind(&stack, "unmanaged_interactive_idle").await;
            cards.iter().any(|c| {
                c.get("session_id").and_then(Value::as_str) == Some(pi_session_id.as_str())
                    && c.get("card_id").and_then(Value::as_str) != Some(card2_id.as_str())
                    && c.get("question")
                        .and_then(Value::as_str)
                        .is_some_and(|q| q.contains("Summary: all done."))
            })
        },
    )
    .await;

    {
        let seen = llm_state.turns_seen.lock().unwrap();
        assert!(seen.len() >= 3, "expected 3 LLM turns, saw {seen:?}");
        assert!(seen[1].contains("Proceed with plan A"));
        assert!(seen[2].contains("Wrap up and summarize"));
    }

    // 7. Cleanly exit `pi` and verify session ends + open idle card is superseded.
    drop(pi_stdin);
    let _ = tokio::time::timeout(STEP_TIMEOUT, pi_child.wait()).await;
    stdout_task.abort();
    stderr_task.abort();

    wait_for(
        "pi session ended and idle card superseded",
        STEP_TIMEOUT,
        || async {
            let (_status, sessions) = stack.commander.get("/api/v1/sessions").await;
            let still_live = sessions
                .get("sessions")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|s| s["session_id"] == pi_session_id));
            let open_idle = inbox_cards_of_kind(&stack, "unmanaged_interactive_idle")
                .await
                .into_iter()
                .any(|c| {
                    c.get("session_id").and_then(Value::as_str) == Some(pi_session_id.as_str())
                });
            !still_live && !open_idle
        },
    )
    .await;

    llm_task.abort();
}
