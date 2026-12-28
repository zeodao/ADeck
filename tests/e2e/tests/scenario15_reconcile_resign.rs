//! Scenario 15 — Ticket 02: 可重新签收（re-sign-off）。
//!
//! Proven end-to-end against real `panel-hub`, real `solution-mcp`, real `panel-worker`, real
//! L1 `pi-panel-bridge`, real Git, and real `pi` driven by a mock OpenAI-compatible LLM (the
//! ADR-0020 Stage 2 shape, as in scenario 13/14):
//!
//! 1. One brief is grilled, wrapped up and frozen; the Stage 3 orchestrator session parks on the
//!    keep-alive path; the Worker is stopped and the on-disk ledger is sealed behind its back;
//!    the reboot reconcile completes Stage 3 and the brief enters `Accept` with one
//!    `stage4_sign_off` card and a bundle at head `H1` (scenario 14's shape).
//! 2. The integration branch gains its own commit (`H2`, the manual conflict-resolution shape)
//!    and `main` (the target) moves on its own (`M2`).
//! 3. `HubCommand::ReconcileIntegration` (enqueued into the real outbox) merges `main` into
//!    `panel/<brief>/integration` (`H3`), re-runs the acceptance commands, and re-offers the
//!    bundle because the offered head changed: `previous_head_commit_sha == H1`, the old→new
//!    diff lists both the brief's own commit and the merged target commit.
//! 4. The Hub replaces the stored bundle, supersedes the old `stage4_sign_off` card, and opens a
//!    fresh one whose question names `H1 → H3` and the changed files; a repeated reconcile (head
//!    unchanged) re-offers nothing and opens no second card.
//! 5. The Commander signs the new card with `accept_and_merge`: `main` fast-forwards to `H3`
//!    with no `SignedOffCommitMismatch` — the sign-off SHA the Worker enforces is the new head.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use panel_e2e::support::fixtures::mcp_proposal;
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::wire::{HubCommand, ReconcileIntegrationCommand};
use panel_protocol::{
    CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_REPLY_GRILL,
    CARD_OPTION_WRAP_UP_GRILL,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const BRIEF: &str = "b15a";

#[derive(Clone)]
struct MockStage2Llm {
    calls: Arc<Mutex<Vec<Value>>>,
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

/// The grill conversation needs three model turns (question → reply ack → wrap-up tool chain);
/// the Stage 3 orchestrator conversation only ever reaches turn 1 and gets a plain text reply,
/// which parks it on the `ADR-0021` keep-alive path without touching the ledger.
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
    // This scenario drives exactly one brief.
    let brief_id = BRIEF;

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

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=panel e2e",
            "-c",
            "user.email=panel-e2e@example.test",
        ])
        .args(args)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Uses real local pi CLI (mock 127.0.0.1 LLM); run explicitly with --ignored"]
