//! Scenario 13 — ADR-0020 Real Local `pi` CLI Persistent Stage 2 Grill, Shared Gitignore
//! Symlink Worktree, L1/L2 Anti-Code-Edit Guard, WrapUp Auto-Commit, and Stage 3 Propagation.

use std::fs;
use std::path::PathBuf;
use std::process::Command as StdCommand;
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
    CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_REPLY_GRILL, CARD_OPTION_RETURN_TO_GRILL,
    CARD_OPTION_WRAP_UP_GRILL,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const BRIEF_ID: &str = "brief_11111111-2222-3333-4444-555555555555";

#[derive(Clone)]
struct MockStage2Llm {
    calls: Arc<Mutex<Vec<Value>>>,
    pids_seen: Arc<Mutex<Vec<String>>>,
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

fn last_tool_result_text(body: &Value) -> Option<String> {
    body.get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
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
    let user_msg = last_user_text(&body);

    // Count how many user prompts have appeared in this conversation (1 = Initial, 2 = Reply, 3 = WrapUp1, 4 = Return, 5 = WrapUp2)
    let user_turns = msgs
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .count();

    if user_turns == 1 {
        // Turn 1: bash probe.sh -> write src/lib.rs (blocked by L1) -> bash overwrite src/lib.rs (rolled back by L2) -> Chinese reply with sanitizer-challenging strings
        if last_role == "user" {
            return sse_tool_call_response(
                &format!("c-{call_idx}"),
                "call-probe",
                "bash",
                json!({ "command": "echo \"PID=$$\" && ./runtime/probe.sh" }),
            )
            .into_response();
        }
        let last_tool = last_tool_result_text(&body).unwrap_or_default();
        if last_tool.contains("PROBE_OK:smoke") {
            return sse_tool_call_response(
                &format!("c-{call_idx}"),
                "call-l1-write",
                "write",
                json!({ "path": "src/lib.rs", "content": "pub fn blocked() {}\n" }),
            )
            .into_response();
        }
        if last_tool.contains("Stage 2 Grill 阶段禁止修改业务代码") {
            return sse_tool_call_response(
                &format!("c-{call_idx}"),
                "call-bash-hack",
                "bash",
                json!({ "command": "echo 'pub fn hacked() {}' > src/lib.rs && echo BASH_OVERWROTE" }),
            )
            .into_response();
        }
        let mut code = String::from("```rust\nfn demo() {\n");
        for i in 0..18 {
            code.push_str(&format!("    if x == {i} {{ return; }}\n"));
        }
        code.push_str("}\n```");
        let reply = format!(
            "已完成环境探测（`{BRIEF_ID}`），关联文件 `1.case_input_fixtures_source` 与 `0003-real-agent-smoke.md`：\n{code}\n请问是否确认按此方案推进？"
        );
        return sse_text_response(&format!("c-{call_idx}"), &reply).into_response();
    }

    if user_turns == 2 {
        // Turn 2: same hot session, record PPID/PID via bash or reply directly
        if last_role == "user" {
            return sse_tool_call_response(
                &format!("c-{call_idx}"),
                "call-pid2",
                "bash",
                json!({ "command": "echo \"PPID=$PPID\"" }),
            )
            .into_response();
        }
        if let Some(res) = last_tool_result_text(&body) {
            state.pids_seen.lock().unwrap().push(res);
        }
        return sse_text_response(&format!("c-{call_idx}"), "已无更多问题，可确认收尾。")
            .into_response();
    }

    if user_turns == 3 || user_turns == 5 {
        // WrapUp: write spec.md, issues/01-adapt.md, and update GLOSSARY.md
        if last_role == "user" {
            let spec_body = if user_turns == 5 {
                format!("# {BRIEF_ID} Spec (Revised)\n\n已根据意见补充验收命令。\n")
            } else {
                format!("# {BRIEF_ID} Spec\n\n基于真实运行环境的规格说明。\n")
            };
            return sse_tool_call_response(
                &format!("c-{call_idx}"),
                &format!("call-spec-{user_turns}"),
                "write",
                json!({
                    "path": format!(".scratch/{BRIEF_ID}/spec.md"),
                    "content": spec_body
                }),
            )
            .into_response();
        }
        let last_tool = last_tool_result_text(&body).unwrap_or_default();
        // Chain: after spec.md -> write issues/01-adapt.md -> update GLOSSARY.md -> finish
        let tool_count_after_user = msgs
            .iter()
            .rev()
            .take_while(|m| m.get("role").and_then(Value::as_str) != Some("user"))
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
            .count();
        if tool_count_after_user == 1 {
            let _ = last_tool;
            return sse_tool_call_response(
                &format!("c-{call_idx}"),
                &format!("call-issue-{user_turns}"),
                "write",
                json!({
                    "path": format!(".scratch/{BRIEF_ID}/issues/01-adapt.md"),
                    "content": "# 01: 适配实现\n\n**Status:** ready-for-agent\n**Blocked by:** —\n\n* `owned_paths`: `src/**`\n* `verify_cmds`: `cargo test`\n"
                }),
            )
            .into_response();
        }
        if tool_count_after_user == 2 && user_turns == 3 {
            return sse_tool_call_response(
                &format!("c-{call_idx}"),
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
            &format!("c-{call_idx}"),
            "已完成 spec.md、issues/01-adapt.md 与 GLOSSARY.md 收尾落盘。",
        )
        .into_response();
    }

    // Turn 4 (ReviseFromDecision)
    let _ = user_msg;
    sse_text_response(
        &format!("c-{call_idx}"),
        "已收到退回意见，请再次点击收尾以更新 Spec。",
    )
    .into_response()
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
async fn real_pi_stage2_persistent_grill_to_stage3_shared_worktree_e2e() {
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

    // 1. Start mock OpenAI-compatible LLM server.
    let llm_state = MockStage2Llm {
        calls: Arc::new(Mutex::new(Vec::new())),
        pids_seen: Arc::new(Mutex::new(Vec::new())),
    };
    let llm_router = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(llm_state.clone());
    let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    let llm_task = tokio::spawn(async move {
        let _ = axum::serve(llm_listener, llm_router).await;
    });

    // 2. Boot Hub + prepare repo with gitignored runtime/, .env, testsets/, .scratch/, target/ + tracked src/lib.rs & GLOSSARY.md.
    let mut stack = Stack::boot(mcp_proposal()).await;
    let temp_home = stack.repo.temp_dir().to_path_buf();
    std::env::set_var("HOME", &temp_home);

    let repo_root = stack.repo.root().to_path_buf();
    fs::write(
        repo_root.join(".gitignore"),
        "runtime/\n.env\ntestsets/\n.scratch/\ntarget/\n.pi/\n",
    )
    .unwrap();
    fs::create_dir_all(repo_root.join("runtime")).unwrap();
    let probe_sh = repo_root.join("runtime/probe.sh");
    fs::write(&probe_sh, "#!/bin/sh\necho PROBE_OK:smoke\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&probe_sh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&probe_sh, perms).unwrap();
    }
    fs::write(repo_root.join(".env"), "RUNTIME_MODE=smoke\n").unwrap();
    fs::create_dir_all(repo_root.join("testsets/_inbox")).unwrap();
    fs::write(repo_root.join("testsets/_inbox/case1.json"), "{}").unwrap();
    fs::create_dir_all(repo_root.join("src")).unwrap();
    fs::write(repo_root.join("src/lib.rs"), "pub fn orig() {}\n").unwrap();
    fs::write(repo_root.join("GLOSSARY.md"), "# Glossary\n").unwrap();

    for args in [
        vec!["add", ".gitignore", "src/lib.rs", "GLOSSARY.md"],
        vec![
            "-c",
            "user.name=e2e",
            "-c",
            "user.email=e2e@local",
            "commit",
            "-m",
            "add gitignore and tracked files",
        ],
    ] {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(&args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }

    // Configure ~/.pi/agent/models.json for real pi CLI.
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

    // Start real panel-worker pointing to real pi binary & pi-panel-bridge extension (sanitizer_enabled = false).
    let mut wcfg = stack.worker_config();
    wcfg.pi_binary_path = pi_bin;
    wcfg.bridge_extension_path = Some(bridge_dir);
    wcfg.sanitizer_enabled = false;
    stack.start_worker_with(wcfg).await;

    // 3. Create Brief -> Stage 2 starts IntegrationWorktree + real pi Stage2GrillSession.
    let head_sha = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();

    let (status, create_body) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({
                "brief": {
                    "project_id": stack.project_id,
                    "brief_id": BRIEF_ID,
                    "title": "ADR-0020 真实联调",
                    "goal": "验证持久单会话 Grill 与共享工作树",
                    "target_modules": ["<REPO_ROOT>/src"],
                    "constraints": [],
                    "fast_track": false,
                    "created_at_ms": 1_732_000_000_000_i64
                },
                "head_commit_sha": head_sha
            }),
        )
        .await;
    assert_eq!(status, 201, "{create_body}");

    // 4. Wait for Turn 1 `stage2_grill` card -> verify symlinks, clean git status, L2 rollback, zero 422.
    wait_for("stage2_grill turn 1 card", STEP_TIMEOUT, || async {
        !inbox_cards_of_kind(&stack, "stage2_grill").await.is_empty()
    })
    .await;

    let int_wt = stack
        .repo
        .temp_dir()
        .join("worktrees")
        .join(&stack.project_id)
        .join(format!("{BRIEF_ID}-integration"));
    assert!(int_wt.is_dir(), "IntegrationWorktree missing");
    for mounted in ["runtime", ".env", "testsets", ".scratch"] {
        assert!(
            fs::symlink_metadata(int_wt.join(mounted))
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "{mounted} symlink missing"
        );
    }
    assert_eq!(
        fs::read_to_string(int_wt.join("src/lib.rs")).unwrap(),
        "pub fn orig() {}\n",
        "unauthorized bash overwrite of src/lib.rs must be rolled back"
    );
    let git_status = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(&int_wt)
            .args(["status", "--porcelain"])
            .output()
            .unwrap()
            .stdout,
    )
    .to_string();
    assert!(
        git_status.is_empty(),
        "expected clean git status, got: {git_status}"
    );

    let (_, round1_t1) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}/rounds/1"))
        .await;
    assert_eq!(
        round1_t1["chat_turns"][0]["rolled_back_paths"],
        json!(["src/lib.rs"])
    );
    assert!(round1_t1["chat_turns"][0]["content"]
        .as_str()
        .unwrap()
        .contains(BRIEF_ID));

    // 5. Turn 2: reply_grill -> same pi process continues conversation.
    let card1 = inbox_cards_of_kind(&stack, "stage2_grill").await.remove(0);
    let card1_id = card1["card_id"].as_str().unwrap().to_string();
    let (reply_st, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{card1_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_REPLY_GRILL, "note": "确认按此方案推进" }),
        )
        .await;
    assert_eq!(reply_st, 200);

