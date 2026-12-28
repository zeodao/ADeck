//! Scenario 14 — Ticket 03: worker restart auto-completes a sealed Stage 3 ledger.
//!
//! Proven end-to-end against real `panel-hub`, real `solution-mcp`, real `panel-worker`, real L1
//! `pi-panel-bridge`, real Git, and real `pi` driven by a mock OpenAI-compatible LLM (the
//! ADR-0020 Stage 2 shape, as in scenario 13):
//!
//! 1. Two briefs are grilled, wrapped up and frozen; Stage 3 orchestrator sessions start, find no
//!    ledger, and park on the `ADR-0021` keep-alive path (`stage3_blocked_question` fallback
//!    cards) with their `DispatchImplementFlow` commands left in flight.
//! 2. The Worker is stopped without notifying the Hub (crash/reboot), and brief A's on-disk
//!    ledger is then sealed behind its back — the real incident shape: the ledger was sealed
//!    (`state: complete（封账 …）` / `outcome: completed` / `final: ready (<runId>)`) but the
//!    completion events never reached the Hub.
//! 3. Worker reboot: the boot reconcile scan reports brief A's sealed ledger in the
//!    `ReconcileSnapshot`, so the Hub opens **no** `Stage 3 需要故障恢复` recovery card for it;
//!    within one reconcile cycle the Worker re-emits `ImplementFlowCompleted` + the Stage 4
//!    offer and brief A enters `Accept` — without spawning any session.
//! 4. Brief B, whose ledger is still absent/`state: running`, keeps the existing recovery-card
//!    path (`degraded_recovery`) and stays in `Implement`.
//! 5. A second reboot (the same scenario triggered again) re-emits only the completion event:
//!    the durable `stage4-offered` marker gates the bundle, so no second `AcceptanceBundleReady`
//!    and no second `stage4_sign_off` card ever appear.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use panel_e2e::support::fixtures::mcp_proposal;
use panel_e2e::support::pi_env::scrub_process_host_pi_env;
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_REPLY_GRILL, CARD_OPTION_WRAP_UP_GRILL,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const BRIEF_SEALED: &str = "b14a";
const BRIEF_RUNNING: &str = "b14b";

#[derive(Clone)]
struct MockStage2Llm {
    calls: Arc<Mutex<Vec<Value>>>,
}

fn last_user_text(body: &Value) -> String {
    body.get("messages")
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
        .unwrap_or_default()
}

fn sse_text_response(id: &str, text: &str) -> impl IntoResponse {
    let chunk1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1_732_000_000_i64,
        "model": "mock-model",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": Value::Null
        }]
    });
    let chunk2 = json!({
        "id": id,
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
}

fn sse_tool_call_response(id: &str, call_id: &str, name: &str, args: Value) -> impl IntoResponse {
    let args_str = serde_json::to_string(&args).unwrap();
    let chunk1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1_732_000_000_i64,
        "model": "mock-model",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": args_str }
                }]
            },
            "finish_reason": Value::Null
        }]
    });
    let chunk2 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 1_732_000_000_i64,
        "model": "mock-model",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }]
    });
    let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/event-stream")],
        sse,
    )
        .into_response()
}

