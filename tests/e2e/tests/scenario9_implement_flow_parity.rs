//! Scenario 9 — complete `implement-flow-parity` & `/grill-with-docs` closed loop.
//!
//! Proven end-to-end against real `panel-hub`, real `solution-mcp`, real `panel-worker`, real L1
//! `pi-panel-bridge`, real Git, and `scripted-pi`:
//!
//! 1. Stage 1 `RequirementBrief` (`fast_track: false`).
//! 2. Stage 2 multi-round `/grill-with-docs` (`continue_grill` -> `finish_grill`), `OpenQuestion`
//!    with `recommended` + `allow_custom_answer: true` + custom answer, and `DomainDocDraft`
//!    materialized locally to `GLOSSARY.md`, `docs/adr/0016-parity-test.md`, and
//!    `.scratch/<brief_id>/{spec.md,issues/*.md}`.
//! 3. Stateless `SpecQuery` (`POST /api/v1/briefs/{brief_id}/spec-query` -> `RunSpecQuery` ->
//!    `SpecQueryAnswered` persisted on the brief).
//! 4. `Approve & Freeze Spec` with `PreFlightDirtyTree` pause & resolve
//!    (`stash_unrelated_and_commit_docs`) + pre-worktree Git commit of `GLOSSARY.md` and
//!    `docs/adr/0016-parity-test.md` onto `panel/<brief_id>/integration`.
//! 5. Stage 3 `ImplementFlow` session: L1 `ask_human_decision` + silent `ledger.md` pause-fallback
//!    Cold Resume + `ImplementFlowLedgerUpdated` projection.
//! 6. Stage 4 `Reject & Rework` (`CARD_OPTION_STAGE4_REJECT_AND_REWORK` -> `ReworkStage4`) ->
//!    updated `AcceptanceBundleReady` & `LocalMerge` onto `main`.

use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, mcp_proposal, requirement_brief, sanitized_repo_facts, worker_proposal,
    DIAMOND_TICKETS,
};
use panel_e2e::support::pi_script::{
    read_records, AskHumanDecisionScript, CompareScript, ExploreScript, ImplementFlowScript,
    ImplementFlowTicketScript, PiScript, PromptRecord,
};
use panel_e2e::support::stack::{open_cards_of_kind, wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    AdrDraft, DomainDocDraft, GlossaryEntryDraft, CARD_OPTION_ACCEPT_AND_MERGE,
    CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_CONTINUE_GRILL, CARD_OPTION_FINISH_GRILL,
    CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS, CARD_OPTION_STAGE4_REJECT_AND_REWORK,
};
use serde_json::json;

const BRIEF_ID: &str = "b9";
const ADR_FILENAME: &str = "0016-parity-test.md";

