//! Scenario 1 — the full `Discuss → Specify → Implement → Accept` closed loop.
//!
//! One real Hub (SQLite WAL, TLS), one real `solution-mcp` with a controlled runner, one real Worker
//! daemon driving a real `pi --mode rpc` child over a real temporary multi-module Git repository, and
//! a real Commander session deciding through the Hub's REST surface:
//!
//! 1. the Worker scans the repository and uploads sanitized `RepoBaselineFacts` whose module paths are
//!    `<REPO_ROOT>/…`;
//! 2. the Commander freezes a `RequirementBrief` with `fast_track == false`;
//! 3. Stage 2.1 runs inside a detached, `chmod -R a-w` snapshot while the main working tree holds an
//!    uncommitted change — which the snapshot's session can read and cannot disturb;
//! 4. the Hub's blind call to `solution-mcp` carries zero `WorkerProposal` bytes;
//! 5. Stage 2.3 verifies the external assumptions, records `mcp_steelman_strengths` and
//!    `<REPO_ROOT>/…`-cited `rejected_from_mcp`, and submits the diamond `T1 → (T2, T3) → T4`;
//! 6. the Commander answers the mandatory open question and approves `SpecFrozen`;
//! 7. `T1` runs, `T2` and `T3` run *concurrently* in separate worktrees, both land on
//!    `panel/<brief_id>/integration` through Phase A and Phase B, `T4` unlocks, the sanitized
//!    `AcceptanceBundle` is uploaded, and `FinalizeAcceptance` merges the integration branch into
//!    `main` without touching the developer's dirty checkout.

use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, diamond_ticket_scripts, mcp_proposal, requirement_brief,
    sanitized_repo_facts, worker_proposal, DIAMOND_TICKETS, WORKER_PROPOSAL_MARKER,
};
use panel_e2e::support::pi_script::{
    read_records, CompareScript, ExploreScript, ImplementFlowScript, ImplementFlowTicketScript,
    PiScript, PromptRecord, SessionStart, SnapshotObservation, SubmissionRecord,
};
use panel_e2e::support::stack::{
    open_cards_of_kind, ticket_statuses, wait_and_finish_grill, wait_for, Stack, STEP_TIMEOUT,
};
use panel_protocol::CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS;
use serde_json::json;

/// The requirement this scenario drives.
const BRIEF_ID: &str = "brief-e2e-01";

/// The integration branch every ticket lands on.
fn integration_branch() -> String {
    format!("panel/{BRIEF_ID}/integration")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_four_stages_run_end_to_end_and_merge_into_main() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let head = stack.repo.head_sha();

    // The developer's uncommitted edit, present before anything runs: Stage 2.1 must see the commit,
    // not this.
    let dirty = "pub fn beta_base() -> u32 {\n    7 // uncommitted local edit\n}\n";
    stack.repo.write("crates/beta/src/lib.rs", dirty);
    stack.write_script(script_for(&stack, &head));

    // -- step 1/2: the baseline, then the frozen brief ---------------------
    stack.start_worker().await;
    assert_baseline_is_sanitized(&stack, &head).await;
    freeze_the_brief(&stack, &head).await;

    // -- step 3: Stage 2.1 ran in a detached, read-only, isolated snapshot --
    assert_snapshot_isolation(&stack, &head, dirty).await;
    wait_and_finish_grill(&stack).await;

    // -- step 4: zero WorkerProposal bytes on the external wire ------------
    assert_blind_round(&stack).await;

    // -- step 5/6: the decision package, the gate, the frozen diamond ------
    approve_the_spec_gate(&stack).await;

    // -- step 7: Stage 3 → Stage 4 ----------------------------------------
    let integration_head = assert_diamond_landed(&stack).await;
    assert_sanitized_bundle_and_sign_off(&stack, &integration_head).await;
}

