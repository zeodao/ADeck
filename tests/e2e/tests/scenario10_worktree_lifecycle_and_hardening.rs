//! Scenario 10 — ADR-0016 & ADR-0017 worktree lifecycle, grill context, reconnect & cancellation.
//!
//! Proven end-to-end against real `panel-hub`, real `solution-mcp`, real `panel-worker`, real L1
//! `pi-panel-bridge`, real Git, and `scripted-pi`:
//!
//! 1. Multi-project custom `worktrees_dir` outside `~/.panel` and non-`main` `target_branch =
//!    "develop"` with `ProjectSync` + `baseline_scanner::scan_branch(repo_root, "develop")`.
//! 2. Multi-project IPC sanitization (`PROJECT_2`, non-`projects[0]`): raw `repo2_root` and
//!    `worktrees_dir` paths passed into Stage 2.1 are resolved to `PROJECT_2`'s `Sanitizer` and
//!    normalized in-place to `<REPO_ROOT>` and `<WORKTREES_DIR>` with zero raw path leaks.
//! 3. Stage 2.1 `DomainDocDraft` carry-forward across Stage 2.3 compare + `/grill-with-docs` Q&A
//!    (`clarified_constraints` + compare prompt); `.scratch/<brief>/` materializes cleanly while
//!    `repo_root` stays untouched of domain doc edits alongside dirty tracked/untracked files.
//! 4. Concurrent Brief B Stage 2.1 snapshot under `worktrees_dir` sees Brief A's `.scratch/spec.md`
//!    (`> **Status:** In Progress`).
//! 5. Deterministic network sever/restore reconnect reconciles active Stage 3 sessions, asserts
//!    `ReconcileDirective { abort_session_ids: [], reenqueue_commands: [] }`, emits zero duplicate
//!    pause/recovery cards, and wakes Brief A in place via `DecisionReply`.
//! 6. Checked-out `develop` `LocalMerge` fails closed on dirty tracked/untracked edits, then merges
//!    cleanly when cleaned, updating working tree + index + `HEAD`, archiving `.pi/matt-implement/`,
//!    marking `.scratch/<brief>/spec.md` `Merged`, deleting branch & worktree, clearing
//!    `stage4-offered`, and rescanning `develop` baseline.
//! 7. Worker termination during Brief B Stage 3 (preserving on-disk worktrees without notifying Hub)
//!    -> reboot `Worker` -> `degraded_recovery` (`stage3_cold_resume` / `cancel_brief`) ->
//!    Cold Resume live -> `POST /api/v1/briefs/{id}/cancel` aborts live session, removes both
//!    `<brief>-integration` and child `pi-worktree-*`, prunes git worktrees, deletes
//!    `panel/<brief>/integration`, and marks `.scratch/<brief>/spec.md` `Cancelled` while leaving
//!    unrelated manual developer worktrees untouched.

use std::collections::BTreeMap;
use std::path::Path;

use panel_e2e::support::fixtures::{
    comparison_report, mcp_proposal, requirement_brief, sanitized_repo_facts, worker_proposal,
    DIAMOND_TICKETS,
};
use panel_e2e::support::pi_script::{
    read_records, AskHumanDecisionScript, BriefScript, CompareScript, ExploreScript,
    ImplementFlowScript, ImplementFlowTicketScript, PiScript, PromptRecord, SnapshotObservation,
    SpecQueryScript, SubmissionRecord,
};
use panel_e2e::support::repo::TempRepo;
use panel_e2e::support::stack::{open_cards_of_kind, wait_for, Stack, STEP_TIMEOUT};
use panel_protocol::{
    AdrDraft, DomainDocDraft, GlossaryEntryDraft, ReconcileDirective, CARD_OPTION_ACCEPT_AND_MERGE,
    CARD_OPTION_APPROVE_AND_FREEZE, CARD_OPTION_CANCEL_BRIEF, CARD_OPTION_CONTINUE_GRILL,
    CARD_OPTION_FINISH_GRILL, CARD_OPTION_STAGE3_COLD_RESUME,
};
use panel_worker::daemon::ProjectConfig;
use serde_json::json;

const BRIEF_A: &str = "b10a";
const BRIEF_B: &str = "b10b";
const BRIEF_C: &str = "b10c";
const ADR_FILENAME: &str = "0018-wt-test.md";

fn brief_writes(tag: &str) -> Vec<(String, String)> {
    DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, file, marker)| {
            let fn_body = if *file == "crates/delta/src/lib.rs" {
                format!(
                    "// {ticket_id} ({tag}): implemented on develop\n\
                     pub fn {marker}() -> u32 {{\n    10\n}}\n"
                )
            } else {
                format!(
                    "// {ticket_id} ({tag}): implemented on develop\n\
                     pub fn {marker}() -> u32 {{\n    1\n}}\n"
                )
            };
            (file.to_string(), fn_body)
        })
        .collect()
}

