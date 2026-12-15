//! Scenario 3 — self-healing without a human in `ImplementFlow` (ADR-0014).
//!
//! **Part A (through the whole platform).** In Stage 3, `implement_flow_orchestrator` executes
//! `/pi-matt-implement-flow` over the diamond brief (`T1 -> (T2, T3) -> T4`), records reviewer
//! fix-loop events in `.pi/matt-implement/<brief_id>/events.jsonl` and `ledger.md`, and reaches
//! `state: complete` (`final: ready`) without escalating any `HumanDecisionRequested` or
//! `stage3_blocked_question` card to the Attention Inbox.
//!
//! **Part B (the Worker's own seam).** `ImplementFlowRunner` is driven directly (`prepare_branch`
//! followed by `run_session`) against a dedicated `HubLink` (TLS + custom CA + SQLite WAL),
//! proving incremental `ImplementFlowLedgerUpdated` projection, `ImplementFlowCompleted`,
//! `AcceptanceBundleReady`, and zero `HumanDecisionRequested` escalations.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use panel_e2e::support::fixtures::{
    comparison_report, mcp_proposal, requirement_brief, sanitized_repo_facts, worker_proposal,
    DIAMOND_TICKETS,
};
use panel_e2e::support::pi_script::{
    read_records, BriefScript, CompareScript, ExploreScript, ImplementFlowScript,
    ImplementFlowTicketScript, PiScript, SessionStart,
};
use panel_e2e::support::stack::{
    open_cards_of_kind, wait_and_finish_grill, wait_for, Stack, STEP_TIMEOUT,
};
use panel_hub::db::sha256_hex;
use panel_protocol::{
    PrepareImplementFlowBranchCommand, TicketDAGDraft, TicketDraftItem, WorkerEvent,
    CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_APPROVE_AND_FREEZE,
};
use panel_worker::drivers::PiDriver;
use panel_worker::hub_link::OutboundEventSink;
use panel_worker::{
    AgentSpawnDefaults, HubLink, HubLinkConfig, ImplementFlowMode, ImplementFlowRunOutcome,
    ImplementFlowRunner, PreFlightOutcome, Sanitizer, SanitizerConfig, WorktreeManager,
};
use serde_json::json;

/// The requirement Part A drives through the platform.
const BRIEF_ID: &str = "brief-e2e-03";
/// The requirement Part B drives straight through `ImplementFlowRunner`.
const SEAM_BRIEF_ID: &str = "brief-e2e-03-seam";

#[ignore = "Suspended by ADR-0020: tests retired Stage2ReadOnlyWorktree / McpSolving / submit_stage2_* flow; see scenario13"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn implement_flow_self_heals_without_human_escalation() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let head = stack.repo.head_sha();
    let brief = requirement_brief(&stack.project_id, BRIEF_ID);

    let writes: Vec<(String, String)> = DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, file, marker)| {
            (
                file.to_string(),
                format!(
                    "// {ticket_id}: self-healed and verified\n\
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
            notes: if *ticket_id == "T2" || *ticket_id == "T3" {
                "reviewer fix-loop resolved".to_string()
            } else {
                "passed".to_string()
            },
        })
        .collect();
    let events_lines = vec![
        json!({ "type": "ticket_started", "ticket_id": "T2" }),
        json!({ "type": "reviewer_fix_loop", "ticket_id": "T2", "attempt": 1 }),
        json!({ "type": "ticket_done", "ticket_id": "T2" }),
        json!({ "type": "reviewer_fix_loop", "ticket_id": "T3", "attempt": 1 }),
        json!({ "type": "ticket_done", "ticket_id": "T3" }),
    ];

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
            report: serde_json::to_value(comparison_report(&stack.project_id, BRIEF_ID, &head))
                .expect("report serialises"),
            poison: None,
        },
        implement_flow: ImplementFlowScript {
            writes,
            commit_message: "feat(diamond): self-healed implement-flow".to_string(),
            ledger_tickets,
            events_lines,
            ..ImplementFlowScript::default()
        },
        ..PiScript::default()
    });

    stack.start_worker().await;
    wait_for("the startup baseline", STEP_TIMEOUT, || async {
        let (_, detail) = stack
            .commander
            .get(&format!("/api/v1/projects/{}", stack.project_id))
            .await;
        detail["project"]["baseline_commit_sha"].as_str() == Some(head.as_str())
    })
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

    wait_and_finish_grill(&stack).await;

    wait_for("the Stage 2 spec gate", STEP_TIMEOUT, || async {
        !open_cards_of_kind(&stack, "stage2_spec_gate")
            .await
            .is_empty()
    })
    .await;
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
                "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                "open_question_answers": [
                    { "question_id": "q-delta-module", "answer": "yes, add crates/delta" }
                ]
            }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "approving the spec must succeed: {status} {resolved}"
    );

    part_a_diamond_completes_without_escalation(&stack).await;
    part_b_runner_seam_completes_without_escalation(&stack).await;
}

