//! The single-retry schema self-repair wrapper every backend response passes through.
//!
//! A large model or a Python SDK run occasionally emits damaged JSON or silently drops the
//! `assumptions` list. `panel-hub` cannot tell a damaged proposal from a bad one, and a Stage 2.3
//! reality check on an unclassified premise is worthless, so acceptance is decided here rather
//! than downstream:
//!
//! 1. parse the raw stdout text as a [`McpProposal`] (a [`ProposalBody`] tagged with its source),
//! 2. refuse anything whose `source` is not [`ProposalSource::SolutionMcp`],
//! 3. refuse an empty `assumptions` list, and let serde refuse an unclassified provenance tag.
//!
//! A refusal is not fatal. [`ValidatingBackendWrapper`] re-asks the inner backend **exactly once**,
//! handing it the precise diagnostic in `schema_error_feedback`, and only a second refusal fails
//! the job. A transport failure is not a schema violation and is never retried.

use async_trait::async_trait;
use panel_protocol::ProposalBody;

use crate::backend::{McpProposal, ProposalSource};
use crate::{BackendError, McpSolutionInput, SolutionBackend};

/// The `assumptions` invariant, quoted verbatim back to the model on the repair attempt.
pub const EMPTY_ASSUMPTIONS: &str = "proposal.assumptions must not be empty; classify every \
     premise as verified_in_repo (backed by SanitizedRepoFacts.public_contracts) or inferred";

/// Parses one raw backend response into the [`ProposalBody`] the job manager records.
///
/// `Err` carries the exact diagnostic handed to the backend on the repair attempt, so a model can
/// act on it: it names the violated invariant, not merely "invalid output".
pub fn validate_output(raw: &str) -> Result<ProposalBody, String> {
    let document: McpProposal = serde_json::from_str(raw).map_err(|error| {
        format!("the response is not valid JSON for a source-tagged McpProposal: {error}")
    })?;

    if document.source != ProposalSource::SolutionMcp {
        return Err(format!(
            "proposal.source must be \"{}\", found \"{}\"",
            ProposalSource::SolutionMcp.as_str(),
            document.source.as_str()
        ));
    }
    if document.body.assumptions.is_empty() {
        return Err(EMPTY_ASSUMPTIONS.to_string());
    }

    Ok(document.body)
}

/// Enforces [`validate_output`] on a backend and re-asks it once when the answer is refused.
pub struct ValidatingBackendWrapper<B> {
    inner: B,
}

impl<B: SolutionBackend> ValidatingBackendWrapper<B> {
    /// Wraps `inner` so that every response it returns is validated before the job sees it.
    pub fn new(inner: B) -> Self {
        Self { inner }
    }

    /// The wrapped backend, for tests and diagnostics.
    pub fn inner(&self) -> &B {
        &self.inner
    }
}

#[async_trait]
impl<B: SolutionBackend> SolutionBackend for ValidatingBackendWrapper<B> {
    async fn generate_proposal(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError> {
        let first = self
            .inner
            .generate_proposal(input, schema_error_feedback)
            .await?;
        let first_diagnostic = match validate_output(&first) {
            Ok(body) => return Ok(normalize(body)),
            Err(diagnostic) => diagnostic,
        };

        // One repair attempt, carrying the exact diagnosis of the first refusal.
        let repaired = self
            .inner
            .generate_proposal(input, Some(&first_diagnostic))
            .await?;

        match validate_output(&repaired) {
            Ok(body) => Ok(normalize(body)),
            Err(second_diagnostic) => Err(BackendError::InvalidOutput(format!(
                "the backend output failed validation on both attempts; first: {first_diagnostic}; \
                 second: {second_diagnostic}"
            ))),
        }
    }
}

/// Re-serializes the validated body as a bare [`ProposalBody`], which is what the job manager and
/// `panel-hub` read: the source tag has served its purpose at this boundary.
fn normalize(body: ProposalBody) -> String {
    serde_json::to_string(&body).expect("a ProposalBody always serializes")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::backend::{mock_proposal_body, MockMode, MockSolutionBackend};
    use crate::support::sample_input;

    /// The full document a well-behaved runner emits.
    fn valid_document() -> String {
        serde_json::to_string(&McpProposal {
            source: ProposalSource::SolutionMcp,
            body: mock_proposal_body(),
        })
        .expect("serializes")
    }

    #[test]
    fn accepts_a_source_tagged_proposal_with_classified_assumptions() {
        let body = validate_output(&valid_document()).expect("a well-formed document");

        assert_eq!(body, mock_proposal_body());
        assert!(!body.assumptions.is_empty());
    }

    #[test]
    fn rejects_malformed_json() {
        let diagnostic = validate_output("{\"source\": \"solution_mcp\", \"understanding\":")
            .expect_err("truncated JSON is refused");

        assert!(
            diagnostic.contains("not valid JSON"),
            "the diagnostic names the parse failure: {diagnostic}"
        );
    }

    #[test]
    fn rejects_a_document_without_a_source_tag() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_document()).expect("valid JSON");
        value
            .as_object_mut()
            .expect("an object")
            .remove("source");

