//! Scenario 7 — multi-project `worker.toml` auto-sync, concurrent multi-briefs, Stage 2
//! degradation, and Stage 4 conflict recovery via `Accept & Tag` (ADR-0011).
//!
//! Proven here over the real Hub, real `solution-mcp`, real Worker (`Daemon::run` loaded from a
//! real `worker.toml`), and `scripted-pi`:
//!
//! 1. One `panel-worker` boots from `worker.toml` managing **two** temporary Git repositories and
//!    auto-registers both via `ProjectSync` with zero local `repo_root` bytes on the Hub wire.
//! 2. Brief #1 and Brief #2 run concurrently on repo 1:
//!    - Brief #2 hits a `solution-mcp` failure -> `FailedDegraded` recovery card ->
//!      `degrade_to_single_proposal` -> `stage2_spec_gate` (omitting `refine_mcp_solution`) ->
//!      `approve_and_freeze`.
//!    - Brief #1 completes Dual-Proposal Stage 2 -> `approve_and_freeze`, lands Stage 3, and
//!      merges into `main` via `accept_and_merge`.
//! 3. Brief #2 lands Stage 3 on the old `main` base modifying the same file (`crates/alpha/src/lib.rs`);
//!    its `accept_and_merge` fails closed with a `stage4_sign_off` recovery card, and then
//!    succeeds via `accept_and_tag`.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use panel_e2e::support::fixtures::{
    comparison_report, mcp_proposal, requirement_brief, sanitized_repo_facts, worker_proposal,
};
use panel_e2e::support::gate::TcpGate;
use panel_e2e::support::hub::HubServer;
use panel_e2e::support::mcp::McpStand;
use panel_e2e::support::pi_script::{
    BriefScript, CompareScript, ExploreScript, ImplementFlowScript, ImplementFlowTicketScript,
    PiScript, TicketScript, SCRIPT_FILE_NAME, STATE_DIR_ENV, STATE_DIR_NAME,
};
use panel_e2e::support::repo::TempRepo;
use panel_e2e::support::stack::{wait_for, NODE_TOKEN, STEP_TIMEOUT, WORKER_NAME};
use panel_e2e::support::worker::Worker;
use panel_protocol::{
    ProposalBody, TicketDAGDraft, TicketDraftItem, CARD_OPTION_ACCEPT_AND_MERGE,
    CARD_OPTION_ACCEPT_AND_TAG, CARD_OPTION_APPROVE_AND_FREEZE,
    CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL, CARD_OPTION_FINISH_GRILL,
    CARD_OPTION_REFINE_MCP_SOLUTION,
};
use panel_worker::DaemonConfig;
use serde_json::json;
use solution_mcp::{BackendError, McpProposal, McpSolutionInput, ProposalSource, SolutionBackend};

const PROJECT_1: &str = "project_00e2e00000000001";
const PROJECT_2: &str = "project_00e2e00000000002";
const BRIEF_1: &str = "brief-c1";
const BRIEF_2: &str = "brief-c2";

struct SelectiveMcpBackend {
    proposal: ProposalBody,
    fail_brief_id: String,
}

impl SolutionBackend for SelectiveMcpBackend {
    fn generate_proposal<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        input: &'life1 McpSolutionInput,
        _schema_error_feedback: Option<&'life2 str>,
    ) -> Pin<Box<dyn Future<Output = Result<String, BackendError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if input.brief.brief_id == self.fail_brief_id {
                return Err(BackendError::Failed(
                    "simulated solution-mcp outage for degraded brief".to_string(),
                ));
            }
            let wrapped = McpProposal {
                source: ProposalSource::SolutionMcp,
                body: self.proposal.clone(),
            };
            serde_json::to_string(&wrapped).map_err(|err| BackendError::Failed(err.to_string()))
        })
    }
}

fn single_ticket_report(
    project_id: &str,
    brief_id: &str,
    head: &str,
    marker: &str,
    degraded: bool,
) -> serde_json::Value {
    let mut report = comparison_report(project_id, brief_id, head);
    if degraded {
        report.degraded_single_proposal = true;
        report.mcp_proposal = None;
        report.reality_checks.clear();
        report.mcp_steelman_strengths.clear();
        report.rejected_from_mcp.clear();
    }
    report.execution_plan = TicketDAGDraft {
        brief_id: brief_id.to_string(),
        tickets: vec![TicketDraftItem {
            ticket_id: "T1".to_string(),
            title: format!("Alpha update for {brief_id}"),
            objective: format!("Update crates/alpha/src/lib.rs with {marker}."),
            depends_on: Vec::new(),
            owned_paths: vec!["crates/alpha/src/**".to_string()],
            shared_readonly_paths: vec!["scripts/check.sh".to_string()],
            acceptance_criteria: vec![format!("{marker} exists in crates/alpha/src/lib.rs")],
            verify_cmds: vec![format!(
                "bash scripts/check.sh crates/alpha/src/lib.rs {marker}"
            )],
        }],
    };
    serde_json::to_value(report).expect("report serialises")
}

