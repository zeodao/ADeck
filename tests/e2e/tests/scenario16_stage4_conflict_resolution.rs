//! Scenario 16 — Ticket 03: 合入冲突的出路（冲突卡 + 冲突解析 agent + 手动解法）。
//!
//! Proven end-to-end against real `panel-hub`, real `solution-mcp`, real `panel-worker`, real
//! L1 `pi-panel-bridge`, real Git, and real `pi` driven by a mock OpenAI-compatible LLM (the
//! ADR-0020 Stage 2 shape, as in scenario 13/14/15):
//!
//! 1. One brief reaches `Accept` with a bundle at head `H0` (scenario 15's boot shape).
//! 2. **Whitelist conflict (option a)**: both sides edit `GLOSSARY.md`;
//!    `HubCommand::ResolveConflictWithAgent` (enqueued into the real outbox) runs the real
//!    conflict-resolution agent (`pi` on the mock LLM), which unions the glossary and concludes
//!    the merge; the acceptance re-run passes, the bundle is re-offered, and a fresh
//!    `stage4_sign_off` card names `old → new`; the Commander signs and `main` fast-forwards.
//! 3. **Red-acceptance gate**: a second whitelist conflict is agent-resolved but the dispatch
//!    carries a failing acceptance command — no bundle is re-offered; the reopened conflict card
//!    shows the acceptance failure and stays actionable.
//! 4. **Manual retry (option b)**: resolving that conflict card with `conflict_resolved_retry`
//!    dispatches `ReconcileIntegration` checked against the signed-off head; the passing project
//!    acceptance commands gate the re-offer → new bundle → new card → sign → merge.
//! 5. **Code conflict (option a blocked)**: both sides edit `src/lib.rs`; the Worker never
//!    auto-resolves — a `Stage3BlockedQuestion` card opens with both provenances (commit
//!    subjects, hunk summary) and per-option trade-offs, next to an actionable conflict card
//!    listing the file and the three resolution paths (never an unconditional Retry). The
//!    Commander's `keep_integration_side` answer reaches the Worker via `DecisionReply`, applies
//!    the chosen side, re-offers the bundle, and the re-sign merges the integration side.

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
use panel_protocol::wire::{HubCommand, ResolveConflictWithAgentCommand};
use panel_protocol::{
    CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG, CARD_OPTION_APPROVE_AND_FREEZE,
    CARD_OPTION_CONFLICT_RESOLVED_RETRY, CARD_OPTION_REPLY_GRILL,
    CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT, CARD_OPTION_WRAP_UP_GRILL,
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
/// Concatenates a chat message's `content` parts (the mock LLM receives text-block arrays).
fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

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

    // Ticket 03: the conflict-resolution agent's one-shot prompt starts with the fixed sentence
    // below; script the whitelist union (both index stages of `GLOSSARY.md` unioned, duplicates
    // dropped, exactly the policy's union rule) and the concluding merge commit.
    let first_user = msgs
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map(message_text)
        .unwrap_or_default();
    if first_user.contains("resolving a Git merge conflict") {
        let tool_count_after_user = msgs
            .iter()
            .rev()
            .take_while(|m| m.get("role").and_then(Value::as_str) != Some("user"))
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
            .count();
        if tool_count_after_user == 0 {
            return sse_tool_call_response(
                &id,
                "call-union-glossary",
                "bash",
                json!({
                    "command": "{ git show :2:GLOSSARY.md; git show :3:GLOSSARY.md; } | awk 'NF && !seen[$0]++' > GLOSSARY.md"
                }),
            )
            .into_response();
        }
        if tool_count_after_user == 1 {
            return sse_tool_call_response(
                &id,
                "call-conclude-merge",
                "bash",
                json!({ "command": "git add GLOSSARY.md && git commit --no-edit" }),
            )
            .into_response();
        }
        return sse_text_response(&id, "白名单并集完成，merge 已提交。").into_response();
    }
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

/// Boots the full stack (real Hub, real Worker, real `pi` on a mock LLM) and drives one brief
/// through grill → freeze → parked Stage 3 → sealed-ledger reboot reconcile, ending in `Accept`
/// with exactly one `stage4_sign_off` card (scenario 15's boot shape).
async fn boot_to_stage4_accept() -> (Stack, tokio::task::JoinHandle<()>, String) {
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
    // The conflict-resolution agent's `git commit --no-edit` (mock LLM tool call) runs without
    // `-c` flags, so the repo itself must carry a committer identity.
    git_out(stack.repo.root(), &["config", "user.name", "panel e2e"]);
    git_out(
        stack.repo.root(),
        &["config", "user.email", "panel-e2e@example.test"],
    );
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
        "## 模块：冲突解决\n- [ ] 验收指南已就绪\n",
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

    (stack, llm_task, old_card_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Uses real local pi CLI (mock 127.0.0.1 LLM); run explicitly with --ignored"]
async fn conflict_paths_agent_red_gate_manual_retry_and_code_question_end_to_end() {
    let (stack, llm_task, old_card_id) = boot_to_stage4_accept().await;
    let mut prior_card_ids: Vec<String> = vec![old_card_id.clone()];
    let integration_branch = format!("panel/{BRIEF}/integration");
    let integration_wt = integration_worktree(&stack, BRIEF);

    // -- Act 1: whitelist conflict (option a) — the agent resolves it end to end. ------------
    fs::write(
        integration_wt.join("GLOSSARY.md"),
        "# Glossary\n\n- integration term\n",
    )
    .expect("integration glossary");
    git_out(&integration_wt, &["add", "-A"]);
    git_out(&integration_wt, &["commit", "-m", "brief glossary"]);
    stack
        .repo
        .write("GLOSSARY.md", "# Glossary\n\n- target term\n");
    stack.repo.commit_all("target glossary");

    enqueue_conflict_agent(&stack, "true").await;
    wait_for(
        "the agent-resolved bundle re-offers",
        STEP_TIMEOUT,
        || async {
            cards_for_brief(&stack, "stage4_sign_off", BRIEF)
                .await
                .iter()
                .any(|card| is_new_reoffer(card, &prior_card_ids))
        },
    )
    .await;
    let agent_card_id = newest_reoffer_card(&stack, &prior_card_ids).await["card_id"]
        .as_str()
        .unwrap()
        .to_string();
    let union_glossary = fs::read_to_string(integration_wt.join("GLOSSARY.md")).expect("glossary");
    assert!(
        union_glossary.contains("integration term") && union_glossary.contains("target term"),
        "the agent unioned both sides' entries: {union_glossary}"
    );
    prior_card_ids.push(agent_card_id);
    let agent_head = git_out(stack.repo.root(), &["rev-parse", &integration_branch]);
    assert_eq!(
        stack.repo.head_sha(),
        git_out(stack.repo.root(), &["rev-parse", "main"]),
        "without a sign-off `main` never moves"
    );

    // -- Act 2: red-acceptance gate — a resolution commit never re-offers on a red verdict. --
    fs::write(
        integration_wt.join("GLOSSARY.md"),
        "# Glossary\n\n- integration term\n- target term\n- integration wave 2\n",
    )
    .expect("integration glossary 2");
    git_out(&integration_wt, &["add", "-A"]);
    git_out(&integration_wt, &["commit", "-m", "brief glossary wave 2"]);
    stack.repo.write(
        "GLOSSARY.md",
        "# Glossary\n\n- integration term\n- target term\n- target wave 2\n",
    );
    stack.repo.commit_all("target glossary wave 2");
    enqueue_red_conflict_agent(&stack).await;
    wait_for(
        "the red acceptance reopens an actionable conflict card",
        STEP_TIMEOUT,
        || async {
            cards_for_brief(&stack, "stage4_sign_off", BRIEF)
                .await
                .iter()
                .any(|card| {
                    card["question"]
                        .as_str()
                        .is_some_and(|q| q.contains("acceptance failed"))
                })
        },
    )
    .await;
    // No bundle was re-offered: the stored bundle still describes the agent-resolved head.
    let (_, bundle_body) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF}/acceptance-bundle"))
        .await;
    let stored_head = bundle_body["bundle"]["head_commit_sha"]
        .as_str()
        .expect("stored bundle head")
        .to_string();
    let wave2_head = git_out(stack.repo.root(), &["rev-parse", &integration_branch]);
    assert_eq!(
        stored_head, agent_head,
        "the red verdict offered no bundle for the wave-2 resolution; stored head stays"
    );
    assert_ne!(wave2_head, agent_head, "the resolution commit landed");
    let red_card = cards_for_brief(&stack, "stage4_sign_off", BRIEF)
        .await
        .into_iter()
        .find(|card| {
            card["question"]
                .as_str()
                .is_some_and(|q| q.contains("acceptance failed"))
        })
        .expect("the red conflict card");
    let red_options: Vec<&str> = red_card["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|o| o["option_id"].as_str())
        .collect();
    assert_eq!(
        red_options,
        vec![
            CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT,
            CARD_OPTION_CONFLICT_RESOLVED_RETRY,
            CARD_OPTION_ACCEPT_AND_TAG,
        ],
        "the red conflict card stays actionable with the three resolution paths"
    );
    let red_card_id = red_card["card_id"].as_str().unwrap().to_string();

    // -- Act 3: manual retry (option b) — conflict_resolved_retry on the red card. -----------
    let (st, body) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{red_card_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_CONFLICT_RESOLVED_RETRY, "note": "retry" }),
        )
        .await;
    assert_eq!(st, 200, "conflict_resolved_retry must resolve: {body}");
    prior_card_ids.push(red_card_id.clone());
    wait_for(
        "the manual retry re-offers the bundle",
        STEP_TIMEOUT,
        || async {
            cards_for_brief(&stack, "stage4_sign_off", BRIEF)
                .await
                .iter()
                .any(|card| is_new_reoffer(card, &prior_card_ids))
        },
    )
    .await;
    let retried_card_id = newest_reoffer_card(&stack, &prior_card_ids).await["card_id"]
        .as_str()
        .unwrap()
        .to_string();
    prior_card_ids.push(retried_card_id);
    // The retried head is the agent's wave-2 resolution; the passing project acceptance
    // commands gated the re-offer, and `main` still has not moved.
    let (_, bundle_body) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF}/acceptance-bundle"))
        .await;
    assert_eq!(
        bundle_body["bundle"]["head_commit_sha"]
            .as_str()
            .expect("bundle head"),
        git_out(stack.repo.root(), &["rev-parse", &integration_branch]),
        "the retried bundle describes the wave-2 resolution head"
    );
    assert_eq!(
        stack.repo.head_sha(),
        git_out(stack.repo.root(), &["rev-parse", "main"]),
        "without a sign-off `main` never moves"
    );

    // -- Act 4: code conflict — no auto-resolution, question card + actionable conflict card. -
    fs::create_dir_all(integration_wt.join("src")).expect("src dir");
    fs::write(
        integration_wt.join("src/lib.rs"),
        "pub fn base() -> u32 { 2 }\n",
    )
    .expect("integration edit");
    git_out(&integration_wt, &["add", "-A"]);
    git_out(
        &integration_wt,
        &["commit", "-m", "integration code change"],
    );
    stack
        .repo
        .write("src/lib.rs", "pub fn base() -> u32 { 7 }\n");
    stack.repo.commit_all("target code change");
    enqueue_conflict_agent(&stack, "").await; // empty cmds → the Worker's project commands
    wait_for(
        "the code-conflict question card opens",
        STEP_TIMEOUT,
        || async {
            !cards_for_brief(&stack, "stage3_blocked_question", BRIEF)
                .await
                .is_empty()
        },
    )
    .await;
    let question = cards_for_brief(&stack, "stage3_blocked_question", BRIEF)
        .await
        .remove(0);
    let question_card_id = question["card_id"].as_str().unwrap().to_string();
    // The Hub embeds the ask's context in the card question (agent recommendation + context).
    let question_text = question["question"].as_str().expect("question").to_string();
    assert!(
        question_text.contains("keep_integration_side") && question_text.contains("risk:"),
        "the question enumerates the trade-offs: {question_text}"
    );
    assert!(
        question_text.contains("integration code change")
            && question_text.contains("target code change"),
        "the context names both sides' commits: {question_text}"
    );
    assert!(
        question_text.contains("ours") && question_text.contains("theirs"),
        "the context carries the conflict hunk summary: {question_text}"
    );
    let conflict_card = cards_for_brief(&stack, "stage4_sign_off", BRIEF)
        .await
        .into_iter()
        .find(|card| {
            card["question"]
                .as_str()
                .is_some_and(|q| q.contains("conflict resolution blocked"))
        })
        .expect("the actionable conflict card");
    let conflict_question = conflict_card["question"].as_str().expect("question");
    assert!(
        conflict_question.contains("<REPO_ROOT>/src/lib.rs"),
        "the conflict card lists the conflicted file: {conflict_question}"
    );
    let option_ids: Vec<&str> = conflict_card["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|o| o["option_id"].as_str())
        .collect();
    assert_eq!(
        option_ids,
        vec![
            CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT,
            CARD_OPTION_CONFLICT_RESOLVED_RETRY,
            CARD_OPTION_ACCEPT_AND_TAG,
        ],
        "the three ticket-03 resolution paths, never an unconditional Retry"
    );

    // -- Act 5: the Commander's choice continues — keep_integration_side → re-offer → sign. ---
    let (st, body) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{question_card_id}/resolve"),
            json!({ "chosen_option_id": "keep_integration_side", "note": "keep ours" }),
        )
        .await;
    assert_eq!(st, 200, "the question answer must resolve: {body}");
    let conflict_card_id = conflict_card["card_id"].as_str().unwrap().to_string();
    wait_for(
        "the chosen-side resolution re-offers the bundle",
        STEP_TIMEOUT,
        || async {
            cards_for_brief(&stack, "stage4_sign_off", BRIEF)
                .await
                .iter()
                .any(|card| is_new_reoffer(card, &prior_card_ids))
        },
    )
    .await;
    // The open conflict card is superseded by the fresh sign-off card for the resolved head.
    assert!(
        !cards_for_brief(&stack, "stage4_sign_off", BRIEF)
            .await
            .iter()
            .any(|card| card["card_id"] == conflict_card_id.as_str()),
        "the conflict card leaves the inbox once the chosen side re-offers"
    );
    let resolved_card_id = newest_reoffer_card(&stack, &prior_card_ids).await["card_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, body) = sign_newest_reoffer_card_except(&stack, &prior_card_ids).await;
    assert_eq!(st, 200, "sign the chosen-side head: {body}");
    prior_card_ids.push(resolved_card_id);
    let resolved_head = git_out(stack.repo.root(), &["rev-parse", &integration_branch]);
    wait_for(
        "main fast-forwards to the chosen-side resolution",
        STEP_TIMEOUT,
        || async { stack.repo.head_sha() == resolved_head },
    )
    .await;
    // The single sign-off merged the whole chain into `main`: the whitelist unions and the
    // integration side's winning code change.
    let main_lib = fs::read_to_string(stack.repo.root().join("src/lib.rs")).expect("lib.rs");
    assert_eq!(
        main_lib, "pub fn base() -> u32 { 2 }\n",
        "the integration side won the code conflict"
    );
    let main_glossary =
        fs::read_to_string(stack.repo.root().join("GLOSSARY.md")).expect("glossary on main");
    assert!(
        main_glossary.contains("integration wave 2") && main_glossary.contains("target wave 2"),
        "the merged glossary carries both sides: {main_glossary}"
    );

    llm_task.abort();
}

/// Enqueues `ResolveConflictWithAgent` into the real outbox; `acceptance_cmd` empty means the
/// Worker falls back to its project's configured acceptance commands.
async fn enqueue_conflict_agent(stack: &Stack, acceptance_cmd: &str) {
    let cmds = if acceptance_cmd.is_empty() {
        Vec::new()
    } else {
        vec![acceptance_cmd.to_string()]
    };
    let command = HubCommand::ResolveConflictWithAgent(ResolveConflictWithAgentCommand {
        project_id: stack.project_id.clone(),
        brief_id: BRIEF.to_string(),
        integration_branch: format!("panel/{BRIEF}/integration"),
        target_branch: "main".to_string(),
        global_acceptance_cmds: cmds,
    });
    stack
        .hub
        .db
        .enqueue_outbox_command(
            &format!("cmd-scenario16-agent-{}", rand_suffix()),
            &stack.hub.worker_id,
            Some(&stack.project_id),
            &serde_json::to_string(&command).expect("serialize ResolveConflictWithAgent"),
            1_732_000_000_000,
        )
        .await
        .expect("enqueue conflict agent");
}

/// The red-acceptance act: agent resolves, but the dispatch carries a failing command.
async fn enqueue_red_conflict_agent(stack: &Stack) {
    let command = HubCommand::ResolveConflictWithAgent(ResolveConflictWithAgentCommand {
        project_id: stack.project_id.clone(),
        brief_id: BRIEF.to_string(),
        integration_branch: format!("panel/{BRIEF}/integration"),
        target_branch: "main".to_string(),
        global_acceptance_cmds: vec!["false".to_string()],
    });
    stack
        .hub
        .db
        .enqueue_outbox_command(
            &format!("cmd-scenario16-agent-red-{}", rand_suffix()),
            &stack.hub.worker_id,
            Some(&stack.project_id),
            &serde_json::to_string(&command).expect("serialize red ResolveConflictWithAgent"),
            1_732_000_000_001,
        )
        .await
        .expect("enqueue red conflict agent");
}

/// Signs the newest open `stage4_sign_off` re-offer card (question names the head move) that is
/// not one of `except`, with `accept_and_merge`.
async fn sign_newest_reoffer_card_except(stack: &Stack, except: &[String]) -> (u16, Value) {
    let cards = cards_for_brief(stack, "stage4_sign_off", BRIEF).await;
    let card = cards
        .iter()
        .rev()
        .find(|card| {
            !except
                .iter()
                .any(|id| Some(id.as_str()) == card["card_id"].as_str())
                && card["question"]
                    .as_str()
                    .is_some_and(|q| q.contains("The integration head moved from"))
        })
        .expect("a re-offer card to sign")
        .clone();
    let card_id = card["card_id"].as_str().unwrap().to_string();
    stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{card_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE, "note": "re-sign" }),
        )
        .await
}

/// True when the card is a re-offer (question names the head move) that is not already seen.
fn is_new_reoffer(card: &Value, prior_card_ids: &[String]) -> bool {
    !prior_card_ids
        .iter()
        .any(|id| Some(id.as_str()) == card["card_id"].as_str())
        && card["question"]
            .as_str()
            .is_some_and(|q| q.contains("The integration head moved from"))
}

/// The newest re-offer card not among `prior_card_ids`.
async fn newest_reoffer_card(stack: &Stack, prior_card_ids: &[String]) -> Value {
    cards_for_brief(stack, "stage4_sign_off", BRIEF)
        .await
        .into_iter()
        .rev()
        .find(|card| is_new_reoffer(card, prior_card_ids))
        .expect("a new re-offer card")
}

/// Outbox command ids must be unique; the act counters inside the test keep them distinct.
fn rand_suffix() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos()
}
