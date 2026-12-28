//! End-to-end verification of archived `RequirementBrief` read-only lookback and `409` write
//! protection (`ARB-T4`, spec D1–D2).
//!
//! Full flow against real `panel-hub`, real `solution-mcp`, real `panel-worker`, real Git, and
//! `scripted-pi`:
//! 1. Run a Brief through Stage 2 persistent Grill (with one reply + wrap-up + approve), Stage 3
//!    implement-flow (ledger containing `#01` to exercise `#01` -> `01` normalization), and Stage 4
//!    `Accept & Merge` auto-archive (`ADR-0024`).
//! 2. Verify `GET /api/v1/projects/{project_id}/briefs` excludes the archived Brief by default,
//!    while `?include_archived=true` returns it with `archived_at_ms`.
//! 3. Verify `GET /api/v1/briefs/{brief_id}`, `/rounds`, `/rounds/1`, and `/acceptance-bundle`
//!    all return `200 OK` with complete read-only historical data.
//! 4. Verify write operations (`cancel`, `spec-query`, Grill/gate card resolve, session feedback &
//!    abort) return `409 Conflict` with error code `"brief_archived"`, and do NOT enqueue/dispatch
//!    any Worker command to recreate worktrees.
//! 5. Verify `POST /api/v1/briefs/{brief_id}/archive` keeps its idempotent `"already archived"`
//!    exemption (`409 conflict`).

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use panel_e2e::support::brief_helpers::{build_brief_script, find_card_for};
use panel_e2e::support::fixtures::{mcp_proposal, requirement_brief};
use panel_e2e::support::pi_script::PiScript;
use panel_e2e::support::stack::{wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_REPLY_GRILL,
    CARD_OPTION_WRAP_UP_GRILL,
};
use serde_json::{json, Value};

const BRIEF_ID: &str = "arb-readonly";

fn brief_archived_at_ms(stack: &Stack, brief_id: &str) -> Option<i64> {
    let db_path = stack.repo.temp_dir().join("panel-hub.sqlite3");
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open hub sqlite");
    conn.query_row(
        "SELECT archived_at_ms FROM briefs WHERE brief_id = ?1",
        [brief_id],
        |row| row.get::<_, Option<i64>>(0),
    )
    .expect("query archived_at_ms")
}