fn brief_script(
    project_id: &str,
    brief_id: &str,
    head: &str,
    marker: &str,
    degraded: bool,
) -> BriefScript {
    let alpha_content = format!("pub fn alpha_base() -> u32 {{\n    // {marker}\n    1\n}}\n");
    let mut tickets = BTreeMap::new();
    tickets.insert(
        "T1".to_string(),
        TicketScript {
            writes: vec![("crates/alpha/src/lib.rs".to_string(), alpha_content.clone())],
            commit_message: format!("feat(alpha): {marker}"),
            ..TicketScript::default()
        },
    );
    BriefScript {
        head_commit_sha: head.to_string(),
        integration_branch: format!("panel/{brief_id}/integration"),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(brief_id, head))
                .expect("facts serialise"),
            worker_proposal: serde_json::to_value(worker_proposal()).expect("proposal serialises"),
            poison: None,
            domain_doc_draft: None,
            hold_until: None,
        },
        compare: CompareScript {
            report: single_ticket_report(project_id, brief_id, head, marker, degraded),
            poison: None,
        },
        implement_flow: ImplementFlowScript {
            writes: vec![("crates/alpha/src/lib.rs".to_string(), alpha_content)],
            commit_message: format!("feat(alpha): {marker}"),
            ledger_tickets: vec![ImplementFlowTicketScript {
                ticket_id: "T1".to_string(),
                status: "done".to_string(),
                review_status: "passed".to_string(),
                notes: marker.to_string(),
            }],
            ..ImplementFlowScript::default()
        },
        tickets,
        ..BriefScript::default()
    }
}

fn pi_binary() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_scripted-pi") {
        return std::path::PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("test binary");
    exe.parent()
        .and_then(std::path::Path::parent)
        .map(|profile| profile.join("scripted-pi"))
        .expect("profile dir")
}

fn bridge_entry() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("web")
        .join("bridge")
        .join("submit_stage2.ts")
}

fn gate_entry() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("web")
        .join("bridge")
        .join("tool_call_gate.ts")
}

