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
    read_records, CompareScript, ExploreScript, PiScript, SnapshotObservation, SubmissionRecord,
    TicketRecord,
};
use panel_e2e::support::stack::{
    open_cards_of_kind, ticket_statuses, wait_for, Stack, STEP_TIMEOUT,
};
use panel_protocol::TicketStatus;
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
    let base = requirement_brief(&stack.project_id, BRIEF_ID);
    let facts = sanitized_repo_facts(BRIEF_ID, &head);
    let report = comparison_report(&stack.project_id, BRIEF_ID, &head);

    // -- the developer's dirty file, present before anything runs ----------
    let dirty = "pub fn beta_base() -> u32 {\n    7 // uncommitted local edit\n}\n";
    stack.repo.write("crates/beta/src/lib.rs", dirty);

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: BRIEF_ID.to_string(),
        head_commit_sha: head.clone(),
        integration_branch: integration_branch(),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(&facts).expect("facts serialise"),
            worker_proposal: serde_json::to_value(worker_proposal()).expect("proposal serialises"),
            poison: None,
            hold_until: None,
        },
        compare: CompareScript {
            report: serde_json::to_value(&report).expect("report serialises"),
        },
        tickets: diamond_ticket_scripts(),
        ..PiScript::default()
    });

    // -- step 1: the Worker scans and uploads sanitized baseline facts -----
    stack.start_worker().await;
    wait_for(
        "the baseline scan to reach the Hub",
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
    let raw_root = stack.repo.root().display().to_string();
    assert!(
        !baseline.to_string().contains(&raw_root),
        "the baseline must not carry the absolute repository path"
    );

    // -- step 2: the Commander freezes the brief ---------------------------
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

    // -- step 3: Stage 2.1 ran in a detached, read-only snapshot -----------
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

    // -- step 4: zero WorkerProposal bytes reached the external model ------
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

    // -- step 5: Stage 2.3's report is a complete decision package ---------
    wait_for("the Stage 2 spec-gate card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage2_spec_gate")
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
    assert!(
        rejected.iter().all(|item| item["code_reference"]
            .as_str()
            .is_some_and(|reference| reference.starts_with("<REPO_ROOT>/"))),
        "every rejection carries <REPO_ROOT>/ evidence: {rejected:?}"
    );
    assert_eq!(
        round["comparison_report"]["execution_plan"]["tickets"]
            .as_array()
            .map(Vec::len),
        Some(4),
        "the diamond reports four tickets"
    );

    // -- step 6: answer the open question and approve the freeze -----------
    let gate_card = open_cards_of_kind(&stack, "stage2_spec_gate")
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

    // -- the frozen graph is the diamond the report proposed ---------------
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

    // -- step 7: Stage 3 → Stage 4 ----------------------------------------
    stack.expect_tickets(BRIEF_ID, &["T1", "T2", "T3", "T4"]);
    wait_for(
        "the diamond's last ticket to land",
        Duration::from_secs(240),
        || async {
            let statuses = ticket_statuses(&stack, BRIEF_ID).await;
            statuses.len() == 4
                && statuses
                    .iter()
                    .all(|(_, status)| *status == format!("{:?}", TicketStatus::Succeeded))
        },
    )
    .await;

    let ticket_records: Vec<TicketRecord> = read_records(&stack.agent_state(), "tickets");
    let t2 = ticket_records
        .iter()
        .find(|record| record.ticket_id == "T2")
        .expect("T2 ran");
    let t3 = ticket_records
        .iter()
        .find(|record| record.ticket_id == "T3")
        .expect("T3 ran");
    assert!(
        t2.started_at_ms < t3.finished_at_ms && t3.started_at_ms < t2.finished_at_ms,
        "T2 and T3 must overlap: T2 {}/{} , T3 {}/{}",
        t2.started_at_ms,
        t2.finished_at_ms,
        t3.started_at_ms,
        t3.finished_at_ms
    );
    // The join is unlocked by *both* arms, not by the first one to land: T4's session cannot start
    // before either of them has finished. A Hub that dispatched all four at once would fail here.
    let t1 = ticket_records
        .iter()
        .find(|record| record.ticket_id == "T1")
        .expect("T1 ran");
    let t4 = ticket_records
        .iter()
        .find(|record| record.ticket_id == "T4")
        .expect("T4 ran");
    assert!(
        t1.finished_at_ms <= t2.started_at_ms.min(t3.started_at_ms),
        "the arms are dispatched only after the root lands: T1 finished {}, T2/T3 started {}/{}",
        t1.finished_at_ms,
        t2.started_at_ms,
        t3.started_at_ms
    );
    assert!(
        t4.started_at_ms >= t2.finished_at_ms.max(t3.finished_at_ms),
        "T4 unlocks only after both arms land: T4 started {}, arms finished {}/{}",
        t4.started_at_ms,
        t2.finished_at_ms,
        t3.finished_at_ms
    );
    for record in &ticket_records {
        assert_eq!(
            record.actions,
            vec!["initial".to_string()],
            "the happy path needs no repair: {:?}",
            record.ticket_id
        );
    }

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

    // -- Stage 4: the sanitized bundle, then the sign-off ------------------
    wait_for("the Stage 4 sign-off card", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage4_sign_off")
            .await
            .is_empty()
    })
    .await;
    let (status, response) = stack
        .commander
        .get(&format!("/api/v1/briefs/{BRIEF_ID}/acceptance-bundle"))
        .await;
    assert!(
        (200..300).contains(&status),
        "the bundle must be persisted: {status} {response}"
    );
    let bundle = &response["bundle"];
    let reports = bundle["ticket_reports"]
        .as_array()
        .expect("the bundle carries ticket reports");
    assert_eq!(
        reports.len(),
        8,
        "four tickets × Phase A and Phase B: {reports:?}"
    );
    assert!(
        !bundle.to_string().contains(&raw_root),
        "the bundle must be sanitized: no absolute repository path"
    );
    assert_eq!(
        bundle["head_commit_sha"].as_str(),
        Some(integration_head.as_str()),
        "the bundle describes the integration head"
    );

    let signoff = open_cards_of_kind(&stack, "stage4_sign_off")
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
    assert_eq!(
        stack.repo.read("crates/beta/src/lib.rs"),
        dirty,
        "FinalizeAcceptance moves refs only; the developer's checkout is untouched"
    );
    assert_eq!(
        ticket_statuses(&stack, BRIEF_ID).await.len(),
        4,
        "the frozen diamond instantiated four tickets"
    );
}
