//! The pluggable high-compute reasoning backends behind [`SolutionBackend`](crate::SolutionBackend).
//!
//! `solution-mcp` never talks to a model directly: it asks a backend for one proposal and lets the
//! wrapper decide whether that text is a proposal this server may hand to `panel-hub`.
//!
//! * [`ValidatingBackendWrapper`] is the seam every response passes through. It enforces the
//!   [`ProposalBody`] schema, the [`ProposalSource::SolutionMcp`] provenance tag, and the
//!   non-empty `assumptions` invariant, and it re-asks the inner backend exactly once with the
//!   validation diagnostic before the job is allowed to fail.
//! * [`AgyCliBackend`] is the shipped backend: one stateless `agy --print` child process per job, in
//!   a fresh empty temp directory and its own process group, with the proposal read back from
//!   `stdout` under a byte cap (`docs/adr/0012-solution-mcp-uses-pure-rust-agy-cli-backend.md`).
//! * [`MockSolutionBackend`] is the deterministic double used by `panel-hub` and the integration
//!   tests, so every Stage 2 state transition is reproducible without the network.
//!
//! [`process_group`] holds the group-signalling helper the CLI backend depends on.

pub mod agy_cli;
pub mod mock;
// The process-group helper is shared with `panel-worker` through `panel-process`: one copy, so the
// two supervisors cannot drift.
pub use panel_process::process_group;
pub mod validating;

pub use agy_cli::{AgyCliBackend, AgyCliConfig};
pub use mock::{mock_proposal_body, MockMode, MockSolutionBackend};
pub use validating::{validate_output, ValidatingBackendWrapper};

use panel_protocol::ProposalBody;
use serde::{Deserialize, Serialize};

/// Which domain authored a proposal.
///
/// `solution-mcp` accepts exactly one of these, [`ProposalSource::SolutionMcp`], because a
/// `panel-worker` proposal must never reach this server and a synthesized proposal is Stage 2.3
/// work. The other variants exist so a misrouted document fails validation with a precise
/// diagnostic instead of an "unknown variant" parse error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalSource {
    /// Authored by the local `pi` agent in Stage 2.1 with full access to source code.
    Worker,
    /// Authored by this server in Stage 2.2 from sanitized facts alone.
    SolutionMcp,
    /// Authored by the Worker in Stage 2.3, merging both proposals.
    Synthesized,
}

impl ProposalSource {
    /// The wire spelling, used in validation diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::SolutionMcp => "solution_mcp",
            Self::Synthesized => "synthesized",
        }
    }
}

