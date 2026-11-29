//! Asynchronous `solution-mcp` job lifecycle: `Queued` → `Running` → `Succeeded` / `Failed`.
//!
//! `panel-hub` must never block on external reasoning, so a submission only creates a record and
//! returns. One [`tokio`] task per job then drives a
//! [`SolutionBackend`](crate::SolutionBackend) under a hard `job_timeout`, which is the supervisor
//! that keeps a hung inference call from occupying a token's quota slot forever.
//!
//! The manager also keeps each job's [`McpSolutionInput`] and validated [`ProposalBody`], which is
//! what `refine_solution` replays when the Commander asks for another round.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use panel_protocol::{
    GetSolutionStatusResult, McpJobStatus, ProposalBody, RefineSolutionResult, RequirementBrief,
    SanitizedRepoFacts, SubmitSolutionResult,
};

use crate::diagnostics::job_transition;
use crate::token_auth::JobPermit;
use crate::{McpSolutionInput, RefinementContext, SolutionBackend};

/// Why a job request was refused before it could be enqueued.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobError {
    /// No job with that `task_id` is known.
    #[error("unknown task_id `{0}`")]
    UnknownTask(String),
    /// The referenced round produced no proposal, so there is nothing to refine.
    #[error("task `{task_id}` has no proposal to refine; it is {status:?}")]
    NoProposalToRefine {
        /// The referenced job.
        task_id: String,
        /// Its current state.
        status: McpJobStatus,
    },
}

struct JobRecord {
    status: McpJobStatus,
    input: McpSolutionInput,
    proposal: Option<ProposalBody>,
    error: Option<String>,
    /// The token's concurrency slot, held until the job reaches a terminal state.
    permit: Option<JobPermit>,
    /// The `token_id` that submitted the job, for its diagnostic lines. Kept next to the permit
    /// because the permit is dropped at the terminal transition and the line is written after it.
    token_id: String,
    /// When `submit`/`refine` accepted the job, so every transition can report its duration.
    accepted_at: Instant,
}

struct Inner {
    backend: Arc<dyn SolutionBackend>,
    job_timeout: Duration,
    records: Mutex<HashMap<String, JobRecord>>,
    next_seq: AtomicU64,
}

/// Owns every job's state and supervises one backend call per job.
#[derive(Clone)]
pub struct JobManager {
    inner: Arc<Inner>,
}

