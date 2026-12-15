//! Scenario 8 — in-place blocking `ask_human_decision` (`DecisionInbox`) and live mid-turn
//! `InjectFeedback` on `implement_flow_orchestrator` (ADR-0014).
//!
//! Proven here over the real Hub, real Worker (`Daemon::run`), real L1 `pi-panel-bridge`, and
//! `scripted-pi`:
//!
//! 1. An `implement_flow_orchestrator` Stage 3 session calls L1 `ask_human_decision`, holding
//!    `POST /ipc/v1/human/ask` open in place in `DecisionInbox` while the Commander decides on the
//!    `stage3_blocked_question` card.
//! 2. Resolving the card wakes the held `/ipc/v1/human/ask` request in place with the Commander's
//!    `AttentionResolution` without restarting the managed session.
//! 3. `POST /api/v1/sessions/{session_id}/feedback` delivers `HubCommand::InjectFeedback` to that
//!    same live session on stdin as `streamingBehavior: "steer"`, and the session completes and
//!    lands cleanly.

use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, mcp_proposal, requirement_brief, sanitized_repo_facts, worker_proposal,
};
use panel_e2e::support::pi_script::{
    read_records, AskHumanDecisionScript, CompareScript, ExploreScript, ImplementFlowScript,
    ImplementFlowTicketScript, PiScript, SessionStart, SteerRecord, SubmissionRecord,
};
use panel_e2e::support::stack::{
    open_cards_of_kind, wait_and_finish_grill, wait_for, Stack, STEP_TIMEOUT,
};
use panel_protocol::{
    TicketDAGDraft, TicketDraftItem, CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_APPROVE_AND_FREEZE,
};
use serde_json::json;

const BRIEF_ID: &str = "b8";

fn single_ticket_report(project_id: &str, head: &str) -> serde_json::Value {
    let mut report = comparison_report(project_id, BRIEF_ID, head);
    report.execution_plan = TicketDAGDraft {
        brief_id: BRIEF_ID.to_string(),
        tickets: vec![TicketDraftItem {
            ticket_id: "T1".to_string(),
            title: "Alpha module update with human decision and steer".to_string(),
            objective: "Update crates/alpha/src/lib.rs after ask_human_decision and steer."
                .to_string(),
            depends_on: Vec::new(),
            owned_paths: vec!["crates/alpha/src/**".to_string()],
            shared_readonly_paths: vec!["scripts/check.sh".to_string()],
            acceptance_criteria: vec!["alpha_steered exists in crates/alpha/src/lib.rs".to_string()],
            verify_cmds: vec![
                "bash scripts/check.sh crates/alpha/src/lib.rs alpha_steered".to_string(),
            ],
        }],
    };
    serde_json::to_value(report).expect("report serialises")
}