/// The grill conversations need three model turns each (question → reply ack → wrap-up tool
/// chain); the Stage 3 orchestrator conversations only ever reach turn 1 and get a plain text
/// reply, which parks them on the `ADR-0021` keep-alive path without touching the ledger.
async fn mock_chat_completions(
    State(state): State<MockStage2Llm>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let call_idx = {
        let mut calls = state.calls.lock().unwrap();
        let idx = calls.len();
        calls.push(body.clone());
        idx
    };
    let id = format!("c-{call_idx}");

    let msgs = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let last_role = msgs
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_turns = msgs
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .count();
    // Each conversation (grill or Stage 3 orchestrator) names its brief; the wrap-up tool chain
    // must write into that brief's `.scratch/` inside its own integration worktree.
    let user_text = last_user_text(&body);
    let brief_id = if user_text.contains(BRIEF_RUNNING) {
        BRIEF_RUNNING
    } else {
        BRIEF_SEALED
    };

    if user_turns == 3 && last_role == "user" {
        // WrapUp step 1: write spec.md.
        return sse_tool_call_response(
            &id,
            "call-spec",
            "write",
            json!({
                "path": format!(".scratch/{brief_id}/spec.md"),
                "content": format!("# {brief_id} Spec\n\n基于真实运行环境的规格说明。\n")
            }),
        )
        .into_response();
    }
    if user_turns >= 3 {
        // Chain: after spec.md -> issues/01-adapt.md -> GLOSSARY.md -> done.
        let tool_count_after_user = msgs
            .iter()
            .rev()
            .take_while(|m| m.get("role").and_then(Value::as_str) != Some("user"))
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
            .count();
        if tool_count_after_user == 1 {
            return sse_tool_call_response(
                &id,
                "call-issue",
                "write",
                json!({
                    "path": format!(".scratch/{brief_id}/issues/01-adapt.md"),
                    "content": "# 01: 适配实现\n\n**Status:** ready-for-agent\n**Blocked by:** —\n\n* `owned_paths`: `src/**`\n* `verify_cmds`: `cargo test`\n"
                }),
            )
            .into_response();
        }
        if tool_count_after_user == 2 {
            return sse_tool_call_response(
                &id,
                "call-glossary",
                "write",
                json!({
                    "path": "GLOSSARY.md",
                    "content": "# Glossary\n\n- **SharedWorktree**: Stage 2/3 shared integration worktree.\n"
                }),
            )
            .into_response();
        }
        return sse_text_response(
            &id,
            "已完成 spec.md、issues/01-adapt.md 与 GLOSSARY.md 收尾落盘。",
        )
        .into_response();
    }
    if user_turns == 2 {
        return sse_text_response(&id, "已无更多问题，可确认收尾。").into_response();
    }
    // Turn 1 (grill question, and every Stage 3 orchestrator turn): plain text.
    sse_text_response(&id, "当前方案是否确认？请回复后选择收尾。").into_response()
}