/// Count commands mentioning `brief_id` across Hub long-poll responses captured after `skip`.
fn poll_commands_for_brief(stack: &Stack, skip: usize, brief_id: &str) -> Vec<Value> {
    stack
        .hub
        .tap
        .responses_for("/api/v1/worker/poll")
        .into_iter()
        .skip(skip)
        .filter_map(|resp| serde_json::from_str::<Value>(&resp.body).ok())
        .flat_map(|body| {
            body["commands"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .filter(|cmd| cmd.to_string().contains(brief_id))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archived_brief_readonly_lookback_and_409_write_guard_e2e() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let fake_home = stack.repo.temp_dir().join("fake-home");
    let subagents_temp = stack.repo.temp_dir().join("pi-subagents-temp");
    fs::create_dir_all(&fake_home).expect("fake home");
    fs::create_dir_all(&subagents_temp).expect("subagents temp root");

    // Isolate HOME and PI_SUBAGENTS_TEMP_ROOT inside tempdir.
    std::env::set_var("HOME", &fake_home);
    std::env::set_var("PI_SUBAGENTS_TEMP_ROOT", &subagents_temp);

    let worktrees_dir = stack.repo.temp_dir().join("worktrees");
    let project_wt_dir = worktrees_dir.join(&stack.project_id);
    let head = stack.repo.head_sha();

    let mut briefs = BTreeMap::new();
    briefs.insert(
        BRIEF_ID.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_ID,
            &head,
            &format!("{BRIEF_ID}: implement diamond"),
            "verified",
            false,
        ),
    );

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: format!("panel/{BRIEF_ID}/integration"),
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

    // 1. Freeze brief and drive Stage 2 Grill (1 reply -> wrap up -> approve).
    let brief = requirement_brief(&stack.project_id, BRIEF_ID);
    let (st, body) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({ "brief": brief, "head_commit_sha": head }),
        )
        .await;
    assert!((200..300).contains(&st), "create brief: {st} {body}");

    wait_for("first stage2_grill card", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_ID, "stage2_grill")
            .await
            .is_some()
    })
    .await;
    let grill_card_1 = find_card_for(&stack, BRIEF_ID, "stage2_grill")
        .await
        .expect("stage2_grill card 1");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{grill_card_1}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_REPLY_GRILL,
                "note": "Confirm ticket #01 scope and proceed."
            }),
        )
        .await;
    assert!((200..300).contains(&st), "reply grill: {st} {res}");

    wait_for("second stage2_grill card", STEP_TIMEOUT, || async {
        matches!(
            find_card_for(&stack, BRIEF_ID, "stage2_grill").await,
            Some(id) if id != grill_card_1
        )
    })
    .await;
    let grill_card_2 = find_card_for(&stack, BRIEF_ID, "stage2_grill")
        .await
        .expect("stage2_grill card 2");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{grill_card_2}/resolve"),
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
    let gate_card_id = find_card_for(&stack, BRIEF_ID, "stage2_spec_gate")
        .await
        .expect("stage2_spec_gate card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate_card_id}/resolve"),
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

    // 2. Wait for Stage 4 sign-off card (meaning Stage 3 ledger & Stage 4 bundle are persisted).
    wait_for("stage4_sign_off card", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_ID, "stage4_sign_off")
            .await
            .is_some()
    })
    .await;

    let int_wt = project_wt_dir.join(format!("{BRIEF_ID}-integration"));
    assert!(int_wt.exists(), "integration worktree should exist before merge");

    // 3. Auto-archive via Stage 4 Accept & Merge.
    let stage4_card_id = find_card_for(&stack, BRIEF_ID, "stage4_sign_off")
        .await
        .expect("stage4_sign_off card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{stage4_card_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!((200..300).contains(&st), "accept_and_merge: {st} {res}");

    wait_for(
        "brief auto-archived and worktree reclaimed",
        STEP_TIMEOUT,
        || async { brief_archived_at_ms(&stack, BRIEF_ID).is_some() && !int_wt.exists() },
    )
    .await;

    let archived_at_ms = brief_archived_at_ms(&stack, BRIEF_ID).expect("archived_at_ms");

    // Snapshot poll response count AFTER archive/cleanup settles so we verify zero new commands.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let poll_count_after_archive = stack
        .hub
        .tap
        .responses_for("/api/v1/worker/poll")
        .len();

    // 4. Default project briefs list excludes archived; `?include_archived=true` returns it.
    let (st, active_list) = stack
        .commander
        .get(&format!("/api/v1/projects/{}/briefs", stack.project_id))
        .await;
    assert_eq!(st, 200, "default brief list: {active_list}");
    assert!(
        active_list
            .as_array()
            .expect("array")
            .iter()
            .all(|b| b["brief_id"] != BRIEF_ID),
        "default brief list must exclude archived brief: {active_list}"
    );

    let (st, all_list) = stack
        .commander
        .get(&format!(
            "/api/v1/projects/{}/briefs?include_archived=true",
            stack.project_id
        ))
        .await;
    assert_eq!(st, 200, "include_archived brief list: {all_list}");
    let archived_entry = all_list
        .as_array()
        .expect("array")
        .iter()
        .find(|b| b["brief_id"] == BRIEF_ID)
        .unwrap_or_else(|| panic!("expected {BRIEF_ID} in include_archived list: {all_list}"));
    assert_eq!(archived_entry["archived_at_ms"], json!(archived_at_ms));
    assert_eq!(archived_entry["accepted_mode"], json!("local_merge"));

    // 5. Read-only detail, rounds, round detail, and acceptance-bundle all return 200 OK.
    let (st, detail) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}"))
        .await;
    assert_eq!(st, 200, "archived brief detail: {detail}");
    assert_eq!(detail["brief"]["brief_id"], BRIEF_ID);
    assert_eq!(detail["brief"]["archived_at_ms"], json!(archived_at_ms));
    assert_eq!(detail["brief"]["accepted_mode"], json!("local_merge"));
    assert!(
        detail["round"].is_object(),
        "archived brief must preserve Stage 2 round data: {detail}"
    );
    assert_eq!(
        detail["implement_flow_ledger"]["brief_id"], BRIEF_ID,
        "archived brief must preserve implement_flow_ledger: {detail}"
    );
    let ticket_01 = detail["tickets"]
        .as_array()
        .expect("tickets array")
        .iter()
        .find(|t| t["ticket_id"] == "01")
        .unwrap_or_else(|| panic!("expected normalized ticket 01 in detail: {detail}"));
    assert_eq!(ticket_01["status"], "succeeded", "ticket 01: {ticket_01}");

    let (st, rounds) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}/rounds"))
        .await;
    assert_eq!(st, 200, "archived rounds: {rounds}");
    let rounds_arr = rounds["rounds"].as_array().expect("rounds array");
    assert!(!rounds_arr.is_empty(), "expected non-empty rounds: {rounds}");
    assert!(
        rounds_arr[0]["grill_rounds"].as_u64().unwrap_or(0) >= 3,
        "expected persisted Grill rounds (initial + reply + wrap-up) in round 1: {rounds}"
    );
    assert_eq!(rounds_arr[0]["decision"], "approve_and_freeze");
    assert_eq!(rounds_arr[0]["outcome"], "frozen");

    let (st, round_one) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}/rounds/1"))
        .await;
    assert_eq!(st, 200, "archived round 1: {round_one}");
    assert_eq!(round_one["round"], 1);

    let (st, bundle) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}/acceptance-bundle"))
        .await;
    assert_eq!(st, 200, "archived acceptance bundle: {bundle}");
    assert_eq!(bundle["brief_id"], BRIEF_ID);
    assert!(
        bundle["bundle"].is_object(),
        "expected persisted Stage 4 acceptance bundle: {bundle}"
    );

    // 6. Write operations against the archived Brief return 409 brief_archived.
    let write_checks = vec![
        (
            format!("/api/v1/briefs/{BRIEF_ID}/cancel"),
            json!({}),
        ),
        (
            format!("/api/v1/briefs/{BRIEF_ID}/spec-query"),
            json!({ "question": "Must be rejected on archived brief" }),
        ),
        (
            format!("/api/v1/attention-inbox/{grill_card_2}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_REPLY_GRILL, "note": "late reply" }),
        ),
        (
            format!("/api/v1/attention-inbox/{gate_card_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE }),
        ),
        (
            format!("/api/v1/sessions/implement-flow-{BRIEF_ID}/feedback"),
            json!({ "message": "should be blocked" }),
        ),
        (
            format!("/api/v1/sessions/implement-flow-{BRIEF_ID}/abort"),
            json!({ "reason": "should be blocked" }),
        ),
    ];
    for (path, payload) in write_checks {
        let (st, body) = stack.commander.post(&path, payload).await;
        assert_eq!(st, 409, "POST {path} must return 409 Conflict: {body}");
        assert_eq!(
            body["error"], "brief_archived",
            "POST {path} must return error=brief_archived: {body}"
        );
    }

    // Archive endpoint itself remains idempotent ("already archived").
    let (st, body) = stack
        .commander
        .post(&format!("/api/v1/briefs/{BRIEF_ID}/archive"), json!({}))
        .await;
    assert_eq!(st, 409, "re-archive must return 409: {body}");
    assert_eq!(body["error"], "conflict", "re-archive error: {body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("already archived"),
        "re-archive message should mention already archived: {body}"
    );

    // 7. No Worker command targeting the archived brief was dispatched and no worktree recreated.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let late_cmds = poll_commands_for_brief(&stack, poll_count_after_archive, BRIEF_ID);
    assert!(
        late_cmds.is_empty(),
        "rejected writes on archived brief must NOT dispatch any Worker commands: {late_cmds:?}"
    );
    assert!(
        !int_wt.exists(),
        "integration worktree must remain deleted after rejected writes"
    );
}
