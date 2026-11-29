//! The deterministic [`SolutionBackend`] double: every Stage 2 state transition, reproducible.
//!
//! `panel-hub` and the integration tests must be able to drive `submit_solution` through
//! `succeeded`, through one schema self-repair, through exhausted retries, and through a hang,
//! with no network and no Python. [`MockSolutionBackend`] answers from a mode table and records
//! every call together with the `schema_error_feedback` it was handed, so a test can assert the
//! wrapper passed the exact validation diagnostic.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use panel_protocol::{
    AssumptionProvenance, EstimatedScope, ProposalAssumption, ProposalBody, RiskMitigation,
    ScopeComplexity,
};

use crate::backend::{McpProposal, ProposalSource};
use crate::{BackendError, McpSolutionInput, SolutionBackend};

/// What a [`MockSolutionBackend`] answers, once per agreed call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockMode {
    /// Always a valid, source-tagged `McpProposal` with two classified assumptions.
    Valid,
    /// Truncated JSON first, a valid proposal on every later call.
    MalformedThenValid,
    /// A valid proposal whose `assumptions` is empty first, a valid one later.
    EmptyAssumptionsThenValid,
    /// Truncated JSON on every call, so the single retry is exhausted.
    AlwaysMalformed,
    /// Never answers, which the supervisor above it must treat as a timeout.
    Hang,
}

/// The `SolutionBackend` double used by `panel-hub` and the integration tests.
pub struct MockSolutionBackend {
    mode: MockMode,
    proposal: ProposalBody,
    calls: AtomicUsize,
    schema_error_feedback: Mutex<Vec<Option<String>>>,
}

impl MockSolutionBackend {
    /// A double that answers in `mode` with the canonical mock proposal.
    pub fn new(mode: MockMode) -> Self {
        Self::with_proposal(mode, mock_proposal_body())
    }

    /// A double that answers in `mode` with `proposal`.
    pub fn with_proposal(mode: MockMode, proposal: ProposalBody) -> Self {
        Self {
            mode,
            proposal,
            calls: AtomicUsize::new(0),
            schema_error_feedback: Mutex::new(Vec::new()),
        }
    }

    /// The proposal this double returns once it decides to cooperate.
    pub fn proposal(&self) -> ProposalBody {
        self.proposal.clone()
    }