/// The agent's script for this scenario: the standard dual-proposal round and the plain diamond.
fn script_for(stack: &Stack, head: &str) -> PiScript {
    let writes: Vec<(String, String)> = DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, file, marker)| {
            (
                file.to_string(),
                format!(
                    "// {ticket_id}: implemented by the scripted Stage 3 session\n\
                     pub fn {marker}() -> u32 {{\n    1\n}}\n"
                ),
            )
        })
        .collect();
    let ledger_tickets: Vec<ImplementFlowTicketScript> = DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, _, _)| ImplementFlowTicketScript {
            ticket_id: ticket_id.to_string(),
            status: "done".to_string(),
            review_status: "passed".to_string(),
            notes: "landed".to_string(),
        })
        .collect();
    PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.to_string(),
        integration_branch: integration_branch(),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(BRIEF_ID, head))
                .expect("facts serialise"),
            worker_proposal: serde_json::to_value(worker_proposal()).expect("proposal serialises"),
            poison: None,
            hold_until: None,
        },
        compare: CompareScript {
            report: serde_json::to_value(comparison_report(&stack.project_id, BRIEF_ID, head))
                .expect("report serialises"),
            poison: None,
        },
        implement_flow: ImplementFlowScript {
            writes,
            commit_message: "feat(diamond): land T1-T4 via implement-flow".to_string(),
            ledger_tickets,
            ..ImplementFlowScript::default()
        },
        tickets: diamond_ticket_scripts(),
        ..PiScript::default()
    }
}

/// Step 1: the Worker scanned the repository and uploaded `<REPO_ROOT>`-normalized facts.
async fn assert_baseline_is_sanitized(stack: &Stack, head: &str) {
    wait_for(
        "the baseline scan to reach the Hub",
        STEP_TIMEOUT,
        || async {
            let (_, detail) = stack
                .commander
                .get(&format!("/api/v1/projects/{}", stack.project_id))
                .await;
            detail["project"]["baseline_commit_sha"].as_str() == Some(head)
        },
    )
    .await;
    let (_, detail) = stack
        .commander
        .get(&format!("/api/v1/projects/{}", stack.project_id))
        .await;
    let baseline = &detail["project"]["baseline_facts"];
    let topology = baseline["module_topology"]
        .as_array()
        .expect("the baseline carries a module topology");
    assert!(
        topology
            .iter()
            .any(|module| module["path"] == json!("<REPO_ROOT>/crates/alpha")),
        "module paths must be <REPO_ROOT>-normalized: {topology:?}"
    );
    assert!(
        !baseline
            .to_string()
            .contains(&stack.repo.root().display().to_string()),
        "the baseline must not carry the absolute repository path"
    );
}

/// Step 2: the Commander froze the Stage 1 output on the standard (non-fast-track) path.
async fn freeze_the_brief(stack: &Stack, head: &str) {
    let base = requirement_brief(&stack.project_id, BRIEF_ID);
    let (status, created) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({ "brief": base, "head_commit_sha": head }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "freezing the brief must succeed: {status} {created}"
    );
    assert_eq!(
        created["brief"]["fast_track"],
        json!(false),
        "Scenario 1 is the standard dual-proposal path"
    );
}

