//! Asynchronous `solution-mcp` job lifecycle: `Queued` → `Running` → `Succeeded` / `Failed`.
//!
//! `panel-hub` must never block on external reasoning, so a submission only creates a record and
//! returns. One [`tokio`] task per job then drives a
//! [`SolutionBackend`](crate::SolutionBackend) under a hard `job_timeout`, which is the supervisor
//! that keeps a hung inference call from occupying a token's quota slot forever.
//!
//! The manager also keeps each job's [`McpSolutionInput`] and validated [`ProposalBody`], which is
//! what `refine_solution` replays when the Commander asks for another round.
//!
//! Four properties are load-bearing and each has its own seam:
//!
//! * **Tenant isolation.** A job belongs to the Domain C token that submitted it. [`JobManager::status`]
//!   and [`JobManager::refine`] take the caller's `token_id` and refuse a task it does not own, so a
//!   leaked `task_id` is not an IDOR: one token can neither read nor refine another's proposal.
//! * **Unguessable ids.** `task_<32 hex>` from the OS CSPRNG (128 bits), so a process restart cannot
//!   re-issue an id and a client cannot enumerate the id space.
//! * **Panic-safe quota.** Each job's [`JobPermit`] is a local of its own supervised task, never a
//!   field of the shared record map, so a backend that panics — or a task that is aborted — still
//!   returns the slot on the way out instead of shrinking the token's quota for the process lifetime.
//! * **Bounded memory.** Finished records are evicted beyond [`MAX_FINISHED_JOBS`], because a server
//!   that keeps every proposal it ever produced is a slow OOM.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use panel_protocol::{
    GetSolutionStatusResult, McpJobStatus, ProposalBody, RefineSolutionResult, RequirementBrief,
    SanitizedRepoFacts, SubmitSolutionResult,
};

use crate::diagnostics::job_transition;
use crate::token_auth::JobPermit;
use crate::{McpSolutionInput, RefinementContext, SolutionBackend};

/// How many finished jobs are retained so `get_solution_status` can still answer for them.
pub const MAX_FINISHED_JOBS: usize = 1_000;

/// How many backend attempts one job may make: the first, plus the wrapper's single repair retry.
const BACKEND_ATTEMPTS: u32 = 2;

/// The slack the outer supervisor adds on top of the attempts' own budget.
///
/// The backend already enforces its per-attempt timeout (and kills the process group), so the outer
/// timeout exists only to catch a backend that ignores it. Sizing it above the attempt budget is what
/// stops the repair attempt from racing the outer deadline and losing a reportable job.
const OUTER_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// Why a job request was refused before it could be enqueued.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobError {
    /// No job with that `task_id` is known.
    #[error("unknown task_id `{0}`")]
    UnknownTask(String),
    /// The task exists but belongs to a different Domain C token, so this caller may not see it.
    ///
    /// Task ids are 128 random bits, so this is a defence against a leaked id, not against
    /// enumeration.
    #[error("task `{0}` does not belong to this token")]
    ForeignTask(String),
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
    /// The `token_id` that submitted the job. It is the tenancy of the record: every read and every
    /// refinement must present the same token, and it is what the diagnostic lines name.
    token_id: String,
    /// When `submit`/`refine` accepted the job, so every transition can report its duration.
    accepted_at: Instant,
    /// When the job reached a terminal state; `None` while it is queued or running. Eviction order
    /// is this timestamp, so the oldest finished record is the first to go.
    finished_at: Option<Instant>,
}

struct Inner {
    backend: Arc<dyn SolutionBackend>,
    job_timeout: Duration,
    records: Mutex<HashMap<String, JobRecord>>,
    /// How many finished records may be retained before the oldest are evicted.
    max_finished: usize,
}

/// Owns every job's state and supervises one backend call per job.
#[derive(Clone)]
pub struct JobManager {
    inner: Arc<Inner>,
}