#[ignore = "Suspended by ADR-0020: tests retired Stage2ReadOnlyWorktree / McpSolving / submit_stage2_* flow; see scenario13"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_ask_wakes_in_place_and_feedback_steers_live_session() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let head = stack.repo.head_sha();

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: format!("panel/{BRIEF_ID}/integration"),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(BRIEF_ID, &head))
                .expect("facts serialise"),
            worker_proposal: serde_json::to_value(worker_proposal()).expect("proposal serialises"),
            poison: None,
            domain_doc_draft: None,
            hold_until: None,
        },
        compare: CompareScript {
            report: single_ticket_report(&stack.project_id, &head),
            poison: None,
        },
        implement_flow: ImplementFlowScript {
            writes: vec![(
                "crates/alpha/src/lib.rs".to_string(),
                "pub fn alpha_base() -> u32 {\n    0\n}\n\npub fn alpha_steered() -> u32 {\n    42\n}\n"
                    .to_string(),
            )],
            commit_message: "feat(alpha): add alpha_steered".to_string(),
            ledger_tickets: vec![ImplementFlowTicketScript {
                ticket_id: "T1".to_string(),
                status: "done".to_string(),
                review_status: "passed".to_string(),
                notes: "steered".to_string(),
            }],
            ask_human_decision: Some(AskHumanDecisionScript {
                question: "Which alpha return value should we ship?".to_string(),
                options: vec!["Use 42".to_string(), "Use 7".to_string()],
                recommended_option: "Use 42".to_string(),
                context: "In-place ask_human_decision verification".to_string(),
            }),
            await_steer_feedback: true,
            ..ImplementFlowScript::default()
        },
        ..PiScript::default()
    });

    stack.start_worker().await;

    // Wait for baseline scan.
    wait_for("baseline scan", STEP_TIMEOUT, || async {
        let (_, detail) = stack
            .commander
            .get(&format!("/api/v1/projects/{}", stack.project_id))
            .await;
        detail["project"]["baseline_commit_sha"].as_str() == Some(head.as_str())
    })
    .await;

    // Freeze brief and approve spec gate.
    let brief = requirement_brief(&stack.project_id, BRIEF_ID);
    let (status, created) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({ "brief": brief, "head_commit_sha": head }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "freeze brief: {status} {created}"
    );

    wait_and_finish_grill(&stack).await;

    wait_for("stage2_spec_gate card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage2_spec_gate")
            .await
            .is_empty()
    })
    .await;
    let gate_card = open_cards_of_kind(&stack, "stage2_spec_gate")
        .await
        .into_iter()
        .next()
        .expect("spec gate card");
    let (status, resolved) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate_card}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                "open_question_answers": [
                    { "question_id": "q-delta-module", "answer": "yes" }
                ],
                "note": "approve for human ask and steer test"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "approve spec gate: {status} {resolved}"
    );

    // 1. Wait for the held ask_human_decision card (`stage3_blocked_question`).
    wait_for("stage3_blocked_question card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage3_blocked_question")
            .await
            .is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let stage3_sessions: Vec<SessionStart> =
        read_records::<SessionStart>(&stack.agent_state(), "sessions")
            .into_iter()
            .filter(|s| s.profile == "implement_flow_orchestrator")
            .collect();
    assert_eq!(
        stage3_sessions.len(),
        1,
        "exactly one Stage 3 session should be active while ask_human_decision is held"
    );
    let session_id = stage3_sessions[0].session_id.clone();

    let ask_card = open_cards_of_kind(&stack, "stage3_blocked_question")
        .await
        .into_iter()
        .next()
        .expect("stage3_blocked_question card");
    let (status, resolved) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{ask_card}/resolve"),
            json!({
                "chosen_option_id": "Use 42",
                "note": "ship 42"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "resolve stage3_blocked_question: {status} {resolved}"
    );

    // Wait for the held /ipc/v1/human/ask call to wake in place and record its resolution.
    wait_for(
        "ask_human_decision submission record",
        STEP_TIMEOUT,
        || async {
            read_records::<SubmissionRecord>(&stack.agent_state(), "submissions")
                .iter()
                .any(|r| r.endpoint == "/ipc/v1/human/ask")
        },
    )
    .await;
    let ask_records: Vec<SubmissionRecord> =
        read_records::<SubmissionRecord>(&stack.agent_state(), "submissions")
            .into_iter()
            .filter(|r| r.endpoint == "/ipc/v1/human/ask")
            .collect();
    assert_eq!(ask_records.len(), 1);
    assert!(
        !ask_records[0].is_error && ask_records[0].status == 200,
        "ask_human_decision must wake with 200 resolution: {:?}",
        ask_records[0]
    );

    // 2. Steer the same live session via POST /api/v1/sessions/{session_id}/feedback.
    let steer_msg = "steer: keep alpha clean";
    let (status, fb_reply) = stack
        .commander
        .post(
            &format!("/api/v1/sessions/{session_id}/feedback"),
            json!({ "message": steer_msg }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "inject feedback must succeed: {status} {fb_reply}"
    );

    wait_for("steer record", STEP_TIMEOUT, || async {
        !read_records::<SteerRecord>(&stack.agent_state(), "steers").is_empty()
    })
    .await;
    let steers: Vec<SteerRecord> = read_records(&stack.agent_state(), "steers");
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0].session_id, session_id);
    assert_eq!(steers[0].streaming_behavior, "steer");
    assert_eq!(steers[0].message, steer_msg);

    // 3. Verify ImplementFlow completes without restarting the session, and Stage 4 closes.
    wait_for("stage4_sign_off open", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage4_sign_off")
            .await
            .is_empty()
    })
    .await;

    let all_stage3: Vec<SessionStart> =
        read_records::<SessionStart>(&stack.agent_state(), "sessions")
            .into_iter()
            .filter(|s| s.profile == "implement_flow_orchestrator")
            .collect();
    assert_eq!(
        all_stage3.len(),
        1,
        "session must never be restarted after ask_human_decision wake-up or steer"
    );

    let sign_off_card = open_cards_of_kind(&stack, "stage4_sign_off")
        .await
        .into_iter()
        .next()
        .expect("stage4_sign_off");
    let (status, signed) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{sign_off_card}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!((200..300).contains(&status), "sign off: {status} {signed}");
}
