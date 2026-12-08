//! `ComparisonReport` anti-confirmation-bias invariants.
//!
//! Stage 2 compares the Worker's own proposal with the blind external `McpProposal`. Left
//! unchecked, a Worker could simply dismiss the external proposal — the failure this module
//! exists to prevent. [`ComparisonReport::validate`] therefore rejects a standard-mode report
//! that states no genuine external strengths, records no reality checks, or states an
//! evidence-based rejection whose `code_reference` is not a `<REPO_ROOT>/path` citation of real
//! repository code; see `GLOSSARY.md` §3 for the vocabulary.
//!
//! Two rounds legitimately have no external proposal, and both are still held to everything else:
//!
//! * fast-track reports (`fast_track == true`), where the Commander chose to skip the comparison;
//! * degraded single-proposal reports (`degraded_single_proposal == true && mcp_proposal.is_none()`),
//!   where the comparison was asked for and the external half failed (P0-8).
//!
//! Neither exemption relaxes the parts that do not depend on an external proposal: every report
//! must carry the current Stage 2 schema version, an executable ticket graph, and — because a
//! rejection entry that *is* present claims code evidence — a valid `<REPO_ROOT>/` citation on
//! every rejection it carries.

use thiserror::Error;

use crate::dag::DagValidationError;
use crate::domain::{ComparisonReport, STAGE2_SCHEMA_VERSION};

/// The `<REPO_ROOT>/` prefix every code-evidence citation must carry.
pub const REPO_ROOT_PREFIX: &str = "<REPO_ROOT>/";

/// Why a [`ComparisonReport`] cannot be accepted as a Stage 2 decision package.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReportValidationError {
    /// The report was produced against a different Stage 2 contract version.
    #[error("stage 2 report schema_version must be {expected:?}, found {found:?}")]
    UnsupportedSchemaVersion {
        /// The version this crate implements.
        expected: &'static str,
        /// The version the report declares.
        found: String,
    },
    /// The report's ticket graph is not executable, so the frozen spec would deadlock.
    #[error("stage 2 report execution plan is not executable: {0}")]
    InvalidExecutionPlan(#[from] DagValidationError),
    /// Standard mode must state at least one real strength of the external proposal.
    #[error(
        "fast_track = false reports must state at least one non-empty mcp_steelman_strengths item"
    )]
    MissingSteelmanStrengths,
    /// Standard mode must record the reality checks its verdicts rest on.
    #[error("fast_track = false reports must record at least one reality_check")]
    MissingRealityChecks,
    /// Standard mode carries no external proposal, so no comparison actually happened.
    #[error(
        "fast_track = false reports must carry mcp_proposal unless degraded_single_proposal is set"
    )]
    MissingMcpProposal,
    /// A reality check reached a verdict with no `<REPO_ROOT>/path` evidence behind it.
    #[error("reality_checks[{index}] ({assumption}) needs a <REPO_ROOT>/path code_reference")]
    RealityCheckMissingCodeReference {
        /// Position of the offending entry in `reality_checks`.
        index: usize,
        /// The external assumption the verdict was about.
        assumption: String,
    },
    /// An external idea was rejected without `<REPO_ROOT>/path` evidence and a reason.
    #[error(
        "rejected_from_mcp[{index}] ({idea}) needs a <REPO_ROOT>/path code_reference and a reason"
    )]
    RejectionMissingCodeReference {
        /// Position of the offending entry in `rejected_from_mcp`.
        index: usize,
        /// The idea that was rejected without evidence.
        idea: String,
    },
}