impl JobManager {
    /// Builds a manager that supervises `backend` with a hard `job_timeout` per job, keeping up to
    /// [`MAX_FINISHED_JOBS`] finished records.
    pub fn new(backend: Arc<dyn SolutionBackend>, job_timeout: Duration) -> Self {
        Self::with_limits(backend, job_timeout, MAX_FINISHED_JOBS)
    }

    /// Builds a manager with an explicit finished-record capacity.
    pub fn with_limits(
        backend: Arc<dyn SolutionBackend>,
        job_timeout: Duration,
        max_finished: usize,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                backend,
                job_timeout,
                records: Mutex::new(HashMap::new()),
                max_finished,
            }),
        }
    }

    /// Builds a manager whose outer timeout is derived from the backend's **per-attempt** budget.
    ///
    /// This is the constructor the binary uses. A backend that answers, is rejected once for schema
    /// reasons, and is asked again spends up to two attempt budgets; giving the outer supervisor one
    /// budget would kill the repair attempt instead of recording its outcome.
    pub fn with_attempt_budget(
        backend: Arc<dyn SolutionBackend>,
        attempt_timeout: Duration,
    ) -> Self {
        Self::new(backend, Self::outer_timeout_for(attempt_timeout))
    }

    /// The outer timeout [`Self::with_attempt_budget`] derives from a per-attempt budget, exposed so
    /// a startup banner and a test can state the same number without building a manager.
    pub fn outer_timeout_for(attempt_timeout: Duration) -> Duration {
        attempt_timeout * BACKEND_ATTEMPTS + OUTER_TIMEOUT_GRACE
    }

    /// The hard timeout one job is supervised under.
    pub fn job_timeout(&self) -> Duration {
        self.inner.job_timeout
    }

    /// Enqueues a blind proposal job and returns its id immediately; the backend runs in the
    /// background. The caller's [`JobPermit`] is held by the job until it finishes.
    pub fn submit(
        &self,
        brief: RequirementBrief,
        repo_facts: SanitizedRepoFacts,
        permit: JobPermit,
    ) -> SubmitSolutionResult {
        self.submit_with_constraints(brief, repo_facts, Vec::new(), permit)
    }

    /// Enqueues a blind proposal job carrying sanitized `/grill-with-docs` `clarified_constraints`.
    pub fn submit_with_constraints(
        &self,
        brief: RequirementBrief,
        repo_facts: SanitizedRepoFacts,
        clarified_constraints: Vec<String>,
        permit: JobPermit,
    ) -> SubmitSolutionResult {
        let input = McpSolutionInput {
            brief,
            repo_facts,
            focus_hints: Vec::new(),
            clarified_constraints,
            refinement_context: None,
        };
        let (task_id, status) = self.enqueue(input, permit);
        SubmitSolutionResult { task_id, status }
    }

    /// Enqueues a refinement of `previous_task_id`, replaying its brief, facts, and proposal
    /// together with the Commander's feedback.
    ///
    /// `caller_token_id` must be the token that submitted the previous round: refining is a read of
    /// that round's proposal, so a foreign token is refused exactly like an unknown task.
    pub fn refine(
        &self,
        previous_task_id: &str,
        human_feedback: String,
        conflict_constraints: Vec<String>,
        caller_token_id: &str,
        permit: JobPermit,
    ) -> Result<RefineSolutionResult, JobError> {
        let (brief, repo_facts, clarified_constraints, previous_proposal) = {
            let records = self.lock_records();
            let record = owned_record(&records, previous_task_id, caller_token_id)?;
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
                record.input.clarified_constraints.clone(),
                previous_proposal,
            )
        };

        let input = McpSolutionInput {
            brief,
            repo_facts,
            focus_hints: Vec::new(),
            clarified_constraints,
            refinement_context: Some(RefinementContext {
                previous_proposal,
                human_feedback,
                conflict_constraints,
            }),
        };

        let (task_id, status) = self.enqueue(input, permit);
        Ok(RefineSolutionResult { task_id, status })
    }

    /// Reports the live state of `task_id` to `caller_token_id`, which must own it.
    pub fn status(
        &self,
        task_id: &str,
        caller_token_id: &str,
    ) -> Result<GetSolutionStatusResult, JobError> {
        let records = self.lock_records();
        let record = owned_record(&records, task_id, caller_token_id)?;

        Ok(GetSolutionStatusResult {
            task_id: task_id.to_string(),
            status: record.status,
            proposal: record.proposal.clone(),
            error: record.error.clone(),
        })
    }

    /// Records the job as `queued` and starts its supervised background task.
    fn enqueue(&self, input: McpSolutionInput, permit: JobPermit) -> (String, McpJobStatus) {
        let task_id = random_task_id();
        let token_id = permit.token_id().to_string();
        let record = JobRecord {
            status: McpJobStatus::Queued,
            input,
            proposal: None,
            error: None,
            token_id: token_id.clone(),
            accepted_at: Instant::now(),
            finished_at: None,
        };

        self.lock_records().insert(task_id.clone(), record);
        // ADR-0004's third class of line: every job state transition, with token, task, state and
        // elapsed time, so an operator can reconstruct a job's history from the log collector.
        eprintln!("{}", job_transition(&task_id, &token_id, "queued", 0, None));
        let manager = self.clone();
        let spawned_id = task_id.clone();
        tokio::spawn(async move {
            // The token's concurrency slot is this task's local, not a field of the shared record:
            // however this task ends — normally, by panic, or by abort — the permit is dropped and
            // the slot returns to the token.
            let _permit = permit;
            manager.drive(spawned_id).await;
        });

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
            let trace = match records.get_mut(&task_id) {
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
                    record.finished_at = Some(Instant::now());
                    Some((
                        record.token_id.clone(),
                        record.accepted_at.elapsed().as_millis(),
                        record.status,
                        record.error.clone(),
                    ))
                }
                None => None,
            };
            evict_finished(&mut records, self.inner.max_finished);
            trace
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