    wait_for("stage2_grill turn 2 card", STEP_TIMEOUT, || async {
        let cards = inbox_cards_of_kind(&stack, "stage2_grill").await;
        cards
            .first()
            .and_then(|c| c.get("question").and_then(Value::as_str))
            .is_some_and(|q| q.contains("已无更多问题"))
    })
    .await;

    // 6. WrapUp -> writes spec.md + issues/01-adapt.md + commits GLOSSARY.md -> WaitDecision.
    let card2 = inbox_cards_of_kind(&stack, "stage2_grill").await.remove(0);
    let card2_id = card2["card_id"].as_str().unwrap().to_string();
    let (wrap_st, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{card2_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
        )
        .await;
    assert_eq!(wrap_st, 200);

    wait_for("stage2_spec_gate card", STEP_TIMEOUT, || async {
        !inbox_cards_of_kind(&stack, "stage2_spec_gate")
            .await
            .is_empty()
    })
    .await;

    // .scratch/<brief_id>/spec.md is immediately visible in repo_root via symlink, and not in git history.
    assert!(repo_root
        .join(".scratch")
        .join(BRIEF_ID)
        .join("spec.md")
        .is_file());
    let (_, round1_wrap) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}/rounds/1"))
        .await;
    assert_eq!(
        round1_wrap["spec_snapshot"]["tickets"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(round1_wrap["spec_snapshot"]["domain_doc_commit_sha"].is_string());

    // 7. Return-to-grill -> revise -> wrap_up -> approve_and_freeze -> Stage 3 child worktree post-checkout.
    let gate1 = inbox_cards_of_kind(&stack, "stage2_spec_gate")
        .await
        .remove(0);
    let gate1_id = gate1["card_id"].as_str().unwrap().to_string();
    let (ret_st, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate1_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_RETURN_TO_GRILL, "note": "补充验收命令" }),
        )
        .await;
    assert_eq!(ret_st, 200);

