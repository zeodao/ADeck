//! Scenario 2 — the in-turn sanitizer / validator self-repair redline.
//!
//! The scripted Stage 2.1 session submits, on its **first** tool call of the turn, a `SanitizedRepoFacts`
//! payload that carries all three violations the three-layer sanitizer exists to stop:
//!
//! * a simulated provider credential (`sk-proj-…`),
//! * an RFC1918 address (`10.20.30.40`),
//! * a 20-plus-line `if`/`match`/`return` implementation body.
//!
//! The Worker's loopback IPC server answers `422 Unprocessable Entity` with one structured violation
//! per problem, and the agent repairs all three and re-submits **in the same turn of the same
//! session**. The Hub never sees any of it: the tap on its Worker island proves that no secret, no
//! private IP, no raw absolute path and no long implementation body ever crossed the wire.
//!
//! The submission is not posted by the harness: the scripted agent runs the **real L1 extension**
//! (`packages/pi-panel-bridge`, `tests/e2e/bridge/submit_stage2.ts`), so the tool result this scenario
//! asserts on is the one the shipped `submit_stage2_explore` produced — `isError: true` with the
//! violation fields, then a clean second call in the same turn. The extension's own suite proves the
//! mapping against a fake Worker; this proves it against `panel_worker::local_ipc` with the production
//! sanitizer, and then proves the zero-leak property behind it.

use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, diamond_ticket_scripts, leaking_implementation_body, mcp_proposal,
    requirement_brief, sanitized_repo_facts, worker_proposal,
};
use panel_e2e::support::pi_script::{
    read_records, CompareScript, ExploreScript, PiScript, Poison, SubmissionRecord,
};
use panel_e2e::support::stack::{open_cards_of_kind, wait_for, Stack, STEP_TIMEOUT};
use serde_json::json;

/// The requirement this scenario drives.
const BRIEF_ID: &str = "brief-e2e-02";

/// The simulated credential the first submission leaks.
const LEAKED_SECRET: &str = "sk-proj-R4d1e2a3B4c5D6e7F8g9H0i1J2k3L4m5";