        let diagnostic = validate_output(&value.to_string()).expect_err("the tag is mandatory");
        assert!(
            diagnostic.contains("source"),
            "the diagnostic names the missing tag: {diagnostic}"
        );
    }

    #[test]
    fn rejects_a_proposal_authored_elsewhere() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_document()).expect("valid JSON");
        value["source"] = serde_json::json!("worker");

        let diagnostic = validate_output(&value.to_string()).expect_err("a worker proposal");

        assert!(
            diagnostic.contains("solution_mcp") && diagnostic.contains("worker"),
            "the diagnostic names both the required and the found source: {diagnostic}"
        );
    }

    #[test]
    fn rejects_empty_assumptions() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_document()).expect("valid JSON");
        value["assumptions"] = serde_json::json!([]);

        let diagnostic = validate_output(&value.to_string()).expect_err("empty assumptions");

        assert!(
            diagnostic.contains("assumptions must not be empty"),
            "the diagnostic quotes the invariant: {diagnostic}"
        );
        assert!(
            diagnostic.contains("verified_in_repo") && diagnostic.contains("inferred"),
            "and it names the two legal classifications: {diagnostic}"
        );
    }

    #[test]
    fn rejects_an_assumption_without_a_legal_classification() {
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_document()).expect("valid JSON");
        value["assumptions"][1]["provenance"] = serde_json::json!("guessed");

        let diagnostic =
            validate_output(&value.to_string()).expect_err("an unclassified premise is refused");

        assert!(
            diagnostic.contains("unknown variant") || diagnostic.contains("provenance"),
            "the diagnostic names the bad classification: {diagnostic}"
        );
    }

    #[tokio::test]
    async fn a_valid_response_is_returned_as_a_bare_proposal_body() {
        let mock = Arc::new(MockSolutionBackend::new(MockMode::Valid));
        let wrapper = ValidatingBackendWrapper::new(Arc::clone(&mock));

        let raw = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect("a valid response");

        let body: ProposalBody = serde_json::from_str(&raw)
            .expect("the job manager must be able to read the wrapper's output");
        assert_eq!(body, mock.proposal());
        assert_eq!(mock.calls(), 1);
    }

    #[tokio::test]
    async fn the_repair_attempt_receives_the_exact_validation_diagnostic() {
        let mock = Arc::new(MockSolutionBackend::new(MockMode::MalformedThenValid));
        let wrapper = ValidatingBackendWrapper::new(Arc::clone(&mock));

        let raw = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect("the repaired attempt is valid");

        assert!(serde_json::from_str::<ProposalBody>(&raw).is_ok());
        let feedback = mock.schema_error_feedback();
        assert_eq!(feedback.len(), 2, "exactly one repair attempt");
        let retry = feedback[1].clone().expect("the retry carries feedback");
        assert!(
            retry.contains("not valid JSON"),
            "the retry carries the precise diagnose of attempt one: {retry}"
        );
    }

    #[tokio::test]
    async fn two_refusals_become_an_invalid_output_error_naming_both_attempts() {
        let mock = Arc::new(MockSolutionBackend::new(MockMode::AlwaysMalformed));
        let wrapper = ValidatingBackendWrapper::new(Arc::clone(&mock));

        let error = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("both attempts were refused");

        assert!(
            matches!(error, BackendError::InvalidOutput(_)),
            "a schema refusal is InvalidOutput, not a transport failure: {error:?}"
        );
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("both attempts") && diagnostic.contains("not valid JSON"),
            "the diagnostic records both attempts: {diagnostic}"
        );
        assert_eq!(mock.calls(), 2, "there is no third attempt");
    }

    /// A backend that cannot be reached at all, to prove transport failures skip the retry.
    struct FailingBackend {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl SolutionBackend for FailingBackend {
        async fn generate_proposal(
            &self,
            _input: &McpSolutionInput,
            _schema_error_feedback: Option<&str>,
        ) -> Result<String, BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(BackendError::Transport("the runner could not be spawned".to_string()))
        }
    }

    #[tokio::test]
    async fn a_transport_failure_is_propagated_without_a_repair_attempt() {
        let backend = Arc::new(FailingBackend {
            calls: AtomicUsize::new(0),
        });
        let wrapper = ValidatingBackendWrapper::new(Arc::clone(&backend));

        let error = wrapper
            .generate_proposal(&sample_input(), None)
            .await
            .expect_err("the backend is unreachable");

        assert!(matches!(error, BackendError::Transport(_)));
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            1,
            "a schema repair cannot fix an unreachable runner"
        );
    }
}