fn ledger_done() -> Vec<ImplementFlowTicketScript> {
    DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, _, _)| ImplementFlowTicketScript {
            ticket_id: ticket_id.to_string(),
            status: "done".to_string(),
            review_status: "passed".to_string(),
            notes: "verified".to_string(),
        })
        .collect()
}

fn sample_domain_doc_draft() -> DomainDocDraft {
    DomainDocDraft {
        glossary_updates: vec![GlossaryEntryDraft {
            term: "Custom Worktree Root".to_string(),
            definition: "Configured worktrees_dir isolating worker checkouts.".to_string(),
            section: Some("Worktrees".to_string()),
        }],
        adr_drafts: vec![AdrDraft {
            filename: ADR_FILENAME.to_string(),
            title: "ADR 0018 — Worktree Hardening".to_string(),
            status: "accepted".to_string(),
            context: "Stage 2 and Stage 3 checkouts must stay isolated under worktrees_dir."
                .to_string(),
            decision: "Isolate snapshots and integration worktrees outside repo_root.".to_string(),
            consequences: vec!["Developer working trees stay undisturbed.".to_string()],
        }],
    }
}

fn build_brief_script(
    project_id: &str,
    brief_id: &str,
    head_sha: &str,
    question: &str,
    cold_resume_hold_until: Option<String>,
    explore_domain_doc_draft: Option<DomainDocDraft>,
) -> BriefScript {
    let mut report = comparison_report(project_id, brief_id, head_sha);
    if explore_domain_doc_draft.is_none() {
        report.domain_doc_draft = Some(sample_domain_doc_draft());
    } else {
        // Prove Stage 2.1's `DomainDocDraft` carries forward when Stage 2.3 omits it.
        report.domain_doc_draft = None;
    }

    let mut proposal = worker_proposal();
    proposal.understanding = format!("Develop-scoped Stage 2 proposal for {brief_id}");

    BriefScript {
        head_commit_sha: head_sha.to_string(),
        integration_branch: format!("panel/{brief_id}/integration"),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(project_id, head_sha))
                .expect("facts serialize"),
            worker_proposal: serde_json::to_value(proposal).expect("proposal serialize"),
            poison: None,
            domain_doc_draft: explore_domain_doc_draft
                .map(|draft| serde_json::to_value(draft).expect("draft serialize")),
            hold_until: None,
        },
        compare: CompareScript {
            report: serde_json::to_value(report).expect("report serialize"),
            poison: None,
        },
        spec_query: SpecQueryScript::default(),
        tickets: BTreeMap::new(),
        implement_flow: ImplementFlowScript {
            writes: brief_writes(brief_id),
            commit_message: format!("{brief_id}: implement on develop"),
            ledger_tickets: ledger_done(),
            events_lines: vec![json!({"event": "ticket_done", "brief": brief_id})],
            ask_human_decision: Some(AskHumanDecisionScript {
                question: question.to_string(),
                options: vec!["keep_strict".to_string(), "relax_guard".to_string()],
                recommended_option: "keep_strict".to_string(),
                context: format!("Decision pause for {brief_id} on develop"),
            }),
            silent_pause_notes: None,
            await_steer_feedback: false,
            cold_resume_hold_until,
            rework_writes: Vec::new(),
            rework_commit_message: String::new(),
        },
    }
}