impl ComparisonReport {
    /// Proves the report is a complete, bias-checked Stage 2 decision package.
    ///
    /// # Errors
    ///
    /// Returns [`ReportValidationError::InvalidExecutionPlan`] when the ticket graph fails
    /// [`TicketDAGDraft::validate`](crate::domain::TicketDAGDraft::validate) and
    /// [`ReportValidationError::UnsupportedSchemaVersion`] when `schema_version` is not
    /// [`STAGE2_SCHEMA_VERSION`], whatever the mode. Those two are the rules no round is exempt
    /// from.
    ///
    /// In a round that has no external proposal — `fast_track == true`, or
    /// `degraded_single_proposal == true` with `mcp_proposal.is_none()` — the external-proposal
    /// rules are skipped and only the rejection citations present are checked. Every other round
    /// must carry `mcp_proposal` ([`ReportValidationError::MissingMcpProposal`]), at least one
    /// non-blank `mcp_steelman_strengths` item
    /// ([`ReportValidationError::MissingSteelmanStrengths`]), at least one `reality_checks` entry
    /// ([`ReportValidationError::MissingRealityChecks`]) whose `code_reference` cites repository
    /// content ([`ReportValidationError::RealityCheckMissingCodeReference`]), and a cited rejection
    /// ([`ReportValidationError::RejectionMissingCodeReference`]).
    pub fn validate(&self) -> Result<(), ReportValidationError> {
        self.execution_plan.validate()?;

        if self.schema_version != STAGE2_SCHEMA_VERSION {
            return Err(ReportValidationError::UnsupportedSchemaVersion {
                expected: STAGE2_SCHEMA_VERSION,
                found: self.schema_version.clone(),
            });
        }

        // A rejection entry claims code evidence wherever it appears, so it is checked in every
        // mode: the exemption is from *producing* external evidence, never from citing it.
        for (index, rejection) in self.rejected_from_mcp.iter().enumerate() {
            if repo_root_path(&rejection.code_reference).is_none()
                || rejection.reason.trim().is_empty()
            {
                return Err(ReportValidationError::RejectionMissingCodeReference {
                    index,
                    idea: rejection.idea.clone(),
                });
            }
        }

        if self.fast_track || (self.degraded_single_proposal && self.mcp_proposal.is_none()) {
            return Ok(());
        }

        if self.mcp_proposal.is_none() {
            return Err(ReportValidationError::MissingMcpProposal);
        }

        if !self
            .mcp_steelman_strengths
            .iter()
            .any(|strength| !strength.trim().is_empty())
        {
            return Err(ReportValidationError::MissingSteelmanStrengths);
        }

        if self.reality_checks.is_empty() {
            return Err(ReportValidationError::MissingRealityChecks);
        }

        for (index, check) in self.reality_checks.iter().enumerate() {
            if repo_root_path(&check.code_reference).is_none() {
                return Err(ReportValidationError::RealityCheckMissingCodeReference {
                    index,
                    assumption: check.assumption.clone(),
                });
            }
        }

        Ok(())
    }
}

/// The repository-relative path of a `<REPO_ROOT>/path[:start[-end]]` citation.
///
/// Returns `None` when the citation does not point at repository content: a bare
/// `<REPO_ROOT>/` with no path, a path that normalizes to nothing, a citation with no
/// `<REPO_ROOT>/` prefix at all, a path that escapes the repository root through a `..`
/// segment, or a `:` suffix that is not a line number or `start-end` line span (the parser
/// cannot tell a non-numeric suffix from a path that leaves the repository).
fn repo_root_path(reference: &str) -> Option<&str> {
    let rest = reference.trim().strip_prefix(REPO_ROOT_PREFIX)?;

    let path = match rest.split_once(':') {
        Some((path, range)) => {
            if !is_line_range(range) {
                return None;
            }
            path
        }
        None => rest,
    };

    let path = path.trim_end_matches('/').trim_start_matches("./");

    if path.is_empty() || path == "." || escapes_repo_root(path) {
        None
    } else {
        Some(path)
    }
}

/// True when any `/`-separated segment of `path` walks back out of the repository.
fn escapes_repo_root(path: &str) -> bool {
    path.split('/').any(|segment| segment == "..")
}