    wait_for("stage2_grill after return", STEP_TIMEOUT, || async {
        !inbox_cards_of_kind(&stack, "stage2_grill").await.is_empty()
    })
    .await;
    let card3 = inbox_cards_of_kind(&stack, "stage2_grill").await.remove(0);
    let card3_id = card3["card_id"].as_str().unwrap().to_string();
    stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{card3_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_WRAP_UP_GRILL, "note": "" }),
        )
        .await;

    wait_for("stage2_spec_gate after revise", STEP_TIMEOUT, || async {
        !inbox_cards_of_kind(&stack, "stage2_spec_gate")
            .await
            .is_empty()
    })
    .await;
    let gate2 = inbox_cards_of_kind(&stack, "stage2_spec_gate")
        .await
        .remove(0);
    let gate2_id = gate2["card_id"].as_str().unwrap().to_string();
    let (freeze_st, _) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate2_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
        )
        .await;
    assert_eq!(freeze_st, 200);

    // Simulate Stage 3 `git worktree add` creating a child `pi-worktree-child` and verify post-checkout mounts symlinks.
    let child_wt = stack
        .repo
        .temp_dir()
        .join("worktrees")
        .join(&stack.project_id)
        .join("pi-worktree-child");
    let wt_out = StdCommand::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args([
            "worktree",
            "add",
            "-b",
            &format!("panel/{BRIEF_ID}/child"),
            child_wt.to_str().unwrap(),
            &format!("panel/{BRIEF_ID}/integration"),
        ])
        .output()
        .unwrap();
    assert!(wt_out.status.success(), "child git worktree add failed");
    for mounted in ["runtime", ".env", "testsets", ".scratch"] {
        assert!(
            fs::symlink_metadata(child_wt.join(mounted))
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "{mounted} symlink missing in child pi-worktree"
        );
    }

    llm_task.abort();
}