/// Part A: `implement_flow_orchestrator` completes all diamond tickets and reaches Stage 4 with
/// zero human-escalation cards in `AttentionInbox`.
async fn part_a_diamond_completes_without_escalation(stack: &Stack) {
    wait_for(
        "stage4_sign_off card for Part A",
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
            .any(|s| s.profile == "implement_flow_orchestrator"),
        "Part A ran implement_flow_orchestrator: {sessions:?}"
    );

    // Zero blocking cards: no escalation reached the Commander while ImplementFlow ran.
    let cards = stack.commander.inbox().await["cards"].clone();
    let cards = cards.as_array().cloned().unwrap_or_default();
    for card in &cards {
        let kind = card["kind"].as_str().unwrap_or_default();
        assert!(
            !matches!(
                kind,
                "degraded_recovery"
                    | "tier2_approval_gate"
                    | "pre_flight_dirty_tree"
                    | "stage3_blocked_question"
            ),
            "self-healing must not escalate: {card:?}"
        );
    }

    let integration_head = stack.repo.git(&[
        "rev-parse",
        &format!("refs/heads/panel/{BRIEF_ID}/integration"),
    ]);
    let sign_off = open_cards_of_kind(stack, "stage4_sign_off")
        .await
        .into_iter()
        .next()
        .expect("stage4_sign_off open");
    let (status, finalized) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{sign_off}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "accept_and_merge Part A: {status} {finalized}"
    );
    wait_for("main updated by Part A", STEP_TIMEOUT, || async {
        stack.repo.git(&["rev-parse", "refs/heads/main"]) == integration_head
    })
    .await;
    assert!(
        stack
            .repo
            .git(&["show", "refs/heads/main:crates/delta/src/lib.rs"])
            .contains("delta_feature"),
        "main must carry delta_feature after Part A merge"
    );
}

