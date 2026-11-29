//! `ComparisonReport` anti-confirmation-bias invariants.
//!
//! Stage 2 compares the Worker's own proposal with the blind external `McpProposal`. Left
//! unchecked, a Worker could simply dismiss the external proposal — the failure this module
//! exists to prevent. [`ComparisonReport::validate`] therefore rejects a standard-mode report
//! that states no genuine external strengths, and rejects any evidence-based rejection whose
//! `code_reference` is not a `<REPO_ROOT>/path` citation of real repository code; see
//! `GLOSSARY.md` §3 for the vocabulary.
//!
//! Fast-track reports (`fast_track == true`) legitimately carry no external proposal, so the
//! steelman and rejection rules apply only to standard-mode reports. Every report, either way,
//! must carry the current Stage 2 schema version and an executable ticket graph.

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
    /// [`TicketDAGDraft::validate`](crate::domain::TicketDAGDraft::validate),
    /// [`ReportValidationError::UnsupportedSchemaVersion`] when `schema_version` is not
    /// [`STAGE2_SCHEMA_VERSION`], and, for `fast_track == false` reports,
    /// [`ReportValidationError::MissingSteelmanStrengths`],
    /// [`ReportValidationError::MissingRealityChecks`], or
    /// [`ReportValidationError::RejectionMissingCodeReference`].
    pub fn validate(&self) -> Result<(), ReportValidationError> {
        self.execution_plan.validate()?;

        if self.schema_version != STAGE2_SCHEMA_VERSION {
            return Err(ReportValidationError::UnsupportedSchemaVersion {
                expected: STAGE2_SCHEMA_VERSION,
                found: self.schema_version.clone(),
            });
        }

        if self.fast_track {
            return Ok(());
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
            }],
        }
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
        fast_track.rejected_from_mcp[0].code_reference = "no evidence at all".to_string();

        assert_eq!(fast_track.validate(), Ok(()));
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