async fn cards_for_brief(stack: &Stack, kind: &str, brief_id: &str) -> Vec<Value> {
    stack
        .commander
        .inbox()
        .await
        .get("cards")
        .and_then(Value::as_array)
        .map(|cards| {
            cards
                .iter()
                .filter(|c| {
                    c.get("kind").and_then(Value::as_str) == Some(kind)
                        && c.get("brief_id").and_then(Value::as_str) == Some(brief_id)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn integration_worktree(stack: &Stack, brief_id: &str) -> PathBuf {
    stack
        .repo
        .temp_dir()
        .join("worktrees")
        .join(&stack.project_id)
        .join(format!("{brief_id}-integration"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Uses real local pi CLI (mock 127.0.0.1 LLM); run explicitly with --ignored"]
async fn restart_with_sealed_ledger_auto_completes_stage3_without_recovery_card() {
    // The real `pi` is spawned by the in-process Worker's `PiDriver`, which inherits this test
    // process's environment: scrub the host's `PI_*` variables so the spawned `pi`'s bridge never
    // classifies itself as a subagent child, even under a `pi`-nested gate shell.
    scrub_process_host_pi_env();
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

    // 1. Mock OpenAI-compatible LLM server.
    let llm_state = MockStage2Llm {
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let llm_router = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(llm_state.clone());
    let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    let llm_task = tokio::spawn(async move {
        let _ = axum::serve(llm_listener, llm_router).await;
    });

    // 2. Boot Hub + repo; configure ~/.pi/agent for real pi.
    let mut stack = Stack::boot(mcp_proposal()).await;
    let temp_home = stack.repo.temp_dir().to_path_buf();
    std::env::set_var("HOME", &temp_home);

    stack.repo.write(".gitignore", ".scratch/\n.pi/\ntarget/\n");
    stack.repo.write("GLOSSARY.md", "# Glossary\n");
    stack.repo.commit_all("gitignore + glossary");
    let head_sha = stack.repo.head_sha();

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
    fs::write(
        pi_agent_dir.join("settings.json"),
        serde_json::to_string_pretty(&json!({
            "defaultProvider": "mock",
            "defaultModel": "mock-model"
        }))
        .unwrap(),
    )
    .unwrap();

    let mut wcfg = stack.worker_config();
    wcfg.pi_binary_path = pi_bin;
    wcfg.bridge_extension_path = Some(bridge_dir);
    wcfg.sanitizer_enabled = false;
    wcfg.global_acceptance_cmds = vec!["true".to_string()];
    wcfg.projects[0].acceptance_cmds = vec!["true".to_string()];
    stack.start_worker_with(wcfg.clone()).await;

    // 3. Two briefs through the ADR-0020 persistent grill to `Approve & Freeze`.
    for brief_id in [BRIEF_SEALED, BRIEF_RUNNING] {
        let (status, create_body) = stack
            .commander
            .post(
                &format!("/api/v1/projects/{}/briefs", stack.project_id),
                json!({
                    "brief": {
                        "project_id": stack.project_id,
                        "brief_id": brief_id,
                        "title": format!("Ticket 03 场景 {brief_id}"),
                        "goal": "验证重启后封账台账自动补齐",
                        "target_modules": ["<REPO_ROOT>/src"],
                        "constraints": [],
                        "fast_track": false,
                        "created_at_ms": 1_732_000_000_000_i64
                    },
                    "head_commit_sha": head_sha
                }),
            )
            .await;
        assert_eq!(status, 201, "create {brief_id}: {create_body}");

        wait_for(
            &format!("{brief_id} grill turn 1"),
            STEP_TIMEOUT,
            || async {
                !cards_for_brief(&stack, "stage2_grill", brief_id)
                    .await
                    .is_empty()
            },
        )
        .await;
        let card1 = cards_for_brief(&stack, "stage2_grill", brief_id)
            .await
            .remove(0);
        let (st, _) = stack
            .commander
            .post(
                &format!(
                    "/api/v1/attention-inbox/{}/resolve",
                    card1["card_id"].as_str().unwrap()
                ),
                json!({ "chosen_option_id": CARD_OPTION_REPLY_GRILL, "note": "按方案推进" }),
            )
            .await;
        assert_eq!(st, 200, "{brief_id} reply_grill");

        wait_for(
            &format!("{brief_id} grill turn 2"),
            STEP_TIMEOUT,
            || async {
                cards_for_brief(&stack, "stage2_grill", brief_id)
                    .await
                    .iter()
                    .any(|c| c["card_id"] != card1["card_id"])
            },
        )
        .await;
        let card2 = cards_for_brief(&stack, "stage2_grill", brief_id)
            .await
            .into_iter()
            .find(|c| c["card_id"] != card1["card_id"])
            .expect("second grill card");
        let (st, _) = stack
            .commander
            .post(
                &format!(
                    "/api/v1/attention-inbox/{}/resolve",
                    card2["card_id"].as_str().unwrap()
                ),
                json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
            )
            .await;
        assert_eq!(st, 200, "{brief_id} wrap_up");

        wait_for(&format!("{brief_id} spec gate"), STEP_TIMEOUT, || async {
            !cards_for_brief(&stack, "stage2_spec_gate", brief_id)
                .await
                .is_empty()
        })
        .await;
        let gate = cards_for_brief(&stack, "stage2_spec_gate", brief_id)
            .await
            .remove(0);
        let (st, body) = stack
            .commander
            .post(
                &format!(
                    "/api/v1/attention-inbox/{}/resolve",
                    gate["card_id"].as_str().unwrap()
                ),
                json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
            )
            .await;
        assert_eq!(st, 200, "{brief_id} freeze: {body}");
    }

    // 4. Both Stage 3 orchestrator sessions start, find no ledger, and park on the keep-alive
    //    path (fallback `stage3_blocked_question` cards) with their commands in flight.
    for brief_id in [BRIEF_SEALED, BRIEF_RUNNING] {
        wait_for(
            &format!("{brief_id} Stage 3 parked"),
            STEP_TIMEOUT,
            || async {
                !cards_for_brief(&stack, "stage3_blocked_question", brief_id)
                    .await
                    .is_empty()
            },
        )
        .await;
        let detail = stack.commander.brief(brief_id).await;
        assert_eq!(detail["brief"]["stage"], "implement", "{detail}");
    }

    // 5. Crash: stop the Worker without notifying the Hub, then seal brief A's ledger behind
    //    its back — the real ledger-core.js sealed header (ticket 01's lenient-parse target).
    stack.take_worker().expect("running worker").stop().await;
    let flow_dir = integration_worktree(&stack, BRIEF_SEALED)
        .join(".pi")
        .join("matt-implement")
        .join(BRIEF_SEALED);
    fs::create_dir_all(&flow_dir).expect("flow dir");
    fs::write(
        flow_dir.join("ledger.md"),
        "---\nstate: complete（封账 2026-12-16 19:59:57）\noutcome: completed\nbranch: panel/b14a/integration\nfinal: ready (d60fcea5)\n---\n\n| Ticket | Title | Status | Wave | Reviewer |\n| :--- | :--- | :--- | :--- | :--- |\n| 01 | adapt | done | 1 | pass |\n",
    )
    .expect("sealed ledger.md");
    let scratch_dir = integration_worktree(&stack, BRIEF_SEALED)
        .join(".scratch")
        .join(BRIEF_SEALED);
    fs::create_dir_all(&scratch_dir).expect("scratch dir");
    fs::write(
        scratch_dir.join("acceptance-guide.md"),
        "## 模块：重启自动补齐\n- [ ] 封账需求直接进入 Accept\n",
    )
    .expect("acceptance-guide.md");

    // 6. Reboot: one reconcile cycle later brief A must be in `Accept`, with NO
    //    `Stage 3 需要故障恢复` card, while brief B keeps the recovery-card path.
    stack.start_worker_with(wcfg.clone()).await;

    wait_for(
        "sealed brief enters Accept within one reconcile cycle",
        STEP_TIMEOUT,
        || async { stack.commander.brief(BRIEF_SEALED).await["brief"]["stage"] == "accept" },
    )
    .await;

    let sealed_detail = stack.commander.brief(BRIEF_SEALED).await;
    assert_eq!(
        sealed_detail["implement_flow_ledger"]["state"],
        json!("complete"),
        "{sealed_detail}"
    );
    assert_eq!(
        sealed_detail["implement_flow_ledger"]["final_review_status"],
        json!("ready (d60fcea5)"),
        "the real sealed header must be projected verbatim (ticket 01)"
    );
    assert_eq!(
        cards_for_brief(&stack, "stage4_sign_off", BRIEF_SEALED)
            .await
            .len(),
        1,
        "exactly one Stage 4 sign-off card"
    );
    assert!(
        cards_for_brief(&stack, "degraded_recovery", BRIEF_SEALED)
            .await
            .is_empty(),
        "a sealed Stage 3 ledger must never open a recovery card"
    );

    wait_for(
        "running brief keeps the recovery-card path",
        STEP_TIMEOUT,
        || async {
            !cards_for_brief(&stack, "degraded_recovery", BRIEF_RUNNING)
                .await
                .is_empty()
        },
    )
    .await;
    let running_detail = stack.commander.brief(BRIEF_RUNNING).await;
    assert_eq!(
        running_detail["brief"]["stage"], "implement",
        "{running_detail}"
    );
    assert!(
        cards_for_brief(&stack, "stage4_sign_off", BRIEF_RUNNING)
            .await
            .is_empty(),
        "an unsealed ledger must never auto-complete"
    );

    // 7. The same scenario triggered again (second reboot): `stage4-offered` gates the bundle —
    //    no second `AcceptanceBundleReady`, no second sign-off card, brief A stays in `Accept`.
    let reconciles_before = stack
        .hub
        .tap
        .records()
        .iter()
        .filter(|r| r.path.contains("/api/v1/worker/reconcile"))
        .count();
    stack.take_worker().expect("running worker").stop().await;
    stack.start_worker_with(wcfg).await;
    wait_for(
        "worker re-reconciles after second reboot",
        STEP_TIMEOUT,
        || async {
            stack
                .hub
                .tap
                .records()
                .iter()
                .filter(|r| r.path.contains("/api/v1/worker/reconcile"))
                .count()
                > reconciles_before
        },
    )
    .await;

    let still_sealed = stack.commander.brief(BRIEF_SEALED).await;
    assert_eq!(still_sealed["brief"]["stage"], "accept", "{still_sealed}");
    assert_eq!(
        cards_for_brief(&stack, "stage4_sign_off", BRIEF_SEALED)
            .await
            .len(),
        1,
        "the repeated reconcile must not produce a second sign-off card"
    );
    assert!(
        cards_for_brief(&stack, "degraded_recovery", BRIEF_SEALED)
            .await
            .is_empty(),
        "no recovery card even after the repeated reboot"
    );

    llm_task.abort();
}