impl JobManager {
    /// Builds a manager that supervises `backend` with a hard `job_timeout` per job.
    pub fn new(backend: Arc<dyn SolutionBackend>, job_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                backend,
                job_timeout,
                records: Mutex::new(HashMap::new()),
                next_seq: AtomicU64::new(1),
            }),
        }
    }

    /// Enqueues a blind proposal job and returns its id immediately; the backend runs in the
    /// background. The caller's [`JobPermit`] is held by the job until it finishes.
    pub fn submit(
        &self,
        brief: RequirementBrief,
        repo_facts: SanitizedRepoFacts,
        permit: JobPermit,
    ) -> SubmitSolutionResult {
        let input = McpSolutionInput {
            brief,
            repo_facts,
            focus_hints: Vec::new(),
            refinement_context: None,
        };
        let (task_id, status) = self.enqueue(input, permit);
        SubmitSolutionResult { task_id, status }
    }

    /// Enqueues a refinement of `previous_task_id`, replaying its brief, facts, and proposal
    /// together with the Commander's feedback.
    pub fn refine(
        &self,
        previous_task_id: &str,
        human_feedback: String,
        conflict_constraints: Vec<String>,
        permit: JobPermit,
    ) -> Result<RefineSolutionResult, JobError> {
        let (brief, repo_facts, previous_proposal) = {
            let records = self.lock_records();
            let record = records
                .get(previous_task_id)
                .ok_or_else(|| JobError::UnknownTask(previous_task_id.to_string()))?;
            // A round that itself refined another round inherits that round's proposal, so a chain
            // of refinements always has a previous proposal to build on.
            let previous_proposal = record
                .proposal
                .clone()
                .or_else(|| {
                    record
                        .input
                        .refinement_context
                        .as_ref()
                        .map(|context| context.previous_proposal.clone())
                })
                .ok_or_else(|| JobError::NoProposalToRefine {
                    task_id: previous_task_id.to_string(),
                    status: record.status,
                })?;
            (
                record.input.brief.clone(),
                record.input.repo_facts.clone(),
                previous_proposal,
            )
        };

        let input = McpSolutionInput {
            brief,
            repo_facts,
            focus_hints: Vec::new(),
            refinement_context: Some(RefinementContext {
                previous_proposal,
                human_feedback,
                conflict_constraints,
            }),
        };

        let (task_id, status) = self.enqueue(input, permit);
        Ok(RefineSolutionResult { task_id, status })
    }

    /// Reports the live state of `task_id`.
    pub fn status(&self, task_id: &str) -> Result<GetSolutionStatusResult, JobError> {
        let records = self.lock_records();
        let record = records
            .get(task_id)
            .ok_or_else(|| JobError::UnknownTask(task_id.to_string()))?;

        Ok(GetSolutionStatusResult {
            task_id: task_id.to_string(),
            status: record.status,
            proposal: record.proposal.clone(),
            error: record.error.clone(),
        })
    }

    /// Records the job as `queued` and starts its supervised background task.
    fn enqueue(&self, input: McpSolutionInput, permit: JobPermit) -> (String, McpJobStatus) {
        let seq = self.inner.next_seq.fetch_add(1, Ordering::SeqCst);
        let task_id = format!("task-{seq:06}");
        let token_id = permit.token_id().to_string();
        let record = JobRecord {
            status: McpJobStatus::Queued,
            input,
            proposal: None,
            error: None,
            permit: Some(permit),
            token_id: token_id.clone(),
            accepted_at: Instant::now(),
        };

        self.lock_records().insert(task_id.clone(), record);
        // ADR-0004's third class of line: every job state transition, with token, task, state and
        // elapsed time, so an operator can reconstruct a job's history from the log collector.
        eprintln!("{}", job_transition(&task_id, &token_id, "queued", 0, None));
        let manager = self.clone();
        let spawned_id = task_id.clone();
        tokio::spawn(async move { manager.drive(spawned_id).await });

        (task_id, McpJobStatus::Queued)
    }

    /// The single supervised backend call of one job, and its terminal transition.
    async fn drive(&self, task_id: String) {
        let (input, backend, job_timeout, token_id, elapsed_ms) = {
            let mut records = self.lock_records();
            match records.get_mut(&task_id) {
                Some(record) => {
                    record.status = McpJobStatus::Running;
                    (
                        record.input.clone(),
                        Arc::clone(&self.inner.backend),
                        self.inner.job_timeout,
                        record.token_id.clone(),
                        record.accepted_at.elapsed().as_millis(),
                    )
                }
                None => return,
            }
        };
        eprintln!(
            "{}",
            job_transition(&task_id, &token_id, "running", elapsed_ms, None)
        );

        let attempt =
            tokio::time::timeout(job_timeout, backend.generate_proposal(&input, None)).await;
        let outcome = match attempt {
            Err(_elapsed) => Err(format!(
                "job timed out after {}s; the backend call was abandoned",
                job_timeout.as_secs_f64()
            )),
            Ok(Err(error)) => Err(error.to_string()),
            Ok(Ok(raw)) => serde_json::from_str::<ProposalBody>(&raw)
                .map_err(|error| format!("backend output is not a valid ProposalBody: {error}")),
        };

        let trace = {
            let mut records = self.lock_records();
            match records.get_mut(&task_id) {
                Some(record) => {
                    match outcome {
                        Ok(proposal) => {
                            record.status = McpJobStatus::Succeeded;
                            record.proposal = Some(proposal);
                            record.error = None;
                        }
                        Err(diagnostic) => {
                            record.status = McpJobStatus::Failed;
                            record.proposal = None;
                            record.error = Some(diagnostic);
                        }
                    }
                    // Hand the token's concurrency slot back now that the job is terminal.
                    drop(record.permit.take());
                    Some((
                        record.token_id.clone(),
                        record.accepted_at.elapsed().as_millis(),
                        record.status,
                        record.error.clone(),
                    ))
                }
                None => None,
            }
        };
        // Written outside the lock: a log line is I/O, and no other job may wait on it.
        if let Some((token_id, elapsed_ms, status, error)) = trace {
            let state = match status {
                McpJobStatus::Succeeded => "succeeded",
                McpJobStatus::Failed => "failed",
                _ => "terminal",
            };
            eprintln!(
                "{}",
                job_transition(&task_id, &token_id, state, elapsed_ms, error.as_deref())
            );
        }
    }

    fn lock_records(&self) -> std::sync::MutexGuard<'_, HashMap<String, JobRecord>> {
        self.inner
            .records
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::{sample_brief, sample_proposal, sample_repo_facts, MockBackend};
    use crate::token_auth::{AuthGrant, McpTokenConfig, TokenRegistry};
    use panel_protocol::McpJobStatus;
    use std::time::Duration;

    const JOB_TIMEOUT: Duration = Duration::from_secs(5);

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

    /// Polls the public status seam until `predicate` holds, so the tests observe transitions
    /// exactly as a client would instead of peeking at manager internals.
    async fn wait_until(
        manager: &JobManager,
        task_id: &str,
        predicate: impl Fn(&GetSolutionStatusResult) -> bool,
    ) -> GetSolutionStatusResult {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = manager.status(task_id).expect("the task is known");
                if predicate(&status) {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the job reached the expected state well before the test deadline")
    }

    fn is_finished(status: &GetSolutionStatusResult) -> bool {
        matches!(
            status.status,
            McpJobStatus::Succeeded | McpJobStatus::Failed
        )
    }

    #[tokio::test]
    async fn submit_returns_queued_without_waiting_for_the_backend() {
        let (backend, gate) = MockBackend::gated(sample_proposal());
        let manager = JobManager::new(backend.clone(), JOB_TIMEOUT);

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());

        assert_eq!(queued.status, McpJobStatus::Queued);
        assert!(!queued.task_id.is_empty(), "a task id is issued at once");
        gate.started.notified().await;
        assert_eq!(
            backend.calls(),
            1,
            "the submission returns while the backend is still running"
        );

        let live = manager.status(&queued.task_id).expect("the task is known");
        assert_eq!(live.status, McpJobStatus::Running);
        assert_eq!(live.proposal, None);
        assert_eq!(live.error, None);

        gate.release.notify_one();
        let finished = wait_until(&manager, &queued.task_id, is_finished).await;
        assert_eq!(finished.status, McpJobStatus::Succeeded);
        assert_eq!(finished.proposal, Some(sample_proposal()));
        assert_eq!(finished.error, None);
    }

    #[tokio::test]
    async fn a_backend_error_marks_the_job_failed_with_its_diagnostic() {
        let manager = JobManager::new(
            MockBackend::failing("antigravity sdk exploded"),
            JOB_TIMEOUT,
        );

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let failed = wait_until(&manager, &queued.task_id, is_finished).await;

        assert_eq!(failed.status, McpJobStatus::Failed);
        assert_eq!(failed.proposal, None);
        assert_eq!(
            failed.error.as_deref(),
            Some("antigravity sdk exploded"),
            "the backend diagnostic is surfaced verbatim"
        );
    }

    #[tokio::test]
    async fn output_that_is_not_a_proposal_body_marks_the_job_failed() {
        let manager = JobManager::new(MockBackend::raw("{\"oops\": true}"), JOB_TIMEOUT);

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let failed = wait_until(&manager, &queued.task_id, is_finished).await;

        assert_eq!(failed.status, McpJobStatus::Failed);
        let diagnostic = failed.error.expect("a diagnostic is recorded");
        assert!(
            diagnostic.contains("ProposalBody"),
            "the diagnostic names the expected schema: {diagnostic}"
        );
    }

    #[tokio::test]
    async fn a_job_that_exceeds_its_timeout_is_marked_failed() {
        let (backend, gate) = MockBackend::gated(sample_proposal());
        let manager = JobManager::new(backend, Duration::from_millis(40));

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        gate.started.notified().await;
        let failed = wait_until(&manager, &queued.task_id, is_finished).await;

        assert_eq!(failed.status, McpJobStatus::Failed);
        let diagnostic = failed.error.expect("a diagnostic is recorded");
        assert!(
            diagnostic.contains("timed out"),
            "the timeout is named in the diagnostic: {diagnostic}"
        );
    }

    #[tokio::test]
    async fn the_quota_slot_is_released_when_the_job_finishes() {
        let grant = grant();
        let manager = JobManager::new(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT);

        let queued = manager.submit(
            sample_brief(),
            sample_repo_facts(),
            grant.try_acquire().expect("the quota has a free slot"),
        );
        assert_eq!(grant.active_jobs(), 1, "the job holds the only slot");
        assert!(grant.try_acquire().is_err(), "and the quota is saturated");

        wait_until(&manager, &queued.task_id, is_finished).await;
        assert_eq!(
            grant.active_jobs(),
            0,
            "a finished job hands its slot back to the token"
        );
        assert!(grant.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn refine_enqueues_a_job_carrying_the_previous_round_and_the_feedback() {
        let backend = MockBackend::proposal(sample_proposal());
        let manager = JobManager::new(backend.clone(), JOB_TIMEOUT);

        let first = manager.submit(sample_brief(), sample_repo_facts(), permit());
        wait_until(&manager, &first.task_id, is_finished).await;

        let refined = manager
            .refine(
                &first.task_id,
                "keep the SQLite WAL, drop the extra crate".to_string(),
                vec!["<REPO_ROOT>/crates/panel-hub/src/db.rs:12 forbids a second pool".to_string()],
                permit(),
            )
            .expect("the previous round succeeded, so it can be refined");

        assert_ne!(refined.task_id, first.task_id, "a new round is a new job");
        assert_eq!(refined.status, McpJobStatus::Queued);
        wait_until(&manager, &refined.task_id, is_finished).await;

        let inputs = backend.inputs();
        assert_eq!(inputs.len(), 2, "the backend saw both rounds");
        assert_eq!(inputs[0].refinement_context, None, "round 1 is blind");
        assert_eq!(inputs[1].brief, sample_brief());
        assert_eq!(inputs[1].repo_facts, sample_repo_facts());
        assert_eq!(
            inputs[1].refinement_context,
            Some(RefinementContext {
                previous_proposal: sample_proposal(),
                human_feedback: "keep the SQLite WAL, drop the extra crate".to_string(),
                conflict_constraints: vec![
                    "<REPO_ROOT>/crates/panel-hub/src/db.rs:12 forbids a second pool".to_string()
                ],
            })
        );
    }

    #[tokio::test]
    async fn refine_of_an_unknown_task_is_rejected() {
        let manager = JobManager::new(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT);

        let refused = manager.refine(
            "task-that-never-existed",
            "feedback".to_string(),
            Vec::new(),
            permit(),
        );

        assert_eq!(
            refused.unwrap_err(),
            JobError::UnknownTask("task-that-never-existed".to_string())
        );
    }

    #[tokio::test]
    async fn refine_of_a_job_without_a_proposal_is_rejected() {
        let manager = JobManager::new(MockBackend::failing("no backend"), JOB_TIMEOUT);

        let failed_task = manager.submit(sample_brief(), sample_repo_facts(), permit());
        wait_until(&manager, &failed_task.task_id, is_finished).await;

        let refused = manager.refine(
            &failed_task.task_id,
            "feedback".to_string(),
            Vec::new(),
            permit(),
        );

        assert!(
            matches!(refused.unwrap_err(), JobError::NoProposalToRefine { .. }),
            "a failed round carries no proposal, so there is nothing to refine"
        );
    }

    #[tokio::test]
    async fn status_of_an_unknown_task_is_rejected() {
        let manager = JobManager::new(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT);

        assert_eq!(
            manager.status("task-that-never-existed").unwrap_err(),
            JobError::UnknownTask("task-that-never-existed".to_string())
        );
    }

    #[tokio::test]
    async fn concurrent_jobs_run_independently() {
        let backend = MockBackend::proposal(sample_proposal());
        let manager = JobManager::new(backend.clone(), JOB_TIMEOUT);
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-a",
            "mcp_live_test_token",
            4,
        ));
        let grant = registry
            .authenticate(Some("Bearer mcp_live_test_token"))
            .expect("registered");

        let task_ids: Vec<String> = (0..3)
            .map(|_| {
                manager
                    .submit(
                        sample_brief(),
                        sample_repo_facts(),
                        grant.try_acquire().expect("within quota"),
                    )
                    .task_id
            })
            .collect();

        for task_id in &task_ids {
            let finished = wait_until(&manager, task_id, is_finished).await;
            assert_eq!(finished.status, McpJobStatus::Succeeded);
        }
        assert_eq!(backend.calls(), 3, "every queued job reached the backend");
    }
}
