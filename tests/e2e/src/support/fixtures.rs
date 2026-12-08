//! The Stage 1/2 payloads the fixture project's requirement is described with.
//!
//! Every value here is a real `panel_protocol` type, so the suite compiles against the same contract
//! the Hub, the Worker and the console do. The diamond ticket graph (`T1 → (T2, T3) → T4`) is the
//! one the acceptance criteria name; its `owned_paths` are disjoint per concurrent ticket, which is
//! what `TicketDAGDraft::validate()` requires and what makes the two arms genuinely parallel.

use std::collections::BTreeMap;

use crate::support::pi_script::TicketScript;
use panel_protocol::{
    AdoptedIdea, AssumptionProvenance, ComparisonReport, ContractItemKind, EstimatedScope,
    OpenQuestion, ProposalAssumption, ProposalBody, RealityCheckItem, RealityVerdict, RejectedIdea,
    RequirementBrief, RiskMitigation, SanitizedRepoFacts, ScopeComplexity, TicketDAGDraft,
    TicketDraftItem, STAGE2_SCHEMA_VERSION,
};

/// The diamond's four tickets: `(ticket_id, the file its `verify_cmds` read, its marker)`.
///
/// One table, shared by every scenario: the ticket graph, the module each ticket owns and the marker
/// its `verify_cmds` look for are one fact, so a scenario cannot drift from the DAG it is driving.
pub const DIAMOND_TICKETS: [(&str, &str, &str); 4] = [
    ("T1", "crates/alpha/src/lib.rs", "alpha_feature"),
    ("T2", "crates/beta/src/lib.rs", "beta_feature"),
    ("T3", "crates/gamma/src/lib.rs", "gamma_feature"),
    ("T4", "crates/delta/src/lib.rs", "delta_feature"),
];

/// What one diamond ticket's Stage 3 session writes, and the commit it makes.
pub fn diamond_ticket_script(ticket_id: &str, file: &str, marker: &str) -> TicketScript {
    TicketScript {
        writes: vec![(
            file.to_string(),
            format!(
                "// {ticket_id}: implemented by the scripted Stage 3 session\n\
                 pub fn {marker}() -> u32 {{\n    1\n}}\n"
            ),
        )],
        commit_message: format!("{ticket_id}: add {marker}"),
        ..TicketScript::default()
    }
}

/// The plain diamond: each ticket writes the marker its own `verify_cmds` look for, first time.
pub fn diamond_ticket_scripts() -> BTreeMap<String, TicketScript> {
    DIAMOND_TICKETS
        .iter()
        .map(|(ticket_id, file, marker)| {
            (
                ticket_id.to_string(),
                diamond_ticket_script(ticket_id, file, marker),
            )
        })
        .collect()
}

/// A marker the Worker's own Stage 2.1 proposal carries and the external one does not.
///
/// It is the anti-anchoring redline's tripwire: if these bytes ever appear in a `solution-mcp`
/// request, the Worker proposal reached the external model.
pub const WORKER_PROPOSAL_MARKER: &str = "WORKER-ONLY-PROPOSAL-BYTES";

/// The requirement the suite drives through all four stages.
pub fn requirement_brief(project_id: &str, brief_id: &str) -> RequirementBrief {
    RequirementBrief {
        project_id: project_id.to_string(),
        brief_id: brief_id.to_string(),
        title: "Add the alpha/beta/gamma feature flags".to_string(),
        goal: "Introduce one marker-gated function per module and a shared delta module that \
               composes them."
            .to_string(),
        target_modules: vec![
            "<REPO_ROOT>/crates/alpha".to_string(),
            "<REPO_ROOT>/crates/beta".to_string(),
            "<REPO_ROOT>/crates/gamma".to_string(),
        ],
        constraints: vec![
            "every module keeps its public signature stable".to_string(),
            "each ticket stays inside its owned_paths".to_string(),
        ],
        fast_track: false,
        created_at_ms: 1_732_000_000_000,
    }
}

/// The Stage 2.1 facts the Worker's read-only exploration reports.
pub fn sanitized_repo_facts(brief_id: &str, head_commit_sha: &str) -> SanitizedRepoFacts {
    SanitizedRepoFacts {
        brief_id: brief_id.to_string(),
        head_commit_sha: head_commit_sha.to_string(),
        public_contracts: vec![
            panel_protocol::PublicContractFact {
                path: "<REPO_ROOT>/crates/alpha/src/lib.rs".to_string(),
                item_kind: ContractItemKind::Function,
                signature: "pub fn alpha_base() -> u32".to_string(),
            },
            panel_protocol::PublicContractFact {
                path: "<REPO_ROOT>/crates/beta/src/lib.rs".to_string(),
                item_kind: ContractItemKind::Function,
                signature: "pub fn beta_base() -> u32".to_string(),
            },
            panel_protocol::PublicContractFact {
                path: "<REPO_ROOT>/crates/gamma/src/lib.rs".to_string(),
                item_kind: ContractItemKind::Function,
                signature: "pub fn gamma_base() -> u32".to_string(),
            },
        ],
        constraints_and_debt: vec![
            "no crate depends on another; the feature flags stay opt-in".to_string(),
            "the repository is a plain multi-module cargo workspace".to_string(),
        ],
    }
}