/// Step 3: the snapshot Stage 2.1 ran in — detached, read-only, outside the repository, and isolated
/// from the developer's uncommitted edit.
async fn assert_snapshot_isolation(stack: &Stack, head: &str, dirty: &str) {
    wait_for("the Stage 2.1 submission", STEP_TIMEOUT, || async {
        let records: Vec<SubmissionRecord> = read_records(&stack.agent_state(), "submissions");
        records
            .iter()
            .any(|record| record.endpoint == "/ipc/v1/stage2/submit-explore")
    })
    .await;
    let snapshots: Vec<SnapshotObservation> = read_records(&stack.agent_state(), "snapshots");
    let snapshot = snapshots
        .first()
        .expect("the snapshot was observed from inside");
    assert_eq!(
        snapshot.head_ref, "HEAD",
        "the snapshot is a detached checkout"
    );
    assert_eq!(
        snapshot.head_sha, head,
        "the snapshot is cut at the brief's base"
    );
    assert!(
        !snapshot.writable,
        "chmod -R a-w must make the snapshot read-only"
    );
    assert!(
        !snapshot.inside_repo_root,
        "the snapshot must live outside the developer's repository"
    );
    // The isolation evidence, in one repository and two checkouts: the snapshot's copy of the file is
    // the base commit's (clean), and the main working tree's copy is the developer's uncommitted edit.
    // A snapshot that had been cut from the working tree — or a round that had leaked into it — would
    // show the edit on both sides.
    assert_eq!(
        snapshot.main_worktree_file, dirty,
        "the main working tree carries the uncommitted edit"
    );
    assert!(
        !snapshot.snapshot_file.contains("uncommitted local edit"),
        "the snapshot is cut from the commit, not from the dirty working tree: {}",
        snapshot.snapshot_file
    );
    assert_eq!(
        snapshot.snapshot_file.trim_end(),
        stack
            .repo
            .git(&["show", &format!("{head}:crates/beta/src/lib.rs")]),
        "the snapshot's file is exactly the base commit's content"
    );
    assert_eq!(
        snapshot.status_porcelain, "",
        "the snapshot has no uncommitted changes of its own: {:?}",
        snapshot.status_porcelain
    );
    assert_eq!(
        stack.repo.read("crates/beta/src/lib.rs"),
        dirty,
        "the read-only round must not disturb the developer's checkout"
    );
}

/// Step 4: the Hub's blind external call carried the brief and the sanitized facts, and nothing of the
/// Worker's own proposal.
async fn assert_blind_round(stack: &Stack) {
    wait_for("the blind solution-mcp call", STEP_TIMEOUT, || async {
        stack.mcp.backend.calls() > 0
    })
    .await;
    let mcp_bodies = stack.mcp.tap.bodies_for("/mcp");
    assert!(!mcp_bodies.is_empty(), "the Hub did call solution-mcp");
    assert_eq!(
        stack.mcp.tap.occurrences(WORKER_PROPOSAL_MARKER),
        0,
        "the Worker proposal must never reach solution-mcp"
    );
    let mut submissions = 0;
    for body in &mcp_bodies {
        assert!(
            !body.contains("worker_proposal"),
            "the external call carries no WorkerProposal field: {body}"
        );
        let value: serde_json::Value = serde_json::from_str(body).expect("the MCP body is JSON");
        if value["params"]["name"] != json!("submit_solution") {
            continue;
        }
        submissions += 1;
        let arguments = &value["params"]["arguments"];
        let mut keys: Vec<String> = arguments
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        assert_eq!(
            keys,
            vec!["brief".to_string(), "repo_facts".to_string()],
            "submit_solution's input is the brief plus the sanitized facts"
        );
    }
    assert_eq!(
        submissions, 1,
        "the blind round submits exactly one solution"
    );
}