#[ignore = "Suspended by ADR-0020: tests retired Stage2ReadOnlyWorktree / McpSolving / submit_stage2_* flow; see scenario13"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_toml_multi_project_concurrent_briefs_degrade_and_accept_and_tag() {
    let repo1 = TempRepo::init();
    let repo2 = TempRepo::init();
    let head1 = repo1.head_sha();
    let head2 = repo2.head_sha();

    let state_root = repo1.temp_dir().join(STATE_DIR_NAME);
    std::fs::create_dir_all(&state_root).expect("state dir");
    std::env::set_var(STATE_DIR_ENV, &state_root);

    let backend = Arc::new(SelectiveMcpBackend {
        proposal: mcp_proposal(),
        fail_brief_id: BRIEF_2.to_string(),
    });
    let mcp = McpStand::start_with_backend(backend).await;
    let db_path = repo1.temp_dir().join("panel-hub.sqlite3");
    let hub = HubServer::boot(
        repo1.temp_dir(),
        db_path,
        WORKER_NAME,
        NODE_TOKEN,
        &mcp.url,
        &mcp.token,
    )
    .await;
    let gate = TcpGate::start(([127, 0, 0, 1], hub.port()).into()).await;
    let commander = hub.commander().await;

    // Write `PiScript` covering both concurrent briefs on repo1.
    let mut briefs = BTreeMap::new();
    briefs.insert(
        BRIEF_1.to_string(),
        brief_script(PROJECT_1, BRIEF_1, &head1, "alpha_brief1", false),
    );
    briefs.insert(
        BRIEF_2.to_string(),
        brief_script(PROJECT_1, BRIEF_2, &head1, "alpha_brief2", true),
    );
    let script = PiScript {
        repo_root: repo1.root().to_path_buf(),
        brief_id: BRIEF_1.to_string(),
        head_commit_sha: head1.clone(),
        integration_branch: format!("panel/{BRIEF_1}/integration"),
        briefs,
        bridge_cli: Some(bridge_entry()),
        gate_cli: Some(gate_entry()),
        ..PiScript::default()
    };
    std::fs::write(
        state_root.join(SCRIPT_FILE_NAME),
        serde_json::to_string_pretty(&script).expect("serialize script"),
    )
    .expect("write script");

    // Write a real multi-project `worker.toml` and boot `Daemon::run` from it.
    let worker_toml_path = repo1.temp_dir().join("worker.toml");
    let worker_toml = format!(
        r#"
hub_base_url = "{hub_url}"
worker_id = "{worker_id}"
node_token = "{node_token}"
pi_binary_path = "{pi_bin}"
custom_ca_cert_path = "{ca_cert}"
max_concurrent_sessions = 4

[[projects]]
project_id = "{PROJECT_1}"
name = "repo-alpha"
repo_root = "{repo1_root}"
target_branch = "main"
acceptance_cmds = ["bash scripts/check.sh crates/alpha/src/lib.rs alpha_base"]

[[projects]]
project_id = "{PROJECT_2}"
name = "repo-beta"
repo_root = "{repo2_root}"
target_branch = "main"
acceptance_cmds = ["bash scripts/check.sh crates/beta/src/lib.rs beta_base"]
"#,
        hub_url = gate.base_url(),
        worker_id = hub.worker_id,
        node_token = hub.node_token,
        pi_bin = pi_binary().display(),
        ca_cert = hub.ca_cert_path.display(),
        repo1_root = repo1.root().display(),
        repo2_root = repo2.root().display(),
    );
    std::fs::write(&worker_toml_path, worker_toml).expect("write worker.toml");

    let panel_dir = repo1.temp_dir().join("panel-home");
    let env_map = HashMap::from([
        (
            "PANEL_WORKER_CONFIG".to_string(),
            worker_toml_path.display().to_string(),
        ),
        ("HOME".to_string(), repo1.temp_dir().display().to_string()),
    ]);
    let config = DaemonConfig::from_lookup_in(panel_dir, |k| env_map.get(k).cloned())
        .expect("DaemonConfig loads from worker.toml");
    assert_eq!(config.projects.len(), 2);

    let _worker = Worker::start(config).await;

    // 1. Verify both projects auto-register via `ProjectSync` and scan their baselines.
    wait_for(
        "both projects registered and baselined",
        STEP_TIMEOUT,
        || async {
            let (_, p1) = commander
                .get(&format!("/api/v1/projects/{PROJECT_1}"))
                .await;
            let (_, p2) = commander
                .get(&format!("/api/v1/projects/{PROJECT_2}"))
                .await;
            p1["project"]["baseline_commit_sha"].as_str() == Some(head1.as_str())
                && p2["project"]["baseline_commit_sha"].as_str() == Some(head2.as_str())
        },
    )
    .await;

    // Verify zero local `repo_root` bytes crossed the Hub wire.
    let repo1_str = repo1.root().to_string_lossy().to_string();
    let repo2_str = repo2.root().to_string_lossy().to_string();
    for captured in hub.tap.records() {
        assert!(
            !captured.body.contains(&repo1_str) && !captured.body.contains(&repo2_str),
            "local repo_root leaked onto Hub wire on {}: {}",
            captured.path,
            captured.body
        );
    }

    // 2. Freeze Brief #1 and Brief #2 concurrently on repo 1.
    for brief_id in [BRIEF_1, BRIEF_2] {
        let brief = requirement_brief(PROJECT_1, brief_id);
        let (status, created) = commander
            .post(
                &format!("/api/v1/projects/{PROJECT_1}/briefs"),
                json!({ "brief": brief, "head_commit_sha": head1 }),
            )
            .await;
        assert!(
            (200..300).contains(&status),
            "freeze {brief_id}: {status} {created}"
        );
    }

    // Finish Stage 2 grill for both briefs before blind solution-mcp runs.
    wait_for(
        "stage2_grill cards for both briefs",
        STEP_TIMEOUT,
        || async {
            let inbox = commander.inbox().await;
            let cards = inbox["cards"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let has_1 = cards
                .iter()
                .any(|c| c["kind"] == "stage2_grill" && c["brief_id"] == BRIEF_1);
            let has_2 = cards
                .iter()
                .any(|c| c["kind"] == "stage2_grill" && c["brief_id"] == BRIEF_2);
            has_1 && has_2
        },
    )
    .await;
    let grill_inbox = commander.inbox().await;
    for brief_id in [BRIEF_1, BRIEF_2] {
        let grill_id = grill_inbox["cards"]
            .as_array()
            .expect("cards")
            .iter()
            .find(|c| c["kind"] == "stage2_grill" && c["brief_id"] == brief_id)
            .and_then(|c| c["card_id"].as_str())
            .expect("grill card id");
        let (status, res) = commander
            .post(
                &format!("/api/v1/attention-inbox/{grill_id}/resolve"),
                json!({ "chosen_option_id": CARD_OPTION_FINISH_GRILL }),
            )
            .await;
        assert!(
            (200..300).contains(&status),
            "finish_grill {brief_id}: {status} {res}"
        );
    }

    // Brief #2 hits solution-mcp failure -> degraded_recovery card -> Degrade to Single-Proposal.
    wait_for(
        "degraded_recovery card for brief-c2",
        STEP_TIMEOUT,
        || async {
            commander
                .inbox()
                .await
                .get("cards")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|cards| {
                    cards
                        .iter()
                        .any(|c| c["kind"] == "degraded_recovery" && c["brief_id"] == BRIEF_2)
                })
        },
    )
    .await;
    let degraded_card = commander
        .inbox()
        .await
        .get("cards")
        .and_then(serde_json::Value::as_array)
        .and_then(|cards| {
            cards
                .iter()
                .find(|c| c["kind"] == "degraded_recovery" && c["brief_id"] == BRIEF_2)
        })
        .and_then(|c| c["card_id"].as_str())
        .expect("degraded card id")
        .to_string();
    let (status, resolved) = commander
        .post(
            &format!("/api/v1/attention-inbox/{degraded_card}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "degrade brief-c2: {status} {resolved}"
    );

    // Wait for both briefs' stage2_spec_gate cards.
    wait_for(
        "stage2_spec_gate cards for both briefs",
        STEP_TIMEOUT,
        || async {
            let inbox = commander.inbox().await;
            let cards = inbox["cards"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let has_1 = cards
                .iter()
                .any(|c| c["kind"] == "stage2_spec_gate" && c["brief_id"] == BRIEF_1);
            let has_2 = cards
                .iter()
                .any(|c| c["kind"] == "stage2_spec_gate" && c["brief_id"] == BRIEF_2);
            has_1 && has_2
        },
    )
    .await;

    // Verify degraded brief-c2 spec gate omits `refine_mcp_solution`, then approve both.
    let inbox = commander.inbox().await;
    let cards = inbox["cards"].as_array().expect("cards");
    let gate_1 = cards
        .iter()
        .find(|c| c["kind"] == "stage2_spec_gate" && c["brief_id"] == BRIEF_1)
        .expect("gate 1");
    let gate_2 = cards
        .iter()
        .find(|c| c["kind"] == "stage2_spec_gate" && c["brief_id"] == BRIEF_2)
        .expect("gate 2");
    let gate_2_options: Vec<&str> = gate_2["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|o| o["option_id"].as_str())
        .collect();
    assert!(
        !gate_2_options.contains(&CARD_OPTION_REFINE_MCP_SOLUTION),
        "degraded single-proposal spec gate must omit refine_mcp_solution: {gate_2_options:?}"
    );

    for (brief_id, gate_id) in [
        (BRIEF_1, gate_1["card_id"].as_str().expect("id 1")),
        (BRIEF_2, gate_2["card_id"].as_str().expect("id 2")),
    ] {
        let (status, res) = commander
            .post(
                &format!("/api/v1/attention-inbox/{gate_id}/resolve"),
                json!({
                    "chosen_option_id": CARD_OPTION_APPROVE_AND_FREEZE,
                    "open_question_answers": [{ "question_id": "q-delta-module", "answer": "yes" }]
                }),
            )
            .await;
        assert!(
            (200..300).contains(&status),
            "approve gate {gate_id}: {status} {res}"
        );
        // Wait for this brief's Stage 3 ImplementFlow on `repo1` to reach Stage 4 before starting
        // the next brief's `PrepareImplementFlowBranch` on the same working tree.
        wait_for(
            &format!("stage4_sign_off card for {brief_id}"),
            STEP_TIMEOUT,
            || async {
                let inbox = commander.inbox().await;
                let cards = inbox["cards"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                cards
                    .iter()
                    .any(|c| c["kind"] == "stage4_sign_off" && c["brief_id"] == brief_id)
            },
        )
        .await;
    }

    // 3. Verify both briefs' Stage 4 sign-off cards are open concurrently.
    wait_for(
        "stage4_sign_off cards for both briefs",
        STEP_TIMEOUT,
        || async {
            let inbox = commander.inbox().await;
            let cards = inbox["cards"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let has_1 = cards
                .iter()
                .any(|c| c["kind"] == "stage4_sign_off" && c["brief_id"] == BRIEF_1);
            let has_2 = cards
                .iter()
                .any(|c| c["kind"] == "stage4_sign_off" && c["brief_id"] == BRIEF_2);
            has_1 && has_2
        },
    )
    .await;

    // 4. Merge Brief #1 into `main`.
    let sign_off_1 = commander
        .inbox()
        .await
        .get("cards")
        .and_then(serde_json::Value::as_array)
        .and_then(|cards| {
            cards
                .iter()
                .find(|c| c["kind"] == "stage4_sign_off" && c["brief_id"] == BRIEF_1)
        })
        .and_then(|c| c["card_id"].as_str())
        .expect("sign_off_1")
        .to_string();
    let (status, res) = commander
        .post(
            &format!("/api/v1/attention-inbox/{sign_off_1}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "accept_and_merge brief-c1: {status} {res}"
    );

    wait_for("brief-c1 merged into main", STEP_TIMEOUT, || async {
        repo1
            .git(&["show", "refs/heads/main:crates/alpha/src/lib.rs"])
            .contains("alpha_brief1")
    })
    .await;

    // 5. Try `accept_and_merge` on Brief #2 -> conflicts with `main` -> fails closed with recovery card.
    let sign_off_2 = commander
        .inbox()
        .await
        .get("cards")
        .and_then(serde_json::Value::as_array)
        .and_then(|cards| {
            cards
                .iter()
                .find(|c| c["kind"] == "stage4_sign_off" && c["brief_id"] == BRIEF_2)
        })
        .and_then(|c| c["card_id"].as_str())
        .expect("sign_off_2")
        .to_string();
    let (status, res) = commander
        .post(
            &format!("/api/v1/attention-inbox/{sign_off_2}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_MERGE }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "submit accept_and_merge brief-c2: {status} {res}"
    );

    // Wait for the new recovery `stage4_sign_off` card (different card_id from sign_off_2).
    wait_for("brief-c2 conflict recovery card", STEP_TIMEOUT, || async {
        commander
            .inbox()
            .await
            .get("cards")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|cards| {
                cards.iter().any(|c| {
                    c["kind"] == "stage4_sign_off"
                        && c["brief_id"] == BRIEF_2
                        && c["card_id"].as_str() != Some(sign_off_2.as_str())
                })
            })
    })
    .await;

    let recovery_card = commander
        .inbox()
        .await
        .get("cards")
        .and_then(serde_json::Value::as_array)
        .and_then(|cards| {
            cards.iter().find(|c| {
                c["kind"] == "stage4_sign_off"
                    && c["brief_id"] == BRIEF_2
                    && c["card_id"].as_str() != Some(sign_off_2.as_str())
            })
        })
        .and_then(|c| c["card_id"].as_str())
        .expect("recovery card")
        .to_string();

    let (status, res) = commander
        .post(
            &format!("/api/v1/attention-inbox/{recovery_card}/resolve"),
            json!({ "chosen_option_id": CARD_OPTION_ACCEPT_AND_TAG }),
        )
        .await;
    assert!(
        (200..300).contains(&status),
        "accept_and_tag brief-c2: {status} {res}"
    );

    // Verify Brief #2 reaches Accept stage and tags the integration commit.
    wait_for("brief-c2 accepted via tag", STEP_TIMEOUT, || async {
        let brief = commander.brief(BRIEF_2).await;
        let tags = repo1.git(&["tag", "--list", &format!("*{BRIEF_2}*")]);
        brief["brief"]["stage"].as_str() == Some("accept") && !tags.trim().is_empty()
    })
    .await;

    // `main` must still carry Brief #1 cleanly.
    let main_alpha = repo1.git(&["show", "refs/heads/main:crates/alpha/src/lib.rs"]);
    assert!(main_alpha.contains("alpha_brief1"));
    assert!(!main_alpha.contains("alpha_brief2"));
}