async fn finish_grill_and_freeze(stack: &Stack, brief_id: &str, note: Option<(&str, &str)>) {
    wait_for(
        &format!("stage2_grill card for {brief_id}"),
        STEP_TIMEOUT,
        || async {
            find_card_for(stack, brief_id, "stage2_grill")
                .await
                .is_some()
        },
    )
    .await;

    if let Some((cont_note, fin_note)) = note {
        let g1 = find_card_for(stack, brief_id, "stage2_grill")
            .await
            .expect("first grill card");
        let (st, res) = stack
            .commander
            .post(
                &format!("/api/v1/attention-inbox/{g1}/resolve"),
                json!({
                    "chosen_option_id": CARD_OPTION_CONTINUE_GRILL,
                    "note": cont_note,
                }),
            )
            .await;
        assert!(
            (200..300).contains(&st),
            "continue_grill {brief_id}: {st} {res}"
        );

        wait_for(
            &format!("second stage2_grill card for {brief_id}"),
            STEP_TIMEOUT,
            || async {
                let inbox = stack.commander.inbox().await;
                inbox["cards"]
                    .as_array()
                    .map(|arr| {
                        arr.iter().any(|c| {
                            c["kind"] == "stage2_grill"
                                && c["brief_id"] == brief_id
                                && c["card_id"].as_str() != Some(g1.as_str())
                        })
                    })
                    .unwrap_or(false)
            },
        )
        .await;
        let g2 = stack.commander.inbox().await["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|c| {
                c["kind"] == "stage2_grill"
                    && c["brief_id"] == brief_id
                    && c["card_id"].as_str() != Some(g1.as_str())
            })
            .and_then(|c| c["card_id"].as_str())
            .map(str::to_string)
            .expect("second grill card");
        let (st, res) = stack
            .commander
            .post(
                &format!("/api/v1/attention-inbox/{g2}/resolve"),
                json!({
                    "chosen_option_id": CARD_OPTION_FINISH_GRILL,
                    "note": fin_note,
                }),
            )
            .await;
        assert!(
            (200..300).contains(&st),
            "finish_grill {brief_id}: {st} {res}"
        );
    } else {
        let g = find_card_for(stack, brief_id, "stage2_grill")
            .await
            .expect("grill card");
        let (st, res) = stack
            .commander
            .post(
                &format!("/api/v1/attention-inbox/{g}/resolve"),
                json!({ "chosen_option_id": CARD_OPTION_FINISH_GRILL }),
            )
            .await;
        assert!(
            (200..300).contains(&st),
            "finish_grill {brief_id}: {st} {res}"
        );
    }

    wait_for(
        &format!("stage2_spec_gate card for {brief_id}"),
        STEP_TIMEOUT,
        || async {
            if find_card_for(stack, brief_id, "stage2_spec_gate")
                .await
                .is_some()
            {
                return true;
            }
            if find_card_for(stack, brief_id, "degraded_recovery")
                .await
                .is_some()
            {
                let subs: Vec<serde_json::Value> =
                    read_records(&stack.agent_state(), "submissions");
                let inbox = stack.commander.inbox().await;
                panic!(
                    "Stage 2 degraded while waiting for {brief_id} stage2_spec_gate.\n\
                     inbox: {inbox}\nsubmissions: {subs:#?}"
                );
            }
            false
        },
    )
    .await;
    let gate_id = find_card_for(stack, brief_id, "stage2_spec_gate")
        .await
        .expect("stage2_spec_gate card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{gate_id}/resolve"),
            json!({
                "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                "open_question_answers": [{
                    "question_id": "q-delta-module",
                    "answer": "yes, add crates/delta"
                }]
            }),
        )
        .await;
    assert!((200..300).contains(&st), "freeze {brief_id}: {st} {res}");
}

async fn find_card_for(stack: &Stack, brief_id: &str, kind: &str) -> Option<String> {
    let inbox = stack.commander.inbox().await;
    inbox["cards"].as_array().and_then(|arr| {
        arr.iter()
            .find(|c| c["kind"] == kind && c["brief_id"] == brief_id)
            .and_then(|c| c["card_id"].as_str())
            .map(str::to_string)
    })
}

fn assert_no_sensitive_paths(stack: &Stack, forbidden_roots: &[&str]) {
    for rec in stack.hub.tap.records() {
        for root in forbidden_roots {
            assert!(
                !rec.body.contains(root),
                "raw local path `{root}` leaked to Hub on {}: {}",
                rec.path,
                rec.body
            );
        }
    }
    for body in stack.mcp.tap.bodies_for("/mcp") {
        for root in forbidden_roots {
            assert!(
                !body.contains(root),
                "raw local path `{root}` leaked to MCP: {body}"
            );
        }
    }
}

fn integration_dir(custom_wt: &Path, project_id: &str, brief_id: &str) -> std::path::PathBuf {
    custom_wt
        .join(project_id)
        .join(format!("{brief_id}-integration"))
}