/// Steps 5 and 6: the report is a complete decision package, the Commander answers the mandatory
/// question, and the frozen graph is the diamond the report proposed.
async fn approve_the_spec_gate(stack: &Stack) {
    wait_for("the Stage 2 spec-gate card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(stack, "stage2_spec_gate")
            .await
            .is_empty()
    })
    .await;
    let brief = stack.commander.brief(BRIEF_ID).await;
    let round = &brief["round"];
    assert_eq!(
        round["comparison_report"]["mcp_steelman_strengths"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "the report records genuine strengths of the external proposal: {round}"
    );
    let rejected = round["comparison_report"]["rejected_from_mcp"]
        .as_array()
        .expect("the report records rejections");
    // AC1.5 asks for an *evidence-backed* rejection, and `ComparisonReport::validate` permits none at
    // all (`validation.rs`: only the entries that exist have to cite the repository). `all()` alone is
    // therefore satisfied by an empty list, which would let "recorded a rejection" and "recorded
    // nothing" both pass; the count is what makes the claim falsifiable.
    assert_eq!(
        rejected.len(),
        1,
        "the round records exactly one evidence-backed rejection: {rejected:?}"
    );
    assert!(
        rejected.iter().all(|item| item["code_reference"]
            .as_str()
            .is_some_and(|reference| reference.starts_with("<REPO_ROOT>/"))
            && item["reason"]
                .as_str()
                .is_some_and(|reason| !reason.trim().is_empty())),
        "every rejection carries <REPO_ROOT>/ evidence and a reason: {rejected:?}"
    );
    // AC1.5's "verifies assumptions": the reality checks are the record of that, and nothing else in
    // the suite reads them (the product's `validate()` only requires the list to be non-empty).
    let checks = round["comparison_report"]["reality_checks"]
        .as_array()
        .expect("the round records its reality checks");
    assert_eq!(
        checks.len(),
        2,
        "one reality check per external assumption: {checks:?}"
    );
    let verdicts: Vec<&str> = checks
        .iter()
        .filter_map(|check| check["verdict"].as_str())
        .collect();
    assert!(
        verdicts.contains(&"conflict") && verdicts.contains(&"verified"),
        "the checks reach a verdict on both assumptions: {verdicts:?}"
    );
    for check in checks {
        assert!(
            check["code_reference"]
                .as_str()
                .is_some_and(|reference| reference.starts_with("<REPO_ROOT>/")),
            "every reality check cites repository code: {check:?}"
        );
    }
    assert_eq!(
        round["comparison_report"]["execution_plan"]["tickets"]
            .as_array()
            .map(Vec::len),
        Some(4),
        "the diamond reports four tickets"
    );

    let gate_card = open_cards_of_kind(stack, "stage2_spec_gate")
        .await
        .into_iter()
        .next()
        .expect("the spec gate is open");
    let (status, resolved) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate_card}/resolve"),
            json!({
                "chosen_option_id": "approve_and_freeze",
                "open_question_answers": [
                    { "question_id": "q-delta-module", "answer": "yes, add crates/delta" }
                ],
                "note": "commander approved the diamond"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "approving the spec must succeed: {status} {resolved}"
    );

    let frozen = stack.commander.brief(BRIEF_ID).await;
    let frozen_tickets = frozen["tickets"]
        .as_array()
        .expect("the frozen tickets are on the brief");
    let deps = |ticket_id: &str| -> Vec<String> {
        frozen_tickets
            .iter()
            .find(|ticket| ticket["ticket_id"] == json!(ticket_id))
            .and_then(|ticket| ticket["depends_on"].as_array())
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(deps("T1"), Vec::<String>::new(), "T1 is the root");
    assert_eq!(deps("T2"), vec!["T1".to_string()], "T2 waits on the root");
    assert_eq!(deps("T3"), vec!["T1".to_string()], "T3 waits on the root");
    assert_eq!(
        deps("T4"),
        vec!["T2".to_string(), "T3".to_string()],
        "T4 is the join of both arms"
    );

    // Pre-flight clean-tree check detects the developer's uncommitted edit in `crates/beta`
    // and pauses with `pre_flight_dirty_tree` instead of silently touching it.
    wait_for("the pre_flight_dirty_tree card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(stack, "pre_flight_dirty_tree")
            .await
            .is_empty()
    })
    .await;
    let preflight_card = open_cards_of_kind(stack, "pre_flight_dirty_tree")
        .await
        .into_iter()
        .next()
        .expect("pre_flight_dirty_tree card");
    let (status, preflight_res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{preflight_card}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS,
                "note": "stash dirty beta edit before opening implement-flow"
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "resolving pre_flight_dirty_tree must succeed: {status} {preflight_res}"
    );
}