async fn reconcile_after_head_change_reoffers_the_bundle_and_re_signs() {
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

    // 3. One brief through the ADR-0020 persistent grill to `Approve & Freeze`.
    let (status, create_body) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({
                "brief": {
                    "project_id": stack.project_id,
                    "brief_id": BRIEF,
                    "title": "Ticket 02 场景 可重新签收",
                    "goal": "验证 head 变化后重发 bundle 并重新签收",
                    "target_modules": ["<REPO_ROOT>/src"],
                    "constraints": [],
                    "fast_track": false,
                    "created_at_ms": 1_732_000_000_000_i64
                },
                "head_commit_sha": head_sha
            }),
        )
        .await;
    assert_eq!(status, 201, "create {BRIEF}: {create_body}");

    wait_for(&format!("{BRIEF} grill turn 1"), STEP_TIMEOUT, || async {
        !cards_for_brief(&stack, "stage2_grill", BRIEF)
            .await
            .is_empty()
    })
    .await;
    let card1 = cards_for_brief(&stack, "stage2_grill", BRIEF)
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
    assert_eq!(st, 200, "{BRIEF} reply_grill");

    wait_for(&format!("{BRIEF} grill turn 2"), STEP_TIMEOUT, || async {
        cards_for_brief(&stack, "stage2_grill", BRIEF)
            .await
            .iter()
            .any(|c| c["card_id"] != card1["card_id"])
    })
    .await;
    let card2 = cards_for_brief(&stack, "stage2_grill", BRIEF)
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
    assert_eq!(st, 200, "{BRIEF} wrap_up");

    wait_for(&format!("{BRIEF} spec gate"), STEP_TIMEOUT, || async {
        !cards_for_brief(&stack, "stage2_spec_gate", BRIEF)
            .await
            .is_empty()
    })
    .await;
    let gate = cards_for_brief(&stack, "stage2_spec_gate", BRIEF)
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
    assert_eq!(st, 200, "{BRIEF} freeze: {body}");

    // 4. Stage 3 parks; the Worker is stopped and the ledger sealed behind its back; the reboot
    //    reconcile completes Stage 3 and the brief enters `Accept` (scenario 14's shape).
    wait_for(&format!("{BRIEF} Stage 3 parked"), STEP_TIMEOUT, || async {
        !cards_for_brief(&stack, "stage3_blocked_question", BRIEF)
            .await
            .is_empty()
    })
    .await;

    stack.take_worker().expect("running worker").stop().await;
    let flow_dir = integration_worktree(&stack, BRIEF)
        .join(".pi")
        .join("matt-implement")
        .join(BRIEF);
    fs::create_dir_all(&flow_dir).expect("flow dir");
    fs::write(
        flow_dir.join("ledger.md"),
        "---\nstate: complete（封账 2026-12-16 19:59:57）\noutcome: completed\nbranch: panel/b15a/integration\nfinal: ready (d60fcea5)\n---\n\n| Ticket | Title | Status | Wave | Reviewer |\n| :--- | :--- | :--- | :--- | :--- |\n| 01 | adapt | done | 1 | pass |\n",
    )
    .expect("sealed ledger.md");
    let scratch_dir = integration_worktree(&stack, BRIEF)
        .join(".scratch")
        .join(BRIEF);
    fs::create_dir_all(&scratch_dir).expect("scratch dir");
    fs::write(
        scratch_dir.join("acceptance-guide.md"),
        "## 模块：重新签收\n- [ ] 验收指南已就绪\n",
    )
    .expect("acceptance-guide.md");
    stack.start_worker_with(wcfg.clone()).await;

    wait_for(
        "sealed brief enters Accept within one reconcile cycle",
        STEP_TIMEOUT,
        || async { stack.commander.brief(BRIEF).await["brief"]["stage"] == "accept" },
    )
    .await;
    let first_cards = cards_for_brief(&stack, "stage4_sign_off", BRIEF).await;
    assert_eq!(first_cards.len(), 1, "exactly one Stage 4 sign-off card");
    let old_card_id = first_cards[0]["card_id"].as_str().unwrap().to_string();

    // 5. Heads move: the integration branch gains its own commit (the manual conflict-resolution
    //    shape, ticket 03's "我已手动解完"), and `main` moves on its own. The head the first offer
    //    recorded is read from the Worker's durable `stage4-offered` marker.
    let offered_head = fs::read_to_string(
        stack
            .repo
            .temp_dir()
            .join("panel-home/state")
            .join(&stack.project_id)
            .join(BRIEF)
            .join("stage4-offered"),
    )
    .expect("the stage4-offered marker records the offered head")
    .trim()
    .to_string();
    assert!(!offered_head.is_empty());
    let integration_wt = integration_worktree(&stack, BRIEF);
    fs::create_dir_all(integration_wt.join("src")).expect("src dir");
    fs::write(
        integration_wt.join("src/feature.rs"),
        "pub fn feature() -> u32 { 1 }\n",
    )
    .expect("brief work");
    git_out(&integration_wt, &["add", "-A"]);
    git_out(
        &integration_wt,
        &["commit", "-m", "fix(b15a): resolve on integration"],
    );
    let integration_branch = format!("panel/{BRIEF}/integration");
    let h1 = git_out(
        stack.repo.root(),
        &["rev-parse", &format!("refs/heads/{integration_branch}")],
    );
    assert_ne!(
        h1, offered_head,
        "the integration branch gained its own commit"
    );

    stack
        .repo
        .write("src/growth.rs", "pub fn grown() -> u32 { 7 }\n");
    stack.repo.commit_all("target moves on");
    let m2 = stack.repo.head_sha();
    assert_ne!(m2, h1);

    // 6. `ReconcileIntegration` through the real outbox: merge `main` into the integration
    //    branch, re-run acceptance, re-offer the bundle because the offered head changed.
    let command = HubCommand::ReconcileIntegration(ReconcileIntegrationCommand {
        project_id: stack.project_id.clone(),
        brief_id: BRIEF.to_string(),
        integration_branch: integration_branch.clone(),
        target_branch: "main".to_string(),
        global_acceptance_cmds: vec!["true".to_string()],
        // Ticket 02 path: no signed-off-head check — the same-head reconcile stays a lenient
        // idempotent no-op (ticket 03's `conflict_resolved_retry` sets the field).
        expected_previous_head: None,
    });
    stack
        .hub
        .db
        .enqueue_outbox_command(
            "cmd-scenario15-reconcile",
            &stack.hub.worker_id,
            Some(&stack.project_id),
            &serde_json::to_string(&command).expect("serialize ReconcileIntegration"),
            1_732_000_000_000,
        )
        .await
        .expect("enqueue reconcile");

    wait_for(
        "the reconciled bundle replaces the offered one",
        STEP_TIMEOUT,
        || async {
            let (_, body) = stack
                .commander
                .get(&format!("/api/v1/briefs/{BRIEF}/acceptance-bundle"))
                .await;
            let head = body["bundle"]["head_commit_sha"].as_str().unwrap_or("");
            let previous = body["bundle"]["previous_head_commit_sha"]
                .as_str()
                .unwrap_or("");
            !head.is_empty() && head != h1 && head != offered_head && previous == offered_head
        },
    )
    .await;
    let (_, bundle_body) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF}/acceptance-bundle"))
        .await;
    let h3 = bundle_body["bundle"]["head_commit_sha"]
        .as_str()
        .expect("reconciled head")
        .to_string();
    assert_ne!(h3, h1, "the reconcile merged the target: {bundle_body}");
    assert_eq!(
        bundle_body["bundle"]["previous_head_commit_sha"],
        json!(offered_head),
        "the re-offered bundle names the superseded head: {bundle_body}"
    );
    let change_paths = bundle_body["bundle"]["head_change_files"]
        .as_array()
        .expect("the bundle carries the old→new diff")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect::<Vec<_>>();
    assert!(
        change_paths.iter().any(|p| p.ends_with("src/growth.rs")),
        "the merged target commit appears in the old→new diff: {change_paths:?}"
    );
    assert!(
        change_paths.iter().any(|p| p.ends_with("src/feature.rs")),
        "the integration commit appears in the old→new diff: {change_paths:?}"
    );
    assert_eq!(
        bundle_body["bundle"]["global_verify_report"]["passed"],
        json!(true),
        "the acceptance re-ran on the merged head: {bundle_body}"
    );
    assert_eq!(
        git_out(stack.repo.root(), &["rev-parse", &format!("{h3}^1"),]),
        h1,
        "the reconciled head merges the integration work on top"
    );
    assert_eq!(
        git_out(stack.repo.root(), &["rev-parse", &format!("{h3}^2"),]),
        m2,
        "the reconciled head merges the moved target in"
    );

    // 7. The Hub superseded the old sign-off card and opened a fresh one naming `old → new`.
    wait_for(
        "a fresh sign-off card replaces the superseded one",
        STEP_TIMEOUT,
        || async {
            let cards = cards_for_brief(&stack, "stage4_sign_off", BRIEF).await;
            cards.len() == 1 && cards[0]["card_id"].as_str() != Some(old_card_id.as_str())
        },
    )
    .await;
    let new_cards = cards_for_brief(&stack, "stage4_sign_off", BRIEF).await;
    assert_eq!(new_cards.len(), 1, "exactly one open sign-off card remains");
    let new_card_id = new_cards[0]["card_id"].as_str().unwrap().to_string();
    let question = new_cards[0]["question"].as_str().expect("question");
    assert!(
        question.contains(offered_head.as_str()) && question.contains(h3.as_str()),
        "the card shows old head → new head: {question}"
    );
    assert!(
        question.contains("changed file(s)"),
        "the card summarizes the old→new diff: {question}"
    );

    // A repeated reconcile with an unchanged head re-offers nothing and opens no second card.
    stack
        .hub
        .db
        .enqueue_outbox_command(
            "cmd-scenario15-reconcile-again",
            &stack.hub.worker_id,
            Some(&stack.project_id),
            &serde_json::to_string(&command).expect("serialize ReconcileIntegration"),
            1_732_000_000_001,
        )
        .await
        .expect("enqueue idempotent reconcile");
    wait_for("the repeated reconcile retires", STEP_TIMEOUT, || async {
        stack
            .hub
            .db
            .unacked_outbox_commands(&stack.hub.worker_id)
            .await
            .expect("read unacked outbox commands")
            .is_empty()
    })
    .await;
    let stable_cards = cards_for_brief(&stack, "stage4_sign_off", BRIEF).await;
    assert_eq!(
        stable_cards.len(),
        1,
        "a same-head reconcile never opens a second card: {stable_cards:?}"
    );
    assert_eq!(
        stable_cards[0]["card_id"].as_str(),
        Some(new_card_id.as_str()),
        "the same card stays open"
    );

    // 8. The Commander signs the new card: `main` fast-forwards to the reconciled head with no
    //    `SignedOffCommitMismatch`.
    let (st, body) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{new_card_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE, "note": "re-sign" }),
        )
        .await;
    assert_eq!(st, 200, "re-sign must succeed: {body}");
    wait_for(
        "main fast-forwards to the reconciled head",
        STEP_TIMEOUT,
        || async { stack.repo.head_sha() == h3 },
    )
    .await;

    llm_task.abort();
}