/// The Worker's own Stage 2.1 proposal, carrying [`WORKER_PROPOSAL_MARKER`].
pub fn worker_proposal() -> ProposalBody {
    ProposalBody {
        understanding: format!(
            "add one marker-gated function per module and a delta module that composes them \
             ({WORKER_PROPOSAL_MARKER})"
        ),
        architecture_changes: vec![
            "one feature function per module, gated by a marker string".to_string(),
            "a new delta module composes the three feature functions".to_string(),
        ],
        interface_and_data_flow: "panel -> alpha/beta/gamma feature functions -> delta composition"
            .to_string(),
        ux_or_interaction_design: "no console change; the flags are library-level".to_string(),
        assumptions: vec![ProposalAssumption {
            statement: "each module compiles standalone".to_string(),
            provenance: AssumptionProvenance::VerifiedInRepo,
        }],
        risks_and_mitigations: vec![RiskMitigation {
            risk: "a ticket writes outside its module".to_string(),
            mitigation: "owned_paths per module, enforced by Phase A".to_string(),
        }],
        estimated_scope: EstimatedScope {
            complexity: ScopeComplexity::Medium,
            modules_touched: vec![
                "<REPO_ROOT>/crates/alpha".to_string(),
                "<REPO_ROOT>/crates/beta".to_string(),
                "<REPO_ROOT>/crates/gamma".to_string(),
            ],
            estimated_ticket_count: 4,
        },
    }
}

/// The controlled runner's `McpProposal` body, which the Worker must steelman and reality-check.
pub fn mcp_proposal() -> ProposalBody {
    ProposalBody {
        understanding: "introduce the three feature flags behind a single registration table"
            .to_string(),
        architecture_changes: vec![
            "a registration table in a new delta module".to_string(),
            "each module exports a feature function".to_string(),
        ],
        interface_and_data_flow: "delta table -> per-module feature functions".to_string(),
        ux_or_interaction_design: "unchanged".to_string(),
        assumptions: vec![
            ProposalAssumption {
                statement: "a shared delta crate already exists in the repository".to_string(),
                provenance: AssumptionProvenance::Inferred,
            },
            ProposalAssumption {
                statement: "the modules can depend on one another".to_string(),
                provenance: AssumptionProvenance::Inferred,
            },
        ],
        risks_and_mitigations: vec![RiskMitigation {
            risk: "the shared table becomes a merge hotspot".to_string(),
            mitigation: "keep the table in the delta module only".to_string(),
        }],
        estimated_scope: EstimatedScope {
            complexity: ScopeComplexity::Medium,
            modules_touched: vec!["<REPO_ROOT>/crates/delta".to_string()],
            estimated_ticket_count: 4,
        },
    }
}

/// The diamond `TicketDAGDraft`: `T1 → (T2, T3) → T4`.
pub fn diamond_dag(brief_id: &str) -> TicketDAGDraft {
    TicketDAGDraft {
        brief_id: brief_id.to_string(),
        tickets: vec![
            ticket(
                "T1",
                &[],
                &["crates/alpha/**"],
                "crates/alpha/src/lib.rs",
                "alpha_feature",
            ),
            ticket(
                "T2",
                &["T1"],
                &["crates/beta/**"],
                "crates/beta/src/lib.rs",
                "beta_feature",
            ),
            ticket(
                "T3",
                &["T1"],
                &["crates/gamma/**"],
                "crates/gamma/src/lib.rs",
                "gamma_feature",
            ),
            ticket(
                "T4",
                &["T2", "T3"],
                &["crates/delta/**"],
                "crates/delta/src/lib.rs",
                "delta_feature",
            ),
        ],
    }
}

fn ticket(
    ticket_id: &str,
    depends_on: &[&str],
    owned_paths: &[&str],
    verified_file: &str,
    marker: &str,
) -> TicketDraftItem {
    TicketDraftItem {
        ticket_id: ticket_id.to_string(),
        title: format!("implement {ticket_id}"),
        objective: format!("add the {marker} function so the module check passes"),
        depends_on: depends_on.iter().map(|id| id.to_string()).collect(),
        owned_paths: owned_paths.iter().map(|path| path.to_string()).collect(),
        shared_readonly_paths: vec!["scripts/check.sh".to_string()],
        verify_cmds: vec![format!("bash scripts/check.sh {verified_file} {marker}")],
        acceptance_criteria: vec![format!("{verified_file} carries {marker}")],
    }
}