/// Step 7: Stage 3 `implement_flow_orchestrator` lands all four diamond modules on
/// `panel/<brief_id>/integration` and opens Stage 4 sign-off.
async fn assert_diamond_landed(stack: &Stack) -> String {
    wait_for(
        "the Stage 4 sign-off card",
        Duration::from_secs(120),
        || async {
            !open_cards_of_kind(stack, "stage4_sign_off")
                .await
                .is_empty()
        },
    )
    .await;

    let sessions: Vec<SessionStart> = read_records(&stack.agent_state(), "sessions");
    assert!(
        sessions
            .iter()
            .any(|session| session.profile == "implement_flow_orchestrator"),
        "Stage 3 ran through implement_flow_orchestrator: {sessions:?}"
    );
    let prompts: Vec<PromptRecord> = read_records(&stack.agent_state(), "prompts");
    assert!(
        prompts
            .iter()
            .any(|p| p.profile == "implement_flow_orchestrator"
                && p.message.contains("/pi-matt-implement-flow")),
        "orchestrator received /pi-matt-implement-flow prompt: {prompts:?}"
    );

    let integration = integration_branch();
    let integration_head = stack
        .repo
        .git(&["rev-parse", &format!("refs/heads/{integration}")]);
    for (_, file, marker) in DIAMOND_TICKETS {
        let content = stack.repo.git(&["show", &format!("{integration}:{file}")]);
        assert!(
            content.contains(marker),
            "{file} must carry {marker} on the integration branch"
        );
    }
    integration_head
}

/// Stage 4: the sanitized bundle the sign-off reviews, then the merge that ships it.
async fn assert_sanitized_bundle_and_sign_off(stack: &Stack, integration_head: &str) {
    let (status, response) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}/acceptance-bundle"))
        .await;
    assert!(
        (200..300).contains(&status),
        "the bundle must be persisted: {status} {response}"
    );
    let bundle = &response["bundle"];
    let file_diffs = bundle["file_diffs"]
        .as_array()
        .expect("the bundle carries file_diffs");
    assert!(
        file_diffs.len() >= 4,
        "all four diamond modules appear in file_diffs: {file_diffs:?}"
    );
    assert!(
        !bundle
            .to_string()
            .contains(&stack.repo.root().display().to_string()),
        "the bundle must be sanitized: no absolute repository path"
    );
    assert_eq!(
        bundle["head_commit_sha"].as_str(),
        Some(integration_head),
        "the bundle describes the integration head"
    );

    let signoff = open_cards_of_kind(stack, "stage4_sign_off")
        .await
        .into_iter()
        .next()
        .expect("the sign-off card is open");
    let (status, finalized) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{signoff}/resolve"),
            json!({ "chosen_option_id": "accept_and_merge", "note": "ship it" }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "signing off must succeed: {status} {finalized}"
    );
    wait_for(
        "main to fast-forward to the integration head",
        STEP_TIMEOUT,
        || async { stack.repo.git(&["rev-parse", "refs/heads/main"]) == integration_head },
    )
    .await;
    assert!(
        stack
            .repo
            .git(&["stash", "list"])
            .contains("panel-preflight: stash unrelated changes"),
        "the developer's uncommitted edit was safely stashed by pre-flight"
    );
    assert_eq!(
        ticket_statuses(stack, BRIEF_ID).await.len(),
        4,
        "the frozen diamond instantiated four tickets"
    );

    // Ack-only retirement proof (Finding 1): `FinalizeAcceptance` produces zero `WorkerEvent`s on
    // success, so `Daemon::run`'s `HubLink::flush_loop` must flush an ack-only batch (`events: []`,
    // non-empty `ack_cmd_ids`) and leave zero unacked outbox rows on the Hub.
    wait_for(
        "an ack-only batch to retire FinalizeAcceptance cleanly",
        STEP_TIMEOUT,
        || async {
            let unacked = stack
                .hub
                .db
                .unacked_outbox_commands(&stack.hub.worker_id)
                .await
                .expect("read unacked outbox commands");
            if !unacked.is_empty() {
                return false;
            }
            stack
                .hub
                .tap
                .bodies_for("/api/v1/worker/events")
                .iter()
                .filter_map(|body| serde_json::from_str::<serde_json::Value>(body).ok())
                .any(|batch| {
                    batch["events"].as_array().is_some_and(Vec::is_empty)
                        && batch["ack_cmd_ids"]
                            .as_array()
                            .is_some_and(|acks| !acks.is_empty())
                })
        },
    )
    .await;
}