fn integration_branch() -> String {
    format!("panel/{BRIEF_ID}/integration")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn implement_flow_parity_full_happy_and_recovery_path() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let head = stack.repo.head_sha();

    let mut report = comparison_report(&stack.project_id, BRIEF_ID, &head);
    report.open_questions[0].recommended = Some("yes, add crates/delta".to_string());
    report.open_questions[0].allow_custom_answer = true;
    report.domain_doc_draft = Some(DomainDocDraft {
        glossary_updates: vec![GlossaryEntryDraft {
            term: "Implement Flow Parity".to_string(),
            definition: "Session-mode Stage 3 orchestration with pre-committed domain docs."
                .to_string(),
            section: Some("Stage 3".to_string()),
        }],
        adr_drafts: vec![AdrDraft {
            filename: ADR_FILENAME.to_string(),
            title: "ADR 0016 — Implement Flow Parity E2E".to_string(),
            status: "accepted".to_string(),
            context: "Stage 3 worktrees require committed domain docs.".to_string(),
            decision: "Commit GLOSSARY.md and docs/adr/ during Stage 2->3 pre-flight.".to_string(),
            consequences: vec!["All coder worktrees inherit domain docs.".to_string()],
        }],
    });

    let initial_writes: Vec<(String, String)> = DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, file, marker)| {
            (
                file.to_string(),
                format!(
                    "// {ticket_id}: implemented by implement-flow\n\
                     pub fn {marker}() -> u32 {{\n    1\n}}\n"
                ),
            )
        })
        .collect();
    let rework_writes = vec![(
        "crates/delta/src/lib.rs".to_string(),
        "// T4: reworked after Stage 4 feedback\n\
         pub fn delta_feature() -> u32 {\n    1\n}\n\
         pub fn parity_rework_marker() -> u32 {\n    99\n}\n"
            .to_string(),
    )];
    let ledger_tickets: Vec<ImplementFlowTicketScript> = DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, _, _)| ImplementFlowTicketScript {
            ticket_id: ticket_id.to_string(),
            status: "done".to_string(),
            review_status: "passed".to_string(),
            notes: "verified".to_string(),
        })
        .collect();

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: integration_branch(),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(BRIEF_ID, &head))
                .expect("facts serialise"),
            worker_proposal: serde_json::to_value(worker_proposal()).expect("proposal serialises"),
            poison: None,
            hold_until: None,
        },
        compare: CompareScript {
            report: serde_json::to_value(&report).expect("report serialises"),
            poison: None,
        },
        spec_query: panel_e2e::support::pi_script::SpecQueryScript {
            answer: format!(
                "Summary: `.scratch/{BRIEF_ID}/spec.md` plans 4 tickets; see `<REPO_ROOT>/GLOSSARY.md` \
                 and `<REPO_ROOT>/docs/adr/{ADR_FILENAME}`."
            ),
        },
        implement_flow: ImplementFlowScript {
            writes: initial_writes,
            commit_message: "feat(parity): initial implement-flow landing".to_string(),
            ledger_tickets,
            events_lines: vec![
                json!({ "type": "ticket_started", "ticket_id": "T1" }),
                json!({ "type": "ticket_done", "ticket_id": "T1" }),
            ],
            ask_human_decision: Some(AskHumanDecisionScript {
                question: "Should parity use strict pre-flight?".to_string(),
                options: vec!["Yes, strict".to_string(), "Skip".to_string()],
                recommended_option: "Yes, strict".to_string(),
                context: "L1 ask_human_decision during implement-flow".to_string(),
            }),
            silent_pause_notes: Some(
                "Silent pause: waiting for Commander confirmation in notes.md".to_string(),
            ),
            rework_writes,
            rework_commit_message: "fix(delta): add parity_rework_marker".to_string(),
            ..ImplementFlowScript::default()
        },
        ..PiScript::default()
    });

    stack.start_worker().await;
    wait_for("baseline scan", STEP_TIMEOUT, || async {
        let (_, detail) = stack
            .commander
            .get(&format!("/api/v1/projects/{}", stack.project_id))
            .await;
        detail["project"]["baseline_commit_sha"].as_str() == Some(head.as_str())
    })
    .await;

    // -- Step 1: Stage 1 RequirementBrief -----------------------------------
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
        "create brief: {status} {created}"
    );

    // -- Step 2: Stage 2 multi-round /grill-with-docs -----------------------
    wait_for("first stage2_grill card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage2_grill").await.is_empty()
    })
    .await;
    let grill_1 = open_cards_of_kind(&stack, "stage2_grill")
        .await
        .into_iter()
        .next()
        .expect("first grill card");
    let (status, cont) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{grill_1}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_CONTINUE_GRILL,
                "note": "Please include ADR-0016 and glossary updates in the next round."
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "continue_grill: {status} {cont}"
    );

    wait_for("second stage2_grill card", STEP_TIMEOUT, || async {
        let cards = open_cards_of_kind(&stack, "stage2_grill").await;
        cards.iter().any(|id| id != &grill_1)
    })
    .await;
    let grill_2 = open_cards_of_kind(&stack, "stage2_grill")
        .await
        .into_iter()
        .find(|id| id != &grill_1)
        .expect("second grill card");
    let (status, fin) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{grill_2}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_FINISH_GRILL }),
        )
        .await;
    assert!((200..300).contains(&status), "finish_grill: {status} {fin}");

    // Wait for Stage 2.3 spec gate & verify local materialization of domain docs + .scratch/.
    wait_for("stage2_spec_gate card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage2_spec_gate")
            .await
            .is_empty()
    })
    .await;
    assert!(
        stack.repo.root().join("GLOSSARY.md").exists(),
        "GLOSSARY.md must be materialized locally before WaitDecision"
    );
    assert!(
        stack
            .repo
            .root()
            .join("docs")
            .join("adr")
            .join(ADR_FILENAME)
            .exists(),
        "docs/adr/{ADR_FILENAME} must be materialized locally"
    );
    assert!(
        stack
            .repo
            .root()
            .join(".scratch")
            .join(BRIEF_ID)
            .join("spec.md")
            .exists(),
        ".scratch/{BRIEF_ID}/spec.md must be materialized locally"
    );

    let brief_detail = stack.commander.brief(BRIEF_ID).await;
    let q0 = &brief_detail["round"]["comparison_report"]["open_questions"][0];
    assert_eq!(q0["recommended"], json!("yes, add crates/delta"));
    assert_eq!(q0["allow_custom_answer"], json!(true));

    // -- Step 3: Stateless SpecQuery ----------------------------------------
    let (status, sq_reply) = stack
        .commander
        .post(
            &format!("/api/v1/briefs/{BRIEF_ID}/spec-query"),
            json!({ "question": "Summarize the spec and domain docs." }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "spec-query must succeed: {status} {sq_reply}"
    );
    let query_id = sq_reply["query_id"]
        .as_str()
        .expect("spec-query returns query_id")
        .to_string();
    wait_for(
        "SpecQueryAnswered persisted on brief",
        STEP_TIMEOUT,
        || async {
            let detail = stack.commander.brief(BRIEF_ID).await;
            detail["spec_queries"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|q| q["query_id"] == json!(query_id)))
        },
    )
    .await;
    let detail = stack.commander.brief(BRIEF_ID).await;
    let sq = detail["spec_queries"]
        .as_array()
        .and_then(|arr| arr.iter().find(|q| q["query_id"] == json!(query_id)))
        .expect("spec_query entry");
    assert!(
        sq["answer"]
            .as_str()
            .is_some_and(|a| a.contains("Summary:")),
        "SpecQuery answer must be persisted: {sq}"
    );

    // -- Step 4: Approve & Freeze with PreFlightDirtyTree + domain doc commit -
    stack
        .repo
        .write("unrelated.txt", "uncommitted local developer scratch\n");
    let gate_card = open_cards_of_kind(&stack, "stage2_spec_gate")
        .await
        .into_iter()
        .next()
        .expect("spec gate card");
    let (status, frozen) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate_card}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                "open_question_answers": [
                    { "question_id": "q-delta-module", "answer": "custom: enable delta with parity" }
                ],
                "note": "freeze spec with custom answer"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "approve_and_freeze: {status} {frozen}"
    );

    wait_for("pre_flight_dirty_tree card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "pre_flight_dirty_tree")
            .await
            .is_empty()
    })
    .await;
    let preflight_card = open_cards_of_kind(&stack, "pre_flight_dirty_tree")
        .await
        .into_iter()
        .next()
        .expect("pre_flight_dirty_tree card");
    let (status, pf_res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{preflight_card}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS,
                "note": "stash unrelated.txt and commit domain docs"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "resolve pre_flight_dirty_tree: {status} {pf_res}"
    );

    // -- Step 5: Stage 3 ImplementFlow (ask_human_decision + silent pause Cold Resume) -
    wait_for(
        "first stage3_blocked_question (ask_human_decision)",
        STEP_TIMEOUT,
        || async {
            !open_cards_of_kind(&stack, "stage3_blocked_question")
                .await
                .is_empty()
        },
    )
    .await;
    let ask_card_1 = open_cards_of_kind(&stack, "stage3_blocked_question")
        .await
        .into_iter()
        .next()
        .expect("first stage3_blocked_question");
    let (status, r1) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{ask_card_1}/resolve"),
            json!({ "chosen_option_id": "Yes, strict" }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "resolve ask_card_1: {status} {r1}"
    );

    // After ask_human_decision wakes, scripted-pi writes notes.md and exits without state: complete,
    // triggering the silent-pause fallback HumanDecisionRequested card.
    wait_for(
        "second stage3_blocked_question (silent pause fallback)",
        STEP_TIMEOUT,
        || async {
            open_cards_of_kind(&stack, "stage3_blocked_question")
                .await
                .into_iter()
                .any(|id| id != ask_card_1)
        },
    )
    .await;
    let ask_card_2 = open_cards_of_kind(&stack, "stage3_blocked_question")
        .await
        .into_iter()
        .find(|id| id != &ask_card_1)
        .expect("silent pause card");
    let (status, r2) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{ask_card_2}/resolve"),
            json!({
                "chosen_option_id": "Acknowledge & Resume",
                "note": "continue implement-flow"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "resolve silent pause: {status} {r2}"
    );

    // Wait for first Stage 4 sign-off card.
    wait_for(
        "first stage4_sign_off card",
        Duration::from_secs(120),
        || async {
            !open_cards_of_kind(&stack, "stage4_sign_off")
                .await
                .is_empty()
        },
    )
    .await;
    let sign_off_1 = open_cards_of_kind(&stack, "stage4_sign_off")
        .await
        .into_iter()
        .next()
        .expect("first stage4_sign_off");

    // Verify pre-worktree domain docs commit exists on panel/<brief_id>/integration.
    let branch = integration_branch();
    let log = stack.repo.git(&["log", "--oneline", &branch]);
    assert!(
        log.contains("docs(panel): materialize Stage 2 glossary & ADRs"),
        "domain docs must be committed on {branch} before Stage 3: {log}"
    );
    assert!(
        stack
            .repo
            .git(&["show", &format!("{branch}:docs/adr/{ADR_FILENAME}")])
            .contains("ADR 0016"),
        "docs/adr/{ADR_FILENAME} committed on {branch}"
    );

    // Verify ImplementFlowLedgerUpdated was persisted on the brief.
    let brief_stage4 = stack.commander.brief(BRIEF_ID).await;
    assert_eq!(
        brief_stage4["implement_flow_ledger"]["state"],
        json!("complete")
    );
    assert_eq!(
        brief_stage4["implement_flow_ledger"]["final_review_status"],
        json!("ready")
    );

    // -- Step 6: Stage 4 Reject & Rework -> final AcceptanceBundleReady & LocalMerge -
    let (status, rework_res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{sign_off_1}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_STAGE4_REJECT_AND_REWORK,
                "note": "Add parity_rework_marker to crates/delta/src/lib.rs"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "reject_and_rework must succeed: {status} {rework_res}"
    );

    wait_for(
        "second stage4_sign_off card after rework",
        Duration::from_secs(120),
        || async {
            open_cards_of_kind(&stack, "stage4_sign_off")
                .await
                .into_iter()
                .any(|id| id != sign_off_1)
        },
    )
    .await;
    let sign_off_2 = open_cards_of_kind(&stack, "stage4_sign_off")
        .await
        .into_iter()
        .find(|id| id != &sign_off_1)
        .expect("second stage4_sign_off");

    let prompts: Vec<PromptRecord> = read_records(&stack.agent_state(), "prompts");
    assert!(
        prompts.iter().any(|p| p.message.contains("Cold Resume")),
        "Cold Resume prompt was delivered"
    );
    assert!(
        prompts
            .iter()
            .any(|p| p.message.contains("Stage 4 Reject & Rework")),
        "Stage 4 Reject & Rework prompt was delivered"
    );

    let branch = integration_branch();
    let rework_head = stack
        .repo
        .git(&["rev-parse", &format!("refs/heads/{branch}")]);
    let (status, merged) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{sign_off_2}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "final accept_and_merge must succeed: {status} {merged}"
    );

    wait_for(
        "main updated with parity_rework_marker",
        STEP_TIMEOUT,
        || async { stack.repo.git(&["rev-parse", "refs/heads/main"]) == rework_head },
    )
    .await;
    assert!(
        stack
            .repo
            .git(&["show", "refs/heads/main:crates/delta/src/lib.rs"])
            .contains("parity_rework_marker"),
        "main must carry parity_rework_marker after LocalMerge"
    );
    assert!(
        stack
            .repo
            .git(&["show", &format!("refs/heads/main:docs/adr/{ADR_FILENAME}")])
            .contains("ADR 0016"),
        "main must carry the committed ADR after LocalMerge"
    );
}