/// The RFC1918 address the first submission leaks.
const LEAKED_PRIVATE_IP: &str = "10.20.30.40";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_poisoned_stage2_submission_is_refused_and_repaired_in_the_same_turn() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let head = stack.repo.head_sha();
    let brief = requirement_brief(&stack.project_id, BRIEF_ID);
    let implementation_body = leaking_implementation_body();
    assert!(
        implementation_body.lines().count() > 16,
        "the injected body must be longer than the L3 threshold"
    );

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: format!("panel/{BRIEF_ID}/integration"),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(BRIEF_ID, &head))
                .expect("facts serialise"),
            worker_proposal: serde_json::to_value(worker_proposal()).expect("proposal serialises"),
            hold_until: None,
            poison: Some(Poison {
                secret: LEAKED_SECRET.to_string(),
                private_ip: LEAKED_PRIVATE_IP.to_string(),
                implementation_body: implementation_body.clone(),
                field: "crates/beta/src/lib.rs".to_string(),
            }),
        },
        compare: CompareScript {
            report: serde_json::to_value(comparison_report(&stack.project_id, BRIEF_ID, &head))
                .expect("report serialises"),
        },
        tickets: diamond_ticket_scripts(),
        ..PiScript::default()
    });

    stack.start_worker().await;
    wait_for(
        "the startup baseline to reach the Hub",
        STEP_TIMEOUT,
        || async {
            let (_, detail) = stack
                .commander
                .get(&format!("/api/v1/projects/{}", stack.project_id))
                .await;
            detail["project"]["baseline_commit_sha"].as_str() == Some(head.as_str())
        },
    )
    .await;

    let (status, created) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({ "brief": brief, "head_commit_sha": head }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "freezing the brief must succeed: {status} {created}"
    );

    // -- the two submissions of the probe turn -----------------------------
    wait_for(
        "both Stage 2.1 attempts to be recorded",
        STEP_TIMEOUT,
        || async {
            let records: Vec<SubmissionRecord> = read_records(&stack.agent_state(), "submissions");
            records
                .iter()
                .filter(|record| record.endpoint == "/ipc/v1/stage2/submit-explore")
                .count()
                >= 2
        },
    )
    .await;
    let mut submissions: Vec<SubmissionRecord> = read_records(&stack.agent_state(), "submissions");
    submissions.retain(|record| record.endpoint == "/ipc/v1/stage2/submit-explore");
    submissions.sort_by_key(|record| record.attempt);
    assert_eq!(submissions.len(), 2, "exactly one refusal and one repair");

    let refused = &submissions[0];
    let repaired = &submissions[1];
    // The refusal is a *tool result*, not an HTTP status the harness read itself: the L1 bridge
    // classified the Worker's `422` and returned `isError: true`, which is what keeps the agent in the
    // same turn.
    assert!(
        refused.is_error,
        "the L1 tool result must be an error: {:?}",
        refused.body
    );
    assert_eq!(
        refused.status, 422,
        "the bridge classified the Worker's answer as violations: {:?}",
        refused.body
    );
    assert!(
        refused.text.contains("submit_stage2_explore"),
        "the tool result names the tool: {:?}",
        refused.text
    );
    let field_paths: Vec<String> = refused.body["violations"]
        .as_array()
        .expect("the tool result carries the violations")
        .iter()
        .filter_map(|violation| violation["field_path"].as_str())
        .map(str::to_string)
        .collect();
    assert!(
        !field_paths.is_empty()
            && field_paths
                .iter()
                .all(|path| refused.text.contains(path.as_str())),
        "the tool result text names every offending field path: {field_paths:?} in {:?}",
        refused.text
    );
    assert!(
        refused.text.contains("same turn"),
        "the tool tells the agent to repair in the same turn: {:?}",
        refused.text
    );
    assert_eq!(
        refused.session_id, repaired.session_id,
        "the repair happens in the same session"
    );
    assert_eq!(
        refused.turn, repaired.turn,
        "the repair happens in the same turn, not a fresh one"
    );
    assert_eq!(
        refused.turn, 1,
        "the probe turn is the session's first prompt, so `turn` is 1-based as documented"
    );
    let codes = &refused.violation_codes;
    for expected in [
        "sanitizer.secret_detected",
        "sanitizer.private_network_leak",
        "sanitizer.implementation_code_block",
    ] {
        assert!(
            codes.iter().any(|code| code == expected),
            "the 422 must name {expected}: {codes:?}"
        );
    }
    let violations = refused.body["violations"]
        .as_array()
        .expect("the bridge hands the violations back in the tool result");
    assert!(
        violations
            .iter()
            .all(|violation| violation["remediation_hint"]
                .as_str()
                .is_some_and(|hint| !hint.is_empty())),
        "every violation tells the agent how to repair it: {violations:?}"
    );
    assert!(
        !repaired.is_error,
        "the repaired submission is not an error: {:?}",
        repaired.body
    );
    assert_eq!(
        repaired.status, 200,
        "the repaired submission is accepted: {:?}",
        repaired.body
    );
    assert_eq!(
        repaired.body["accepted"],
        json!(true),
        "the tool reports the artifact as accepted: {:?}",
        repaired.body
    );

    // -- the redline: none of it reached the Hub ---------------------------
    wait_for(
        "the comparison round to open the spec gate",
        STEP_TIMEOUT,
        || async {
            !open_cards_of_kind(&stack, "stage2_spec_gate")
                .await
                .is_empty()
        },
    )
    .await;
    let uploads = stack.hub.tap.bodies_for("/api/v1/worker");
    assert!(
        uploads
            .iter()
            .any(|body| body.contains("stage2_explore_completed")),
        "the Worker did upload the completed round"
    );
    let raw_root = stack.repo.root().display().to_string();
    let everything = stack.hub.tap.records();
    let wire: String = everything
        .iter()
        .map(|record| record.body.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !wire.contains(LEAKED_SECRET),
        "no secret may reach the Hub, and none did: {} bytes inspected",
        wire.len()
    );
    assert!(
        !wire.contains(LEAKED_PRIVATE_IP),
        "no private IP may reach the Hub"
    );
    assert!(
        !wire.contains(&raw_root),
        "no raw absolute repository path may reach the Hub"
    );
    assert!(
        !wire.contains("fn reconcile_batch"),
        "no >15-line implementation body may reach the Hub"
    );
    assert!(
        wire.contains("<REPO_ROOT>"),
        "the Hub receives <REPO_ROOT>-normalized paths instead"
    );
    // Only the scrubbed artifacts travelled: the round the Hub persisted is clean too.
    let brief = stack.commander.brief(BRIEF_ID).await;
    let round = brief["round"].to_string();
    for needle in [LEAKED_SECRET, LEAKED_PRIVATE_IP, "fn reconcile_batch"] {
        assert!(
            !round.contains(needle),
            "the persisted round must be clean of {needle}"
        );
    }

    // -- and the round proceeded normally --------------------------------
    let gate = open_cards_of_kind(&stack, "stage2_spec_gate")
        .await
        .into_iter()
        .next()
        .expect("the spec gate is open");
    let (status, resolved) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate}/resolve"),
            json!({
                "chosen_option_id": "approve_and_freeze",
                "open_question_answers": [
                    { "question_id": "q-delta-module", "answer": "yes, add crates/delta" }
                ]
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "the repaired spec must be approvable: {status} {resolved}"
    );
    wait_for(
        "the freeze to instantiate the tickets",
        Duration::from_secs(30),
        || async { brief_ticket_count(&stack).await == 4 },
    )
    .await;
}

/// How many Stage 3 tickets the brief has.
async fn brief_ticket_count(stack: &Stack) -> usize {
    stack
        .hub
        .db
        .tickets(BRIEF_ID)
        .await
        .map(|tickets| tickets.len())
        .unwrap_or_default()
}