/// The record of `task_id`, provided `caller_token_id` is the token that submitted it.
fn owned_record<'a>(
    records: &'a HashMap<String, JobRecord>,
    task_id: &str,
    caller_token_id: &str,
) -> Result<&'a JobRecord, JobError> {
    let record = records
        .get(task_id)
        .ok_or_else(|| JobError::UnknownTask(task_id.to_string()))?;
    if record.token_id != caller_token_id {
        return Err(JobError::ForeignTask(task_id.to_string()));
    }
    Ok(record)
}

/// Evicts the oldest finished records while more than `capacity` are retained, so a long-lived
/// server's memory is bounded by the number of jobs in flight, not by the number of jobs ever run.
///
/// Queued and running records are never evicted: their count is bounded by the tokens' quotas.
fn evict_finished(records: &mut HashMap<String, JobRecord>, capacity: usize) {
    let finished = records
        .values()
        .filter(|record| record.finished_at.is_some())
        .count();
    if finished <= capacity {
        return;
    }
    let mut oldest: Vec<(Instant, String)> = records
        .iter()
        .filter_map(|(task_id, record)| {
            record
                .finished_at
                .map(|finished_at| (finished_at, task_id.clone()))
        })
        .collect();
    oldest.sort_by_key(|(finished_at, _)| *finished_at);
    for (_, task_id) in oldest.into_iter().take(finished - capacity) {
        records.remove(&task_id);
    }
}