/// The Stage 2.3 decision package: steelman strengths, reality checks with `<REPO_ROOT>` evidence,
/// and an evidence-backed rejection of the external proposal's shared-table idea.
pub fn comparison_report(
    project_id: &str,
    brief_id: &str,
    head_commit_sha: &str,
) -> ComparisonReport {
    ComparisonReport {
        degraded_single_proposal: false,
        schema_version: STAGE2_SCHEMA_VERSION.to_string(),
        project_id: project_id.to_string(),
        brief_id: brief_id.to_string(),
        proposal_round: 1,
        parent_round: None,
        head_commit_sha: head_commit_sha.to_string(),
        fast_track: false,
        worker_proposal: worker_proposal(),
        mcp_proposal: Some(mcp_proposal()),
        reality_checks: vec![
            RealityCheckItem {
                assumption: "a shared delta crate already exists in the repository".to_string(),
                verdict: RealityVerdict::Conflict,
                code_reference: "<REPO_ROOT>/crates/beta/src/lib.rs:1".to_string(),
                note: "no delta module is tracked at the brief's base commit".to_string(),
            },
            RealityCheckItem {
                assumption: "the modules can depend on one another".to_string(),
                verdict: RealityVerdict::Verified,
                code_reference: "<REPO_ROOT>/crates/alpha/src/lib.rs:1".to_string(),
                note: "each module is a standalone package, so the dependency is additive"
                    .to_string(),
            },
        ],
        mcp_steelman_strengths: vec![
            "one registration table keeps the three flags discoverable".to_string(),
            "the external proposal sequences the module work before the composition".to_string(),
        ],
        adopted_from_mcp: vec![AdoptedIdea {
            idea: "sequence the composition ticket after the per-module tickets".to_string(),
            rationale: "it matches the dependency order the repository already implies".to_string(),
        }],
        rejected_from_mcp: vec![RejectedIdea {
            idea: "put the shared registration table in the existing beta module".to_string(),
            code_reference: "<REPO_ROOT>/crates/beta/src/lib.rs:1".to_string(),
            reason: "beta is a feature module; the table belongs in a new delta module".to_string(),
        }],
        synthesized_proposal: worker_proposal(),
        execution_plan: diamond_dag(brief_id),
        open_questions: vec![
            OpenQuestion {
                question_id: "q-delta-module".to_string(),
                question: "May the requirement add a new delta module for the composition?"
                    .to_string(),
                options: vec!["yes, add crates/delta".to_string(), "no".to_string()],
                mandatory: true,
                answer: None,
                recommended: Some("yes, add crates/delta".to_string()),
                allow_custom_answer: false,
            },
            OpenQuestion {
                question_id: "q-marker-naming".to_string(),
                question: "Should the feature markers keep the `_feature` suffix?".to_string(),
                options: vec!["keep the suffix".to_string(), "rename".to_string()],
                mandatory: false,
                answer: None,
                recommended: None,
                allow_custom_answer: false,
            },
        ],
        domain_doc_draft: None,
    }
}

/// The 20-plus-line control-flow implementation body the redline scenario injects.
///
/// Twenty-four counted implementation lines inside one brace body: `docs/specs/m4-panel-worker.md`'s
/// L3 classifier blocks any contiguous run longer than fifteen lines that contains an execution
/// marker, so this is what a real agent's pasted function body looks like when it leaks.
pub fn leaking_implementation_body() -> String {
    let mut lines = vec!["pub fn reconcile_batch(batch: &[u32], floor: u32) -> u32 {".to_string()];
    lines.push("    let mut total = floor;".to_string());
    lines.push("    if batch.is_empty() {".to_string());
    lines.push("        return total;".to_string());
    lines.push("    }".to_string());
    lines.push("    for item in batch {".to_string());
    lines.push("        if *item > total {".to_string());
    lines.push("            total = *item;".to_string());
    lines.push("        } else {".to_string());
    lines.push("            total += 1;".to_string());
    lines.push("        }".to_string());
    lines.push("        match total % 3 {".to_string());
    lines.push("            0 => total += 2,".to_string());
    lines.push("            1 => total += 3,".to_string());
    lines.push("            _ => total += 4,".to_string());
    lines.push("        }".to_string());
    lines.push("    }".to_string());
    lines.push("    while total > 100 {".to_string());
    lines.push("        total /= 2;".to_string());
    lines.push("        if total == 7 {".to_string());
    lines.push("            break;".to_string());
    lines.push("        }".to_string());
    lines.push("    }".to_string());
    lines.push("    total".to_string());
    lines.push("}".to_string());
    lines.join("\n")
}
