//! Shared helpers for Ticket 04 Brief / DAG E2E tests.

use std::collections::BTreeMap;

use serde_json::json;

use crate::support::fixtures::{
    comparison_report, sanitized_repo_facts, worker_proposal, DIAMOND_TICKETS,
};
use crate::support::pi_script::{
    BriefScript, CompareScript, ExploreScript, ImplementFlowScript, ImplementFlowTicketScript,
    SpecQueryScript,
};
use crate::support::stack::Stack;

/// Build deterministic Stage 3 file writes covering [`DIAMOND_TICKETS`].
pub fn brief_writes(tag: &str) -> Vec<(String, String)> {
    DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, file, marker)| {
            let val = if *file == "crates/delta/src/lib.rs" {
                10
            } else {
                1
            };
            (
                file.to_string(),
                format!(
                    "// {ticket_id} ({tag}): implemented\n\
                     pub fn {marker}() -> u32 {{\n    {val}\n}}\n"
                ),
            )
        })
        .collect()
}

/// Build a diamond-DAG [`BriefScript`] with customizable Stage 3 commit, ledger note, and steer
/// pause behavior.
pub fn build_brief_script(
    project_id: &str,
    brief_id: &str,
    head_sha: &str,
    commit_message: &str,
    ledger_notes: &str,
    await_steer_feedback: bool,
) -> BriefScript {
    let report = comparison_report(project_id, brief_id, head_sha);
    let mut proposal = worker_proposal();
    proposal.understanding = format!("Stage 2 proposal for {brief_id}");

    BriefScript {
        head_commit_sha: head_sha.to_string(),
        integration_branch: format!("panel/{brief_id}/integration"),
        explore: ExploreScript {
            repo_facts: serde_json::to_value(sanitized_repo_facts(project_id, head_sha))
                .expect("facts serialize"),
            worker_proposal: serde_json::to_value(proposal).expect("proposal serialize"),
            poison: None,
            domain_doc_draft: None,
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
            commit_message: commit_message.to_string(),
            ledger_tickets: vec![ImplementFlowTicketScript {
                ticket_id: "#01".to_string(),
                status: "done".to_string(),
                review_status: "passed".to_string(),
                notes: ledger_notes.to_string(),
            }],
            events_lines: vec![json!({ "event": "ticket_done", "ticket_id": "#01" })],
            ask_human_decision: None,
            silent_pause_notes: None,
            await_steer_feedback,
            cold_resume_hold_until: None,
            rework_writes: Vec::new(),
            rework_commit_message: String::new(),
        },
    }
}

/// Find the first open attention-inbox card matching `brief_id` and `kind`.
pub async fn find_card_for(stack: &Stack, brief_id: &str, kind: &str) -> Option<String> {
    let inbox = stack.commander.inbox().await;
    inbox["cards"].as_array().and_then(|arr| {
        arr.iter()
            .find(|c| c["kind"] == kind && c["brief_id"] == brief_id)
            .and_then(|c| c["card_id"].as_str())
            .map(str::to_string)
    })
}