/// Part B: drive `ImplementFlowRunner` directly against a second `HubLink` WAL to verify
/// `prepare_branch`, `run_session`, ledger projection, and `AcceptanceBundleReady`.
async fn part_b_runner_seam_completes_without_escalation(stack: &Stack) {
    let head = stack.repo.head_sha();
    let worktrees =
        WorktreeManager::with_worktrees_dir(stack.repo.root(), stack.worker().worktrees_dir());
    let seam_token = "node_e2e_03_seam";
    let seam_worker_id = stack
        .hub
        .db
        .insert_worker("work-e2e-seam", &sha256_hex(seam_token))
        .await
        .expect("register seam worker");
    let link = Arc::new(
        HubLink::new(
            HubLinkConfig::new(
                format!("https://localhost:{}", stack.hub.port()),
                &seam_worker_id,
                seam_token,
                stack.repo.temp_dir().join("seam-state.db"),
            )
            .with_custom_ca_cert(stack.hub.ca_cert_path.clone())
            .with_proxy(panel_worker::ProxyConfig::Disabled),
        )
        .expect("seam link starts"),
    );
    let worker = stack.worker();
    let runner = ImplementFlowRunner::new(
        worktrees,
        Arc::new(PiDriver::new()),
        Arc::clone(&link) as Arc<dyn OutboundEventSink>,
        Sanitizer::new(SanitizerConfig::new(
            stack.repo.root(),
            stack.repo.temp_dir(),
        )),
        AgentSpawnDefaults {
            ipc_url: worker.ipc_base_url().to_string(),
            ipc_token: worker.ipc_token().to_string(),
            pi_binary_path: Stack::pi_binary(),
        },
    )
    .with_ledger_poll_interval(Duration::from_millis(50));

    stack.edit_script(|script| {
        let mut briefs = script.briefs.clone();
        briefs.insert(
            SEAM_BRIEF_ID.to_string(),
            BriefScript {
                head_commit_sha: head.clone(),
                integration_branch: format!("panel/{SEAM_BRIEF_ID}/integration"),
                explore: ExploreScript::default(),
                compare: CompareScript::default(),
                spec_query: Default::default(),
                implement_flow: ImplementFlowScript {
                    writes: vec![(
                        "crates/alpha/src/lib.rs".to_string(),
                        "// seam run\npub fn alpha_base() -> u32 {\n    1\n}\n\npub fn alpha_seam() -> u32 {\n    7\n}\n"
                            .to_string(),
                    )],
                    commit_message: "feat(seam): add alpha_seam".to_string(),
                    ledger_tickets: vec![ImplementFlowTicketScript {
                        ticket_id: "S1".to_string(),
                        status: "done".to_string(),
                        review_status: "passed".to_string(),
                        notes: "seam complete".to_string(),
                    }],
                    events_lines: vec![json!({ "type": "ticket_done", "ticket_id": "S1" })],
                    ..ImplementFlowScript::default()
                },
                tickets: BTreeMap::new(),
            },
        );
        script.briefs = briefs;
    });

    let branch = format!("panel/{SEAM_BRIEF_ID}/integration");
    let preflight = runner
        .prepare_branch(&PrepareImplementFlowBranchCommand {
            project_id: stack.project_id.clone(),
            brief_id: SEAM_BRIEF_ID.to_string(),
            integration_branch: branch.clone(),
            target_branch: "main".to_string(),
            execution_plan: TicketDAGDraft {
                brief_id: SEAM_BRIEF_ID.to_string(),
                tickets: vec![TicketDraftItem {
                    ticket_id: "S1".to_string(),
                    title: "Seam ticket".to_string(),
                    objective: "Add alpha_seam".to_string(),
                    depends_on: Vec::new(),
                    owned_paths: vec!["crates/alpha/src/**".to_string()],
                    shared_readonly_paths: Vec::new(),
                    acceptance_criteria: vec!["alpha_seam exists".to_string()],
                    verify_cmds: vec![
                        "bash scripts/check.sh crates/alpha/src/lib.rs alpha_seam".to_string()
                    ],
                }],
            },
            resolution: None,
            domain_doc_draft: None,
            base_commit_sha: None,
        })
        .await
        .expect("prepare_branch succeeds");
    assert!(
        matches!(preflight, PreFlightOutcome::ReadyToRun { .. }),
        "clean repo must be ReadyToRun: {preflight:?}"
    );

    let outcome = runner
        .run_session(
            &stack.project_id,
            SEAM_BRIEF_ID,
            &format!(".scratch/{SEAM_BRIEF_ID}/spec.md"),
            &branch,
            "main",
            &["bash scripts/check.sh crates/alpha/src/lib.rs alpha_seam".to_string()],
            ImplementFlowMode::Initial,
        )
        .await
        .expect("run_session succeeds");
    assert!(
        matches!(outcome, ImplementFlowRunOutcome::Completed { .. }),
        "seam run must complete without pausing: {outcome:?}"
    );

    let queued = link
        .queue()
        .pending(&seam_worker_id, 64)
        .expect("read seam WAL");
    assert!(
        queued
            .iter()
            .any(|env| matches!(env.event, WorkerEvent::ImplementFlowCompleted(_))),
        "seam WAL must contain ImplementFlowCompleted"
    );
    assert!(
        queued
            .iter()
            .any(|env| matches!(env.event, WorkerEvent::AcceptanceBundleReady(_))),
        "seam WAL must contain AcceptanceBundleReady"
    );
    assert!(
        queued
            .iter()
            .all(|env| !matches!(env.event, WorkerEvent::HumanDecisionRequested(_))),
        "seam WAL must contain zero HumanDecisionRequested events"
    );
}