#[ignore = "Suspended by ADR-0020: tests retired Stage2ReadOnlyWorktree / McpSolving / submit_stage2_* flow; see scenario13"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worktree_lifecycle_reconnect_and_cancel_hardening() {
    let mut stack = Stack::boot(mcp_proposal()).await;
    let main_head = stack.repo.head_sha();

    // Put repo1 onto `develop` ahead of `main`, with dirty tracked & untracked local files.
    stack.repo.git(&["checkout", "--quiet", "-b", "develop"]);
    stack.repo.write(".gitignore", ".scratch/\n.pi/\n");
    stack.repo.write(
        "crates/alpha/src/develop_only.rs",
        "// develop_only_marker\npub fn dev_only() -> u32 { 7 }\n",
    );
    let develop_head = stack.repo.commit_all("develop branch baseline");
    assert_ne!(develop_head, main_head);
    stack
        .repo
        .write("README.md", "# dirty tracked edit on develop\n");
    stack
        .repo
        .write("wip.rs", "// uncommitted untracked work on develop\n");

    // Second bound project (`PROJECT_2`, non-`projects[0]`) for multi-project IPC sanitization check.
    let repo2 = TempRepo::init();
    let repo2_head = repo2.head_sha();
    let (st, proj2_res) = stack
        .commander
        .post(
            "/api/v1/projects",
            json!({ "name": "panel-e2e-secondary", "worker_id": stack.hub.worker_id }),
        )
        .await;
    assert!(
        (200..300).contains(&st),
        "create secondary project: {st} {proj2_res}"
    );
    let project_2 = proj2_res["project_id"]
        .as_str()
        .expect("project_2 id")
        .to_string();

    let custom_wt = stack.repo.temp_dir().join("custom-worktrees");
    std::fs::create_dir_all(&custom_wt).expect("create custom worktrees dir");
    let manual_dev_wt = custom_wt.join("manual-dev-wt");
    stack.repo.git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "manual-dev",
        &manual_dev_wt.display().to_string(),
        "develop",
    ]);

    let mut cfg = stack.worker_config();
    cfg.worktrees_dir = Some(custom_wt.clone());
    cfg.target_branch = "develop".to_string();
    cfg.projects[0].target_branch = "develop".to_string();
    cfg.projects.push(ProjectConfig {
        project_id: project_2.clone(),
        name: "panel-e2e-secondary".to_string(),
        repo_root: repo2.root().to_path_buf(),
        target_branch: "main".to_string(),
        acceptance_cmds: vec![
            "bash scripts/check.sh crates/delta/src/lib.rs delta_feature".to_string(),
        ],
        sandbox_writable_paths: Vec::new(),
        max_acceptance_fix_attempts: None,
    });

    let cold_resume_hold = stack.repo.temp_dir().join("brief-b-cold-resume.hold");
    let mut briefs = BTreeMap::new();
    briefs.insert(
        BRIEF_A.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_A,
            &develop_head,
            "Brief A strict develop decision?",
            None,
            Some(sample_domain_doc_draft()),
        ),
    );
    briefs.insert(
        BRIEF_B.to_string(),
        build_brief_script(
            &stack.project_id,
            BRIEF_B,
            &develop_head,
            "Brief B parked Stage 3 decision?",
            Some(cold_resume_hold.display().to_string()),
            None,
        ),
    );

    // Brief C runs on `project_2` (second configured project) with raw `repo2` & `custom_wt` paths
    // to prove `LocalIpcServer::sanitizer_for_session` picks the matching project's Sanitizer.
    let mut c_facts = sanitized_repo_facts(&project_2, &repo2_head);
    c_facts.public_contracts[0].path = repo2
        .root()
        .join("crates/alpha/src/lib.rs")
        .display()
        .to_string();
    let mut c_proposal = worker_proposal();
    c_proposal.understanding = format!(
        "Sanitize {} and {}",
        repo2.root().display(),
        custom_wt.join("probe-subdir").display()
    );
    briefs.insert(
        BRIEF_C.to_string(),
        BriefScript {
            head_commit_sha: repo2_head.clone(),
            integration_branch: format!("panel/{BRIEF_C}/integration"),
            explore: ExploreScript {
                repo_facts: serde_json::to_value(c_facts).expect("facts serialize"),
                worker_proposal: serde_json::to_value(c_proposal).expect("proposal serialize"),
                poison: None,
                domain_doc_draft: None,
                hold_until: None,
            },
            compare: CompareScript {
                report: serde_json::to_value(comparison_report(&project_2, BRIEF_C, &repo2_head))
                    .expect("report serialize"),
                poison: None,
            },
            spec_query: SpecQueryScript::default(),
            tickets: BTreeMap::new(),
            implement_flow: ImplementFlowScript::default(),
        },
    );

    stack.write_script(PiScript {
        repo_root: stack.repo.root().to_path_buf(),
        brief_id: String::new(),
        head_commit_sha: develop_head.clone(),
        integration_branch: String::new(),
        explore: ExploreScript::default(),
        compare: CompareScript::default(),
        spec_query: SpecQueryScript::default(),
        tickets: BTreeMap::new(),
        implement_flow: ImplementFlowScript::default(),
        briefs,
        bridge_cli: None,
        gate_cli: None,
    });

    stack.start_worker_with(cfg.clone()).await;

    // 1. ProjectSync + baseline_scanner::scan_branch on both projects.
    wait_for(
        "develop and secondary baselines synced to Hub",
        STEP_TIMEOUT,
        || async {
            let (st1, d1) = stack
                .commander
                .get(&format!("/api/v1/projects/{}", stack.project_id))
                .await;
            let (st2, d2) = stack
                .commander
                .get(&format!("/api/v1/projects/{project_2}"))
                .await;
            st1 == 200
                && st2 == 200
                && d1["project"]["default_target_branch"].as_str() == Some("develop")
                && d1["project"]["baseline_commit_sha"].as_str() == Some(develop_head.as_str())
                && d2["project"]["baseline_commit_sha"].as_str() == Some(repo2_head.as_str())
        },
    )
    .await;

    // 2. Multi-project IPC sanitization on PROJECT_2 (`BRIEF_C`).
    let (st, created_c) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{project_2}/briefs"),
            json!({
                "brief": requirement_brief(&project_2, BRIEF_C),
                "head_commit_sha": repo2_head,
            }),
        )
        .await;
    assert!((200..300).contains(&st), "create brief C: {st} {created_c}");

    wait_for(
        "PROJECT_2 Stage 2.1 exploration sanitized and uploaded to Hub",
        STEP_TIMEOUT,
        || async {
            let subs: Vec<SubmissionRecord> = read_records(&stack.agent_state(), "submissions");
            let sub_ok = subs.iter().any(|s| {
                s.session_id == format!("stage2-explore-{BRIEF_C}-r1")
                    && s.status == 200
                    && s.body["response"]["data"]["scrubbed_repo_facts"]["public_contracts"][0]
                        ["path"]
                        .as_str()
                        == Some("<REPO_ROOT>/crates/alpha/src/lib.rs")
                    && s.body["response"]["data"]["scrubbed_worker_proposal"]["understanding"]
                        .as_str()
                        .is_some_and(|u| {
                            u.contains("<REPO_ROOT>") && u.contains("<WORKTREES_DIR>/probe-subdir")
                        })
            });
            let hub_ok = stack.hub.tap.records().iter().any(|r| {
                r.body.contains("stage2_explore_completed")
                    && r.body.contains(BRIEF_C)
                    && r.body.contains("<REPO_ROOT>/crates/alpha/src/lib.rs")
                    && r.body.contains("<WORKTREES_DIR>/probe-subdir")
            });
            sub_ok && hub_ok
        },
    )
    .await;

    let (st, cancel_c) = stack
        .commander
        .post(&format!("/api/v1/briefs/{BRIEF_C}/cancel"), json!({}))
        .await;
    assert!((200..300).contains(&st), "cancel brief C: {st} {cancel_c}");
    wait_for("Brief C cancelled cleanly", STEP_TIMEOUT, || async {
        stack.commander.brief(BRIEF_C).await["brief"]["stage"] == "cancelled"
    })
    .await;

    // 3. Brief A Stage 2 (/grill-with-docs -> MCP clarified_constraints -> 2.1 DomainDocDraft carry-forward -> Freeze).
    let (st, created_a) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({
                "brief": requirement_brief(&stack.project_id, BRIEF_A),
                "head_commit_sha": develop_head,
            }),
        )
        .await;
    assert!((200..300).contains(&st), "create brief A: {st} {created_a}");

    finish_grill_and_freeze(
        &stack,
        BRIEF_A,
        Some((
            "Enforce clean develop checkout before LocalMerge",
            "Confirm custom worktrees_dir isolation",
        )),
    )
    .await;

    let mcp_bodies = stack.mcp.tap.bodies_for("/mcp");
    let mcp_call = mcp_bodies
        .iter()
        .find(|b| b.contains("clarified_constraints"))
        .expect("solution-mcp received clarified_constraints");
    assert!(
        mcp_call.contains("Enforce clean develop checkout before LocalMerge")
            && mcp_call.contains("Confirm custom worktrees_dir isolation"),
        "clarified_constraints must carry both Commander grill notes: {mcp_call}"
    );
    let prompts: Vec<PromptRecord> = read_records(&stack.agent_state(), "prompts");
    assert!(
        prompts.iter().any(|p| {
            p.profile == "stage2_compare"
                && p.message
                    .contains("Enforce clean develop checkout before LocalMerge")
        }),
        "Stage 2.3 compare prompt must include Commander grill clarifications"
    );
    assert!(
        !stack
            .repo
            .root()
            .join("docs")
            .join("adr")
            .join(ADR_FILENAME)
            .exists(),
        "repo_root must stay clean of ADR during Stage 2"
    );
    assert_eq!(
        stack.repo.git(&["diff", "--name-only"]),
        "README.md",
        "Stage 2 materialization must not modify tracked GLOSSARY.md or docs/adr/"
    );
    assert!(
        stack
            .repo
            .root()
            .join(".scratch")
            .join(BRIEF_A)
            .join("domain-doc-draft.md")
            .exists(),
        ".scratch/{BRIEF_A}/domain-doc-draft.md must exist from Stage 2.1 carry-forward"
    );

    wait_for(
        "Brief A parked on stage3_blocked_question",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_A, "stage3_blocked_question")
                .await
                .is_some()
        },
    )
    .await;
    assert!(
        open_cards_of_kind(&stack, "pre_flight_dirty_tree")
            .await
            .is_empty(),
        "dirty repo_root must never trigger PreFlightDirtyTree under ADR-0016"
    );
    assert_eq!(
        stack.repo.git(&["symbolic-ref", "--short", "HEAD"]),
        "develop",
        "repo_root HEAD must remain on develop during Stage 3"
    );
    let brief_a_int = integration_dir(&custom_wt, &stack.project_id, BRIEF_A);
    assert!(
        brief_a_int.exists(),
        "Brief A integration worktree must sit under custom_wt: {}",
        brief_a_int.display()
    );
    assert!(
        brief_a_int
            .join("docs")
            .join("adr")
            .join(ADR_FILENAME)
            .exists(),
        "Stage 2.1 DomainDocDraft must be committed inside Brief A integration worktree"
    );
    assert!(
        stack.repo.root().join("wip.rs").exists(),
        "uncommitted wip.rs must stay untouched in repo_root"
    );

    // 4. Freeze Brief B concurrently: verify Stage 2.1 snapshot under custom_wt sees Brief A's spec.
    let (st, created_b) = stack
        .commander
        .post(
            &format!("/api/v1/projects/{}/briefs", stack.project_id),
            json!({
                "brief": requirement_brief(&stack.project_id, BRIEF_B),
                "head_commit_sha": develop_head,
            }),
        )
        .await;
    assert!((200..300).contains(&st), "create brief B: {st} {created_b}");

    finish_grill_and_freeze(&stack, BRIEF_B, None).await;
    wait_for(
        "Brief B parked on stage3_blocked_question",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_B, "stage3_blocked_question")
                .await
                .is_some()
        },
    )
    .await;

    let custom_wt_str = custom_wt.to_string_lossy().to_string();
    let repo1_str = stack.repo.root().to_string_lossy().to_string();
    let repo2_str = repo2.root().to_string_lossy().to_string();
    let snapshots: Vec<SnapshotObservation> = read_records(&stack.agent_state(), "snapshots");
    let saw_scratch_in_custom_wt = snapshots.iter().any(|obs| {
        obs.cwd.starts_with(&custom_wt_str)
            && !obs.writable
            && !obs.inside_repo_root
            && obs
                .scratch_specs
                .get(BRIEF_A)
                .map(|s| s.contains("> **Status:** In Progress"))
                .unwrap_or(false)
    });
    assert!(
        saw_scratch_in_custom_wt,
        "Brief B Stage 2.1 snapshot in custom_wt must observe Brief A's .scratch/spec.md: {snapshots:?}"
    );
    assert_no_sensitive_paths(&stack, &[&repo1_str, &repo2_str, &custom_wt_str]);

    // 5. Deterministic reconnect reconcile while both Stage 3 sessions are live.
    let tap_before_sever = stack.hub.tap.len();
    let reconciles_before = stack
        .hub
        .tap
        .responses_for("/api/v1/worker/reconcile")
        .len();
    let refused_before = stack.gate.refused_while_severed();
    stack.gate.sever();
    wait_for("Worker observes severed Hub path", STEP_TIMEOUT, || async {
        stack.gate.refused_while_severed() > refused_before
    })
    .await;
    stack.gate.restore();

    wait_for(
        "reconnect /api/v1/worker/reconcile response processed",
        STEP_TIMEOUT,
        || async {
            stack
                .hub
                .tap
                .responses_for("/api/v1/worker/reconcile")
                .len()
                > reconciles_before
        },
    )
    .await;
    let tap_after = stack.hub.tap.records();
    let rec = tap_after[tap_before_sever..]
        .iter()
        .find(|r| r.path == "/api/v1/worker/reconcile")
        .expect("reconcile request captured");
    let rec_json: serde_json::Value = serde_json::from_str(&rec.body).expect("reconcile json");
    assert_eq!(
        rec_json["active_sessions"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0),
        2,
        "reconnect must report both live Stage 3 sessions: {rec_json}"
    );
    let rec_resps = stack.hub.tap.responses_for("/api/v1/worker/reconcile");
    let directive: ReconcileDirective =
        serde_json::from_str(&rec_resps.last().expect("reconcile response").body)
            .expect("ReconcileDirective parses");
    assert!(
        directive.abort_session_ids.is_empty(),
        "live Stage 3 reconnect must leave abort_session_ids empty: {directive:?}"
    );
    assert!(
        directive.reenqueue_commands.is_empty(),
        "live Stage 3 reconnect must not re-enqueue running sessions: {directive:?}"
    );
    assert!(
        open_cards_of_kind(&stack, "degraded_recovery")
            .await
            .is_empty(),
        "live Stage 3 reconnect must not emit degraded_recovery"
    );

    // Wake Brief A in place via DecisionReply -> completes Stage 3 without Cold Resume or duplicate card.
    let prompts_before_reply = read_records::<PromptRecord>(&stack.agent_state(), "prompts").len();
    let a_q = find_card_for(&stack, BRIEF_A, "stage3_blocked_question")
        .await
        .expect("Brief A question card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{a_q}/resolve"),
            json!({ "chosen_option_id": "keep_strict" }),
        )
        .await;
    assert!((200..300).contains(&st), "reply Brief A: {st} {res}");

    wait_for("Brief A reaches stage4_sign_off", STEP_TIMEOUT, || async {
        find_card_for(&stack, BRIEF_A, "stage4_sign_off")
            .await
            .is_some()
    })
    .await;
    assert!(
        find_card_for(&stack, BRIEF_A, "stage3_blocked_question")
            .await
            .is_none(),
        "Brief A must not emit a duplicate fallback stage3_blocked_question card"
    );
    let post_reply_prompts: Vec<PromptRecord> = read_records(&stack.agent_state(), "prompts");
    assert!(
        !post_reply_prompts[prompts_before_reply..]
            .iter()
            .any(|p| p.session_id == format!("implement-flow-{BRIEF_A}")
                && p.message.contains("Cold Resume")),
        "Brief A must wake in place rather than Cold Resuming"
    );

    // 6. Dirty checked-out `develop` (tracked `README.md` + untracked `wip.rs`) refuses LocalMerge cleanly.
    let s4_card_dirty = find_card_for(&stack, BRIEF_A, "stage4_sign_off")
        .await
        .expect("Stage 4 sign-off card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{s4_card_dirty}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!(
        (200..300).contains(&st),
        "dirty LocalMerge trigger: {st} {res}"
    );

    wait_for(
        "dirty target checkout refusal reopened stage4_sign_off",
        STEP_TIMEOUT,
        || async {
            let saw_fail = stack
                .hub
                .tap
                .records()
                .iter()
                .any(|r| r.body.contains("acceptance_finalize_failed"));
            let reopened = find_card_for(&stack, BRIEF_A, "stage4_sign_off").await;
            saw_fail && reopened.as_deref().is_some_and(|id| id != s4_card_dirty)
        },
    )
    .await;
    assert_eq!(
        stack.repo.head_sha(),
        develop_head,
        "dirty merge must not advance develop"
    );
    assert!(
        stack.repo.root().join("wip.rs").exists()
            && stack.repo.read("README.md").contains("dirty tracked edit"),
        "dirty tracked and untracked files must remain intact"
    );

    // Clean both tracked and untracked changes on develop -> LocalMerge lands cleanly.
    stack.repo.git(&["checkout", "--", "README.md"]);
    std::fs::remove_file(stack.repo.root().join("wip.rs")).expect("remove wip.rs");
    let s4_card_clean = find_card_for(&stack, BRIEF_A, "stage4_sign_off")
        .await
        .expect("reopened Stage 4 card");
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{s4_card_clean}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!((200..300).contains(&st), "clean LocalMerge: {st} {res}");

    wait_for(
        "Brief A merged, torn down, and baseline rescanned",
        STEP_TIMEOUT,
        || async {
            let brief = stack.commander.brief(BRIEF_A).await;
            let (_, proj) = stack
                .commander
                .get(&format!("/api/v1/projects/{}", stack.project_id))
                .await;
            let new_sha = proj["project"]["baseline_commit_sha"]
                .as_str()
                .unwrap_or_default();
            let dev_head_now = stack.repo.git(&["rev-parse", "refs/heads/develop"]);
            brief["brief"]["stage"] == "accept"
                && !brief_a_int.exists()
                && dev_head_now != develop_head
                && new_sha == dev_head_now
        },
    )
    .await;

    assert_eq!(
        stack.repo.git(&["status", "--porcelain"]),
        "",
        "develop repo_root clean after merge"
    );
    assert!(stack
        .repo
        .read("crates/delta/src/lib.rs")
        .contains("delta_feature"));
    assert!(stack
        .repo
        .root()
        .join("docs")
        .join("adr")
        .join(ADR_FILENAME)
        .exists());
    assert!(
        !brief_a_int.exists(),
        "Brief A integration worktree removed"
    );
    assert_eq!(
        stack
            .repo
            .git(&["branch", "--list", &format!("panel/{BRIEF_A}/integration")]),
        "",
        "Brief A integration branch deleted after LocalMerge"
    );
    assert!(
        std::fs::read_to_string(
            stack
                .repo
                .root()
                .join(".scratch")
                .join(BRIEF_A)
                .join("spec.md")
        )
        .unwrap_or_default()
        .contains("> **Status:** Merged"),
        ".scratch/{BRIEF_A}/spec.md must be marked Merged"
    );
    assert!(
        stack
            .repo
            .root()
            .join(".pi")
            .join("matt-implement")
            .join(BRIEF_A)
            .exists(),
        ".pi/matt-implement/{BRIEF_A} must be archived to repo_root"
    );
    assert!(
        !cfg.panel_dir
            .join("state")
            .join(&stack.project_id)
            .join(BRIEF_A)
            .join("stage4-offered")
            .exists(),
        "stage4-offered marker cleared on teardown"
    );
    assert!(
        manual_dev_wt.exists(),
        "unrelated manual worktree must survive Brief A teardown"
    );

    // 7. Brief B reboot recovery -> Cold Resume -> CancelBrief removes child `pi-worktree-*` & integration.
    let brief_b_int = integration_dir(&custom_wt, &stack.project_id, BRIEF_B);
    let sub_wt = custom_wt.join("pi-worktree-b10b-sub1");
    stack.repo.git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "b10b-sub1",
        &sub_wt.display().to_string(),
        "develop",
    ]);
    let b_flow_dir = brief_b_int.join(".pi").join("matt-implement").join(BRIEF_B);
    std::fs::create_dir_all(&b_flow_dir).expect("create b flow dir");
    std::fs::write(
        b_flow_dir.join("events.jsonl"),
        format!("{{\"worktree\":\"{}\"}}\n", sub_wt.display()),
    )
    .expect("write events.jsonl");

    // Terminate the current Worker cleanly locally without informing the Hub of brief completion.
    stack.take_worker().expect("running worker").stop().await;
    stack.start_worker_with(cfg).await;

    wait_for(
        "Brief B degraded_recovery card after reboot",
        STEP_TIMEOUT,
        || async {
            find_card_for(&stack, BRIEF_B, "degraded_recovery")
                .await
                .is_some()
        },
    )
    .await;
    let inbox_rec = stack.commander.inbox().await;
    let rec_card = inbox_rec["cards"]
        .as_array()
        .expect("cards")
        .iter()
        .find(|c| c["kind"] == "degraded_recovery" && c["brief_id"] == BRIEF_B)
        .expect("Brief B recovery card");
    let option_ids: Vec<&str> = rec_card["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|o| o["option_id"].as_str())
        .collect();
    assert!(
        option_ids.contains(&CARD_OPTION_STAGE3_COLD_RESUME)
            && option_ids.contains(&CARD_OPTION_CANCEL_BRIEF),
        "degraded_recovery must offer cold resume & cancel: {option_ids:?}"
    );
    let rec_card_id = rec_card["card_id"].as_str().expect("card_id").to_string();

    let cold_prompts_before = read_records::<PromptRecord>(&stack.agent_state(), "prompts")
        .into_iter()
        .filter(|p| p.profile == "implement_flow_orchestrator" && p.message.contains("Cold Resume"))
        .count();
    let (st, res) = stack
        .commander
        .post(
            &format!("/api/v1/attention-inbox/{rec_card_id}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_STAGE3_COLD_RESUME }),
        )
        .await;
    assert!((200..300).contains(&st), "cold resume resolve: {st} {res}");

    wait_for(
        "Cold Resume Stage 3 session started",
        STEP_TIMEOUT,
        || async {
            read_records::<PromptRecord>(&stack.agent_state(), "prompts")
                .into_iter()
                .filter(|p| {
                    p.profile == "implement_flow_orchestrator" && p.message.contains("Cold Resume")
                })
                .count()
                > cold_prompts_before
        },
    )
    .await;

    let (st, cancel_res) = stack
        .commander
        .post(&format!("/api/v1/briefs/{BRIEF_B}/cancel"), json!({}))
        .await;
    assert!(
        (200..300).contains(&st),
        "POST cancel brief B: {st} {cancel_res}"
    );

    wait_for(
        "Brief B cancelled, active session aborted, and worktrees pruned",
        STEP_TIMEOUT,
        || async {
            let b_detail = stack.commander.brief(BRIEF_B).await;
            let open_empty = b_detail["open_cards"]
                .as_array()
                .is_some_and(|cards| cards.is_empty());
            let (_, sess_res) = stack.commander.get("/api/v1/sessions").await;
            let b_session_gone = sess_res["sessions"].as_array().is_some_and(|list| {
                !list
                    .iter()
                    .any(|s| s["session_id"] == format!("implement-flow-{BRIEF_B}"))
            });
            b_detail["brief"]["stage"] == "cancelled"
                && open_empty
                && b_session_gone
                && !brief_b_int.exists()
                && !sub_wt.exists()
        },
    )
    .await;

    let worktrees_out = stack.repo.git(&["worktree", "list", "--porcelain"]);
    assert!(
        !worktrees_out.contains(&brief_b_int.display().to_string())
            && !worktrees_out.contains("pi-worktree-b10b-sub1"),
        "Cancelled brief worktrees must be removed & pruned:\n{worktrees_out}"
    );
    assert_eq!(
        stack
            .repo
            .git(&["branch", "--list", &format!("panel/{BRIEF_B}/integration")]),
        "",
        "Brief B integration branch ref must be deleted on CancelBrief"
    );
    assert!(
        std::fs::read_to_string(
            stack
                .repo
                .root()
                .join(".scratch")
                .join(BRIEF_B)
                .join("spec.md")
        )
        .unwrap_or_default()
        .contains("> **Status:** Cancelled"),
        ".scratch/{BRIEF_B}/spec.md must be marked Cancelled"
    );
    assert!(
        manual_dev_wt.exists(),
        "unrelated manual worktree must survive CancelBrief"
    );

    let _ = std::fs::write(&cold_resume_hold, "release");
    if let Some(worker) = stack.take_worker() {
        worker.stop().await;
    }
}