    /// How many times the backend was invoked.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The `schema_error_feedback` handed to each invocation, in order.
    pub fn schema_error_feedback(&self) -> Vec<Option<String>> {
        self.schema_error_feedback
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// The body of the document this double emits on `attempt` (`0`-based) for `feedback`.
    fn document(&self, attempt: usize, feedback: Option<&str>) -> Result<String, BackendError> {
        // A re-ask is always answered with a repaired document, so the retry loop can be observed
        // succeeding; only `AlwaysMalformed` refuses to recover.
        let repaired = feedback.is_some();
        match self.mode {
            MockMode::Valid => Ok(valid_document(&self.proposal)),
            MockMode::MalformedThenValid if attempt == 0 => Ok(TRUNCATED_JSON.to_string()),
            MockMode::EmptyAssumptionsThenValid if attempt == 0 => {
                let mut body = self.proposal.clone();
                body.assumptions.clear();
                Ok(valid_document(&body))
            }
            MockMode::MalformedThenValid | MockMode::EmptyAssumptionsThenValid => {
                let _ = repaired;
                Ok(valid_document(&self.proposal))
            }
            MockMode::AlwaysMalformed => Ok(TRUNCATED_JSON.to_string()),
            MockMode::Hang => unreachable!("a hanging double never answers"),
        }
    }
}

/// JSON that parses as nothing, mimicking a model response cut off mid-object.
const TRUNCATED_JSON: &str = "{\"source\": \"solution_mcp\", \"understanding\": \"a proposal that";

#[async_trait]
impl SolutionBackend for MockSolutionBackend {
    async fn generate_proposal(
        &self,
        _input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError> {
        let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
        self.schema_error_feedback
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(schema_error_feedback.map(str::to_string));

        if self.mode == MockMode::Hang {
            std::future::pending::<()>().await;
        }

        self.document(attempt, schema_error_feedback)
    }
}

/// Serializes `body` as the source-tagged document a real runner emits.
fn valid_document(body: &ProposalBody) -> String {
    serde_json::to_string(&McpProposal {
        source: ProposalSource::SolutionMcp,
        body: body.clone(),
    })
    .expect("a proposal always serializes")
}

/// The canonical mock proposal: one premise the facts proved, one the model had to infer.
pub fn mock_proposal_body() -> ProposalBody {
    ProposalBody {
        understanding: "Expose a blind proposal endpoint over the MCP surface".to_string(),
        architecture_changes: vec![
            "supervise one Antigravity Python Runner subprocess per job".to_string()
        ],
        interface_and_data_flow: "hub submits a brief, polls task_id, reads the proposal"
            .to_string(),
        ux_or_interaction_design: "no new UI; the Stage 2 studio shows both proposals".to_string(),
        assumptions: vec![
            ProposalAssumption {
                statement: "SubmitSolutionArgs is already public in panel-protocol".to_string(),
                provenance: AssumptionProvenance::VerifiedInRepo,
            },
            ProposalAssumption {
                statement: "the external host can reach the Antigravity model endpoint".to_string(),
                provenance: AssumptionProvenance::Inferred,
            },
        ],
        risks_and_mitigations: vec![RiskMitigation {
            risk: "a hung runner burns a quota slot".to_string(),
            mitigation: "kill the runner process group at the job timeout".to_string(),
        }],
        estimated_scope: EstimatedScope {
            complexity: ScopeComplexity::Medium,
            modules_touched: vec!["<REPO_ROOT>/crates/solution-mcp".to_string()],
            estimated_ticket_count: 2,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> McpSolutionInput {
        crate::support::sample_input()
    }

    #[tokio::test]
    async fn valid_mode_emits_a_source_tagged_proposal() {
        let backend = MockSolutionBackend::new(MockMode::Valid);

        let raw = backend
            .generate_proposal(&input(), None)
            .await
            .expect("the double answers");

        let document: McpProposal = serde_json::from_str(&raw).expect("a tag plus a body");
        assert_eq!(document.source, ProposalSource::SolutionMcp);
        assert_eq!(document.body, backend.proposal());
        assert!(!document.body.assumptions.is_empty());
        assert_eq!(backend.calls(), 1);
        assert_eq!(backend.schema_error_feedback(), vec![None]);
    }

    #[tokio::test]
    async fn malformed_then_valid_recovers_on_the_second_call() {
        let backend = MockSolutionBackend::new(MockMode::MalformedThenValid);

        let first = backend
            .generate_proposal(&input(), None)
            .await
            .expect("answers");
        assert!(
            serde_json::from_str::<McpProposal>(&first).is_err(),
            "the first call is deliberately truncated"
        );

        let second = backend
            .generate_proposal(&input(), Some("the response is not valid JSON: EOF"))
            .await
            .expect("answers");
        assert!(
            serde_json::from_str::<McpProposal>(&second).is_ok(),
            "the repaired call is a valid document"
        );
        assert_eq!(
            backend.schema_error_feedback(),
            vec![
                None,
                Some("the response is not valid JSON: EOF".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn empty_assumptions_then_valid_recovers_on_the_second_call() {
        let backend = MockSolutionBackend::new(MockMode::EmptyAssumptionsThenValid);

        let first = backend
            .generate_proposal(&input(), None)
            .await
            .expect("answers");
        let empty: McpProposal = serde_json::from_str(&first).expect("still well-formed JSON");
        assert!(empty.body.assumptions.is_empty());

        let second = backend
            .generate_proposal(&input(), Some("proposal.assumptions must not be empty"))
            .await
            .expect("answers");
        let repaired: McpProposal = serde_json::from_str(&second).expect("well-formed JSON");
        assert!(!repaired.body.assumptions.is_empty());
    }

    #[tokio::test]
    async fn always_malformed_stays_malformed_however_often_it_is_asked() {
        let backend = MockSolutionBackend::new(MockMode::AlwaysMalformed);

        for _ in 0..3 {
            let raw = backend
                .generate_proposal(&input(), Some("fix it"))
                .await
                .expect("answers");
            assert!(serde_json::from_str::<McpProposal>(&raw).is_err());
        }
        assert_eq!(backend.calls(), 3);
    }

    #[tokio::test]
    async fn hang_mode_never_answers() {
        let backend = MockSolutionBackend::new(MockMode::Hang);

        let attempt = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            backend.generate_proposal(&input(), None),
        )
        .await;

        assert!(
            attempt.is_err(),
            "the double hangs until its supervisor gives up"
        );
        assert_eq!(backend.calls(), 1);
    }

    #[test]
    fn a_custom_proposal_is_returned_verbatim() {
        let mut body = mock_proposal_body();
        body.understanding = "a different reading of the brief".to_string();
        let backend = MockSolutionBackend::with_proposal(MockMode::Valid, body.clone());

        assert_eq!(backend.proposal(), body);
        let raw = valid_document(&backend.proposal());
        let document: McpProposal = serde_json::from_str(&raw).expect("a tag plus a body");
        assert_eq!(
            document.body.understanding,
            "a different reading of the brief"
        );
    }
}