/// A proposal as it crosses the backend boundary: a [`ProposalBody`] tagged with its source.
///
/// The body fields are flattened, so a runner emits one object like
/// `{"source": "solution_mcp", "understanding": ..., "assumptions": [...]}`. The tag is what the
/// validating wrapper refuses to guess at: an untagged document is rejected rather than assumed to
/// be ours.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpProposal {
    /// Who authored the body; must be [`ProposalSource::SolutionMcp`] to be accepted.
    pub source: ProposalSource,
    /// The proposal itself.
    #[serde(flatten)]
    pub body: ProposalBody,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use panel_protocol::{GetSolutionStatusResult, McpJobStatus};

    use crate::job_manager::JobManager;
    use crate::support::{sample_brief, sample_repo_facts};
    use crate::token_auth::{AuthGrant, JobPermit, McpTokenConfig, TokenRegistry};

    use super::{MockMode, MockSolutionBackend, ProposalSource, ValidatingBackendWrapper};

    /// An authenticated Domain C caller with a one-job quota.
    fn grant() -> AuthGrant {
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-a",
            "mcp_live_test_token",
            1,
        ));
        registry
            .authenticate(Some("Bearer mcp_live_test_token"))
            .expect("the test token is registered")
    }

    fn permit() -> JobPermit {
        grant().try_acquire().expect("the quota has a free slot")
    }

    /// A job manager supervising the validating wrapper over `backend`, i.e. the production seam.
    fn manager_over(backend: Arc<MockSolutionBackend>) -> JobManager {
        JobManager::new(
            Arc::new(ValidatingBackendWrapper::new(backend)),
            Duration::from_secs(5),
        )
    }

    /// Polls the public status seam until the job is terminal, as a `panel-hub` client would.
    async fn await_terminal(manager: &JobManager, task_id: &str) -> GetSolutionStatusResult {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = manager
                    .status(task_id, "hub-client-a")
                    .expect("the task is known");
                if matches!(
                    status.status,
                    McpJobStatus::Succeeded | McpJobStatus::Failed
                ) {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the job reached a terminal state well before the test deadline")
    }

    #[tokio::test]
    async fn a_valid_backend_response_succeeds_the_job_after_one_call() {
        let backend = Arc::new(MockSolutionBackend::new(MockMode::Valid));
        let manager = manager_over(Arc::clone(&backend));

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let finished = await_terminal(&manager, &queued.task_id).await;

        assert_eq!(finished.status, McpJobStatus::Succeeded);
        assert_eq!(
            finished.proposal,
            Some(backend.proposal()),
            "the validated body reaches the job record"
        );
        assert_eq!(backend.calls(), 1, "a valid response is never retried");
    }

    #[tokio::test]
    async fn malformed_json_on_the_first_attempt_is_repaired_by_the_single_retry() {
        let backend = Arc::new(MockSolutionBackend::new(MockMode::MalformedThenValid));
        let manager = manager_over(Arc::clone(&backend));

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let finished = await_terminal(&manager, &queued.task_id).await;

        assert_eq!(
            finished.status,
            McpJobStatus::Succeeded,
            "the repaired second attempt succeeds the job: {:?}",
            finished.error
        );
        assert_eq!(backend.calls(), 2, "exactly one repair attempt is made");
        let feedback = backend.schema_error_feedback();
        assert_eq!(feedback[0], None, "the first attempt carries no feedback");
        let retry = feedback[1]
            .as_deref()
            .expect("the retry carries the validation diagnostic");
        assert!(
            retry.contains("not valid JSON") || retry.contains("McpProposal"),
            "the retry names the parse failure: {retry}"
        );
    }

    #[tokio::test]
    async fn empty_assumptions_on_the_first_attempt_are_repaired_by_the_single_retry() {
        let backend = Arc::new(MockSolutionBackend::new(
            MockMode::EmptyAssumptionsThenValid,
        ));
        let manager = manager_over(Arc::clone(&backend));

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let finished = await_terminal(&manager, &queued.task_id).await;

        assert_eq!(finished.status, McpJobStatus::Succeeded);
        let feedback = backend.schema_error_feedback();
        let retry = feedback[1]
            .as_deref()
            .expect("the retry carries a diagnostic");
        assert!(
            retry.contains("assumptions"),
            "the retry names the empty assumptions invariant: {retry}"
        );
    }

    #[tokio::test]
    async fn a_second_failure_fails_the_job_with_the_recorded_validation_diagnostic() {
        let backend = Arc::new(MockSolutionBackend::new(MockMode::AlwaysMalformed));
        let manager = manager_over(Arc::clone(&backend));

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let finished = await_terminal(&manager, &queued.task_id).await;

        assert_eq!(finished.status, McpJobStatus::Failed);
        assert_eq!(finished.proposal, None);
        assert_eq!(backend.calls(), 2, "the wrapper retries exactly once");
        let diagnostic = finished.error.expect("a diagnostic is recorded");
        assert!(
            diagnostic.contains("not valid JSON"),
            "the diagnostic records the schema failure: {diagnostic}"
        );
        assert!(
            diagnostic.contains("both attempts"),
            "the diagnostic records that the retry also failed: {diagnostic}"
        );
    }

    #[tokio::test]
    async fn a_backend_transport_error_is_not_retried() {
        let backend = Arc::new(MockSolutionBackend::new(MockMode::Hang));
        let manager = JobManager::new(
            Arc::new(ValidatingBackendWrapper::new(Arc::clone(&backend))),
            Duration::from_millis(50),
        );

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let finished = await_terminal(&manager, &queued.task_id).await;

        assert_eq!(finished.status, McpJobStatus::Failed);
        assert_eq!(
            backend.calls(),
            1,
            "a hung backend is a timeout, not a schema violation, so it is not retried"
        );
    }

    #[test]
    fn the_proposal_source_tag_round_trips_through_the_wire_form() {
        assert_eq!(ProposalSource::SolutionMcp.as_str(), "solution_mcp");
        assert_eq!(ProposalSource::Worker.as_str(), "worker");
        assert_eq!(ProposalSource::Synthesized.as_str(), "synthesized");
    }
}