/// True when `range` is a line number or a `start-end` line span.
fn is_line_range(range: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit());
    let mut parts = range.split('-');

    match (parts.next(), parts.next(), parts.next()) {
        (Some(start), None, None) => digits(start),
        (Some(start), Some(end), None) => digits(start) && digits(end),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        AdoptedIdea, EstimatedScope, OpenQuestion, ProposalAssumption, ProposalBody,
        RealityCheckItem, RealityVerdict, RejectedIdea, RiskMitigation, ScopeComplexity,
        TicketDAGDraft, TicketDraftItem,
    };

    fn proposal_body() -> ProposalBody {
        ProposalBody {
            understanding: "the ticket graph must be executable".to_string(),
            architecture_changes: vec!["add a dag validator".to_string()],
            interface_and_data_flow: "validate() -> Result<Vec<String>, DagValidationError>"
                .to_string(),
            ux_or_interaction_design: "Stage 2 gate blocks approval on a cycle".to_string(),
            assumptions: vec![ProposalAssumption {
                statement: "tickets own disjoint globs".to_string(),
                provenance: crate::domain::AssumptionProvenance::Inferred,
            }],
            risks_and_mitigations: vec![RiskMitigation {
                risk: "parallel worktrees clobber files".to_string(),
                mitigation: "reject concurrent owned_paths overlap".to_string(),
            }],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Small,
                modules_touched: vec!["crates/panel-protocol".to_string()],
                estimated_ticket_count: 2,
            },
        }
    }

    fn execution_plan() -> TicketDAGDraft {
        TicketDAGDraft {
            brief_id: "brief-1".to_string(),
            tickets: vec![
                TicketDraftItem {
                    ticket_id: "T1".to_string(),
                    title: "dag validator".to_string(),
                    objective: "reject cycles".to_string(),
                    depends_on: Vec::new(),
                    owned_paths: vec!["crates/panel-protocol/src/dag.rs".to_string()],
                    shared_readonly_paths: Vec::new(),
                    verify_cmds: vec!["cargo test -p panel-protocol dag::".to_string()],
                    acceptance_criteria: vec!["cycles are rejected".to_string()],
                },
                TicketDraftItem {
                    ticket_id: "T2".to_string(),
                    title: "report validator".to_string(),
                    objective: "reject bias".to_string(),
                    depends_on: Vec::new(),
                    owned_paths: vec!["crates/panel-protocol/src/validation.rs".to_string()],
                    shared_readonly_paths: Vec::new(),
                    verify_cmds: vec!["cargo test -p panel-protocol validation::".to_string()],
                    acceptance_criteria: vec!["lazy rejections are rejected".to_string()],
                },
            ],
        }
    }

    fn report(fast_track: bool) -> ComparisonReport {
        ComparisonReport {
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: "project-7".to_string(),
            brief_id: "brief-1".to_string(),
            proposal_round: 1,
            parent_round: None,
            head_commit_sha: "cbcca96".to_string(),
            fast_track,
            degraded_single_proposal: false,
            worker_proposal: proposal_body(),
            mcp_proposal: if fast_track {
                None
            } else {
                Some(proposal_body())
            },
            reality_checks: vec![RealityCheckItem {
                assumption: "tickets own disjoint globs".to_string(),
                verdict: RealityVerdict::Conflict,
                code_reference: "<REPO_ROOT>/crates/panel-protocol/src/dag.rs:1".to_string(),
                note: String::new(),
            }],
            mcp_steelman_strengths: if fast_track {
                Vec::new()
            } else {
                vec!["separates reachability from ownership".to_string()]
            },
            adopted_from_mcp: vec![AdoptedIdea {
                idea: "reachability matrix".to_string(),
                rationale: "direct and transitive relations share one check".to_string(),
            }],
            rejected_from_mcp: vec![RejectedIdea {
                idea: "run every ticket at once".to_string(),
                code_reference: "<REPO_ROOT>/crates/panel-protocol/src/dag.rs:12-30".to_string(),
                reason: "dependents would run before their dependencies".to_string(),
            }],
            synthesized_proposal: proposal_body(),
            execution_plan: execution_plan(),
            open_questions: vec![OpenQuestion {
                question_id: "q1".to_string(),
                question: "is fast_track allowed here?".to_string(),
                options: vec!["yes".to_string(), "no".to_string()],
                mandatory: true,
                answer: None,
                recommended: None,
                allow_custom_answer: false,
            }],
            domain_doc_draft: None,
        }
    }

    /// A degraded single-proposal round: no external proposal exists, so none of the external
    /// evidence lists can be filled in.
    fn degraded_report() -> ComparisonReport {
        let mut degraded = report(false);
        degraded.degraded_single_proposal = true;
        degraded.mcp_proposal = None;
        degraded.reality_checks.clear();
        degraded.mcp_steelman_strengths.clear();
        degraded.rejected_from_mcp.clear();
        degraded
    }

    #[test]
    fn fast_track_report_passes_without_steelman_strengths() {
        let fast_track = report(true);
        assert!(fast_track.mcp_steelman_strengths.is_empty());

        assert_eq!(fast_track.validate(), Ok(()));
    }

    #[test]
    fn standard_report_passes_when_evidence_is_complete() {
        assert_eq!(report(false).validate(), Ok(()));
    }

    #[test]
    fn stale_schema_version_is_rejected() {
        let mut stale = report(true);
        stale.schema_version = "stage2.v1".to_string();

        assert_eq!(
            stale.validate(),
            Err(ReportValidationError::UnsupportedSchemaVersion {
                expected: STAGE2_SCHEMA_VERSION,
                found: "stage2.v1".to_string(),
            })
        );
    }

    #[test]
    fn standard_report_without_steelman_strengths_is_rejected() {
        let mut lazy = report(false);
        lazy.mcp_steelman_strengths.clear();

        assert_eq!(
            lazy.validate(),
            Err(ReportValidationError::MissingSteelmanStrengths)
        );
    }

    #[test]
    fn blank_steelman_strengths_do_not_count() {
        let mut lazy = report(false);
        lazy.mcp_steelman_strengths = vec![String::new(), "   ".to_string()];

        assert_eq!(
            lazy.validate(),
            Err(ReportValidationError::MissingSteelmanStrengths)
        );
    }

    #[test]
    fn standard_report_without_reality_checks_is_rejected() {
        let mut unverified = report(false);
        unverified.reality_checks.clear();

        assert_eq!(
            unverified.validate(),
            Err(ReportValidationError::MissingRealityChecks)
        );
    }

    #[test]
    fn rejection_without_a_repo_root_citation_is_rejected() {
        let mut lazy = report(false);
        lazy.rejected_from_mcp[0].code_reference =
            "crates/panel-protocol/src/dag.rs:12".to_string();

        assert_eq!(
            lazy.validate(),
            Err(ReportValidationError::RejectionMissingCodeReference {
                index: 0,
                idea: "run every ticket at once".to_string(),
            })
        );
    }

    #[test]
    fn rejection_with_a_bare_repo_root_citation_is_rejected() {
        let mut lazy = report(false);
        lazy.rejected_from_mcp[0].code_reference = REPO_ROOT_PREFIX.to_string();

        assert_eq!(
            lazy.validate(),
            Err(ReportValidationError::RejectionMissingCodeReference {
                index: 0,
                idea: "run every ticket at once".to_string(),
            })
        );
    }

    #[test]
    fn rejection_without_a_reason_is_rejected() {
        let mut lazy = report(false);
        lazy.rejected_from_mcp[0].reason = "   ".to_string();

        assert_eq!(
            lazy.validate(),
            Err(ReportValidationError::RejectionMissingCodeReference {
                index: 0,
                idea: "run every ticket at once".to_string(),
            })
        );
    }

    #[test]
    fn rejection_with_a_citation_that_escapes_the_repo_root_is_rejected() {
        for citation in [
            "<REPO_ROOT>/../../etc/passwd",
            "<REPO_ROOT>/../etc/passwd",
            "<REPO_ROOT>/src/../../etc/passwd:1-3",
            "<REPO_ROOT>/..",
        ] {
            let mut evasive = report(false);
            evasive.rejected_from_mcp[0].code_reference = citation.to_string();

            assert_eq!(
                evasive.validate(),
                Err(ReportValidationError::RejectionMissingCodeReference {
                    index: 0,
                    idea: "run every ticket at once".to_string(),
                }),
                "citation {citation} does not cite repository content"
            );
        }
    }

    #[test]
    fn rejection_with_a_non_numeric_line_suffix_is_rejected() {
        for citation in [
            "<REPO_ROOT>/src/main.rs:abc",
            "<REPO_ROOT>/src/main.rs:12-",
            "<REPO_ROOT>/src/main.rs:12-30-40",
            "<REPO_ROOT>/src/main.rs:",
        ] {
            let mut evasive = report(false);
            evasive.rejected_from_mcp[0].code_reference = citation.to_string();

            assert_eq!(
                evasive.validate(),
                Err(ReportValidationError::RejectionMissingCodeReference {
                    index: 0,
                    idea: "run every ticket at once".to_string(),
                }),
                "citation {citation} carries a suffix that is not a line range"
            );
        }
    }

    #[test]
    fn rejection_with_a_path_or_line_range_citation_is_accepted() {
        for citation in [
            "<REPO_ROOT>/crates/panel-protocol/src/dag.rs",
            "<REPO_ROOT>/crates/panel-protocol/src/dag.rs:12",
            "<REPO_ROOT>/crates/panel-protocol/src/dag.rs:12-30",
        ] {
            let mut evidenced = report(false);
            evidenced.rejected_from_mcp[0].code_reference = citation.to_string();

            assert_eq!(evidenced.validate(), Ok(()), "citation {citation}");
        }
    }

    #[test]
    fn fast_track_report_skips_the_external_proposal_rules() {
        let mut fast_track = report(true);
        fast_track.reality_checks.clear();
        fast_track.rejected_from_mcp.clear();

        assert_eq!(fast_track.validate(), Ok(()));
    }

    /// A degraded single-proposal round ran without any external proposal at all, so there is
    /// nothing to steelman, check against reality, or reject (P0-8).
    #[test]
    fn degraded_single_proposal_report_passes_without_external_evidence() {
        let degraded = degraded_report();

        assert!(degraded.mcp_proposal.is_none());
        assert!(degraded.reality_checks.is_empty());
        assert!(degraded.mcp_steelman_strengths.is_empty());
        assert!(degraded.rejected_from_mcp.is_empty());
        assert_eq!(degraded.validate(), Ok(()));
    }

    /// Degrading is only an exemption from the *external* proposal rules: the execution plan is
    /// still proven executable, so a degraded round cannot smuggle a deadlocked DAG through.
    #[test]
    fn degraded_report_still_proves_its_execution_plan() {
        let mut broken = degraded_report();
        broken.execution_plan.tickets[1].depends_on = vec!["T2".to_string()];

        assert!(matches!(
            broken.validate(),
            Err(ReportValidationError::InvalidExecutionPlan(
                DagValidationError::CycleDetected { .. }
            ))
        ));
    }

    /// `degraded_single_proposal` is not a blanket exemption: a report that carries an external
    /// proposal is held to the standard rules, because there was something to compare against.
    #[test]
    fn degraded_report_that_still_carries_an_mcp_proposal_meets_the_standard_rules() {
        let mut decorated = degraded_report();
        decorated.mcp_proposal = Some(proposal_body());

        assert_eq!(
            decorated.validate(),
            Err(ReportValidationError::MissingSteelmanStrengths)
        );
    }

    /// Standard mode is a real comparison, so the report cannot claim one happened while
    /// carrying no external proposal.
    #[test]
    fn standard_report_without_an_mcp_proposal_is_rejected() {
        let mut hollow = report(false);
        hollow.mcp_proposal = None;

        assert_eq!(
            hollow.validate(),
            Err(ReportValidationError::MissingMcpProposal)
        );
    }

    #[test]
    fn reality_check_without_a_repo_root_citation_is_rejected() {
        for citation in [
            "",
            "   ",
            "crates/panel-protocol/src/dag.rs:1",
            REPO_ROOT_PREFIX,
            "<REPO_ROOT>/../../etc/passwd",
            "<REPO_ROOT>/src/main.rs:abc",
        ] {
            let mut unverified = report(false);
            unverified.reality_checks[0].code_reference = citation.to_string();

            assert_eq!(
                unverified.validate(),
                Err(ReportValidationError::RealityCheckMissingCodeReference {
                    index: 0,
                    assumption: "tickets own disjoint globs".to_string(),
                }),
                "citation {citation:?} does not cite repository content"
            );
        }
    }

    #[test]
    fn reality_check_with_a_repo_root_citation_is_accepted() {
        for citation in [
            "<REPO_ROOT>/crates/panel-protocol/src/dag.rs",
            "<REPO_ROOT>/crates/panel-protocol/src/dag.rs:1",
            "<REPO_ROOT>/crates/panel-protocol/src/dag.rs:1-30",
        ] {
            let mut evidenced = report(false);
            evidenced.reality_checks[0].code_reference = citation.to_string();

            assert_eq!(evidenced.validate(), Ok(()), "citation {citation}");
        }
    }

    /// Every rejection entry that *is* present is still evidence-checked, whatever the mode: a
    /// fast-track or degraded report cannot slip an unevidenced dismissal through.
    #[test]
    fn present_rejections_are_still_evidence_checked_in_fast_track_and_degraded_reports() {
        let mut fast_track = report(true);
        fast_track.rejected_from_mcp[0].code_reference = "no evidence at all".to_string();
        assert_eq!(
            fast_track.validate(),
            Err(ReportValidationError::RejectionMissingCodeReference {
                index: 0,
                idea: "run every ticket at once".to_string(),
            })
        );

        let mut degraded = degraded_report();
        degraded.rejected_from_mcp = vec![RejectedIdea {
            idea: "run every ticket at once".to_string(),
            code_reference: "no evidence at all".to_string(),
            reason: "dependents would run before their dependencies".to_string(),
        }];
        assert_eq!(
            degraded.validate(),
            Err(ReportValidationError::RejectionMissingCodeReference {
                index: 0,
                idea: "run every ticket at once".to_string(),
            })
        );
    }

    #[test]
    fn non_executable_ticket_graph_is_reported_as_an_invalid_execution_plan() {
        let mut broken = report(false);
        broken.execution_plan.tickets[1].depends_on = vec!["T2".to_string()];

        assert!(matches!(
            broken.validate(),
            Err(ReportValidationError::InvalidExecutionPlan(
                DagValidationError::CycleDetected { .. }
            ))
        ));
    }
}