/// `task_<32 lowercase hex>`: 128 bits from the OS CSPRNG.
///
/// A counter would collide across restarts (a rebooted server re-issuing `task-000001` hands a
/// `panel-hub` client another brief's proposal) and would let a caller enumerate its neighbours'
/// jobs. Randomness fixes both in one move.
fn random_task_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the operating system CSPRNG is available");
    let mut task_id = String::with_capacity(5 + 32);
    task_id.push_str("task_");
    for byte in bytes {
        let _ = write!(task_id, "{byte:02x}");
    }
    task_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::{sample_brief, sample_proposal, sample_repo_facts, MockBackend};
    use crate::token_auth::{AuthGrant, McpTokenConfig, TokenRegistry};
    use panel_protocol::McpJobStatus;
    use std::time::Duration;

    const JOB_TIMEOUT: Duration = Duration::from_secs(5);

    /// The `token_id` of the caller every test acts as.
    const TOKEN_ID: &str = "hub-client-a";

    /// An authenticated Domain C caller with a one-job quota.
    fn grant() -> AuthGrant {
        registry_grant(TOKEN_ID, "mcp_live_test_token", 1)
    }

    fn registry_grant(token_id: &str, secret: &str, max_concurrent_jobs: usize) -> AuthGrant {
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            token_id,
            secret,
            max_concurrent_jobs,
        ));
        registry
            .authenticate(Some(&format!("Bearer {secret}")))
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
                let status = manager
                    .status(task_id, TOKEN_ID)
                    .expect("the task is owned by the caller");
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

        let live = manager
            .status(&queued.task_id, TOKEN_ID)
            .expect("the task is known");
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
        let manager = JobManager::new(MockBackend::failing("the agy CLI exploded"), JOB_TIMEOUT);

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let failed = wait_until(&manager, &queued.task_id, is_finished).await;

        assert_eq!(failed.status, McpJobStatus::Failed);
        assert_eq!(failed.proposal, None);
        assert_eq!(
            failed.error.as_deref(),
            Some("the agy CLI exploded"),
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
    async fn a_panicking_backend_still_hands_the_quota_slot_back() {
        let grant = grant();
        let manager = JobManager::new(MockBackend::panicking(), JOB_TIMEOUT);

        let _queued = manager.submit(
            sample_brief(),
            sample_repo_facts(),
            grant.try_acquire().expect("the only slot"),
        );
        assert_eq!(grant.active_jobs(), 1);

        tokio::time::timeout(Duration::from_secs(10), async {
            while grant.active_jobs() > 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the panic unwinds the job task, dropping the permit it owned");
        assert!(
            grant.try_acquire().is_ok(),
            "the token's quota is not consumed by a panicking backend"
        );
    }

    #[tokio::test]
    async fn task_ids_are_unpredictable_and_never_repeat_across_restarts() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let task_id = random_task_id();
            assert_eq!(
                task_id.len(),
                37,
                "`task_` plus 32 hex characters: {task_id}"
            );
            let hex = task_id
                .strip_prefix("task_")
                .expect("the documented prefix");
            assert!(
                hex.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "the id is lowercase hex: {task_id}"
            );
            assert!(seen.insert(task_id), "two ids collided");
        }
    }

    #[tokio::test]
    async fn two_managers_never_issue_the_same_task_id() {
        let first = JobManager::new(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT);
        let second = JobManager::new(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT);

        let a = first.submit(sample_brief(), sample_repo_facts(), permit());
        let b = second.submit(sample_brief(), sample_repo_facts(), permit());

        assert_ne!(
            a.task_id, b.task_id,
            "a restart must not re-issue a previous process's id"
        );
    }

    #[tokio::test]
    async fn status_of_another_tokens_task_is_refused() {
        let manager = JobManager::new(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT);
        let other = registry_grant("hub-client-b", "mcp_live_other_token", 1);

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        wait_until(&manager, &queued.task_id, is_finished).await;

        let refused = manager.status(&queued.task_id, other.token_id());

        assert_eq!(
            refused.unwrap_err(),
            JobError::ForeignTask(queued.task_id.clone()),
            "a leaked task_id is not an IDOR: the proposal stays with its tenant"
        );
        assert!(
            manager.status(&queued.task_id, TOKEN_ID).is_ok(),
            "and the owner still reads it"
        );
    }

    #[tokio::test]
    async fn refine_of_another_tokens_task_is_refused() {
        let manager = JobManager::new(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT);
        let other = registry_grant("hub-client-b", "mcp_live_other_token", 1);

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        wait_until(&manager, &queued.task_id, is_finished).await;

        let refused = manager.refine(
            &queued.task_id,
            "rewrite it".to_string(),
            Vec::new(),
            other.token_id(),
            other.try_acquire().expect("the other token's own slot"),
        );

        assert_eq!(
            refused.unwrap_err(),
            JobError::ForeignTask(queued.task_id.clone()),
            "another tenant's round cannot be refined, so its proposal cannot be read back"
        );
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
                TOKEN_ID,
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
            TOKEN_ID,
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
            TOKEN_ID,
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
            manager
                .status("task-that-never-existed", TOKEN_ID)
                .unwrap_err(),
            JobError::UnknownTask("task-that-never-existed".to_string())
        );
    }

    #[tokio::test]
    async fn concurrent_jobs_run_independently() {
        let backend = MockBackend::proposal(sample_proposal());
        let manager = JobManager::new(backend.clone(), JOB_TIMEOUT);
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            TOKEN_ID,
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

    #[tokio::test]
    async fn finished_jobs_beyond_the_capacity_are_evicted_oldest_first() {
        let manager =
            JobManager::with_limits(MockBackend::proposal(sample_proposal()), JOB_TIMEOUT, 2);
        let mut task_ids = Vec::new();
        for _ in 0..4 {
            let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
            wait_until(&manager, &queued.task_id, is_finished).await;
            task_ids.push(queued.task_id);
        }

        for evicted in &task_ids[..2] {
            assert_eq!(
                manager.status(evicted, TOKEN_ID).unwrap_err(),
                JobError::UnknownTask(evicted.clone()),
                "the oldest finished records are evicted so memory stays bounded"
            );
        }
        for kept in &task_ids[2..] {
            assert_eq!(
                manager
                    .status(kept, TOKEN_ID)
                    .expect("the recent job is kept")
                    .status,
                McpJobStatus::Succeeded
            );
        }
    }

    #[tokio::test]
    async fn the_outer_timeout_leaves_room_for_the_single_repair_attempt() {
        use std::sync::Arc;

        use crate::backend::ValidatingBackendWrapper;

        let per_attempt = Duration::from_millis(200);
        // Each attempt takes half a budget, so the two-attempt job needs 1.2 attempt budgets: an
        // outer timeout sized at one attempt would kill the repair instead of recording it.
        let backend: Arc<dyn SolutionBackend> = Arc::new(ValidatingBackendWrapper::new(
            MockBackend::slow_repair(per_attempt / 2),
        ));
        let manager = JobManager::with_attempt_budget(backend, per_attempt);

        assert_eq!(
            manager.job_timeout(),
            per_attempt * 2 + OUTER_TIMEOUT_GRACE,
            "the outer supervisor waits for both attempts plus its own grace"
        );

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit());
        let finished = wait_until(&manager, &queued.task_id, is_finished).await;

        assert_eq!(
            finished.status,
            McpJobStatus::Succeeded,
            "the repair attempt is not killed by the outer timeout: {:?}",
            finished.error
        );
        assert_eq!(finished.proposal, Some(sample_proposal()));
    }

    #[tokio::test]
    async fn a_running_record_is_never_evicted_and_a_finished_one_is() {
        let (backend, gate) = MockBackend::gated(sample_proposal());
        let manager = JobManager::with_limits(backend, JOB_TIMEOUT, 0);

        let held = manager.submit(sample_brief(), sample_repo_facts(), permit());
        gate.started.notified().await;
        assert_eq!(
            manager
                .status(&held.task_id, TOKEN_ID)
                .map(|status| status.status),
            Ok(McpJobStatus::Running),
            "a queued or running record is never evicted: its count is bounded by the quotas"
        );

        gate.release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match manager.status(&held.task_id, TOKEN_ID) {
                    Ok(status) => assert_ne!(
                        status.status,
                        McpJobStatus::Queued,
                        "the job only disappears once it is terminal"
                    ),
                    Err(error) => {
                        assert_eq!(
                            error,
                            JobError::UnknownTask(held.task_id.clone()),
                            "capacity zero retains no finished record at all"
                        );
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the finished record is evicted well before the test deadline");
    }
}
