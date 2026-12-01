//! Stage 3 two-phase verification and the Stage 4 sign-off package.
//!
//! `GLOSSARY.md` §4 defines Stage 3 as concurrent tickets that each land in a requirement's
//! **Integration Branch** (`panel/<brief_id>/integration`) through *two* verification passes, and
//! Stage 4 as the sanitized **Acceptance Bundle** the Commander signs off. This module is that
//! engine:
//!
//! ```text
//! start_stage3 ─▶ panel/<brief_id>/integration at the brief's base commit
//!
//! run_ticket ─▶ ticket worktree `<worktrees>/<project_id>/<brief_id>-<ticket_id>`
//!                   │  spawn Stage3Ticket session ─▶ prompt
//!                   │
//!         Phase A (`VerifyingTicket`)   git diff --name-only ⊂ owned_paths
//!                   │                   ticket.verify_cmds
//!                   │  failure ─▶ inject_feedback ─▶ (≤ max_verify_retries)
//!                   ▼
//!         Phase B (`MergingIntegration`)  IntegrationMergeLock
//!                   │  merge integration head ─▶ ticket.verify_cmds ─▶ fast-forward
//!                   │  conflict / regression ─▶ release lock, inject_feedback, Phase A again
//!                   ▼
//!         remove the ticket worktree ─▶ WorkerEvent::TicketSucceeded
//!
//! stage4_accept ─▶ global_acceptance_cmds on the integration branch ─▶ AcceptanceBundle
//!                   │  git diff --numstat + ContractDiffSummary + VerifyReport
//!                   ▼  Sanitizer::scrub_and_validate ─▶ WorkerEvent::AcceptanceBundleReady
//! finalize_acceptance ─▶ LocalMerge (ref fast-forward) or TagArchive
//! ```
//!
//! # Phase A is a boundary check, not a style check
//!
//! Phase A answers exactly two questions about the agent's work: *did every modified file stay
//! inside [`TicketSpec::owned_paths`]*, and *do [`TicketSpec::verify_cmds`] pass*. The boundary test
//! reuses [`panel_protocol::globs_overlap`] — the very function `TicketDAGDraft::validate` used to
//! prove two concurrent tickets cannot collide. A concrete path is a glob with no wildcards, so
//! "does this path match this pattern" is "do their languages intersect", and the validator and the
//! verifier therefore cannot drift apart on what a pattern means.
//!
//! The diff is taken against the merge base of the ticket worktree and the integration branch, not
//! against a recorded base commit: a ticket that has already merged (or rebased onto) the
//! integration head would otherwise look as if it had modified every file its neighbours touched.
//!
//! # Phase A and Phase B both repair, neither escalates
//!
//! `docs/specs/m4-panel-worker.md` §"Problem Statement" puts the target plainly: ~80% of Stage 3
//! failures (a missing import, an out-of-bounds edit, a merge conflict) are repairable by the agent
//! that made them, and turning each one into a human `AttentionCard` defeats the workflow. So both
//! phases feed a **sanitized** diagnosis back into the *same warm session* and retry, up to
//! [`TicketSpec::max_verify_retries`] (defaulting to [`MAX_VERIFY_RETRIES`]). Only an exhausted
//! budget produces `TicketStatus::Failed` + `WorkerEvent::TicketFailed`, which is the escalation
//! signal the Hub turns into a card.
//!
//! The diagnosis goes in through [`ManagedAgentSession::inject_feedback`], which
//! `docs/specs/m6-agent-plugins.md` (user story 10) defines as the steering-prompt seam for exactly
//! "Phase A verification failures and Phase B merge conflicts": it reaches the same conversation as
//! [`ManagedAgentSession::send_prompt`] without starting a new one, so a repair never pays for a
//! fresh context.
//!
//! # Why the merge lock is released before the repair prompt
//!
//! `IntegrationMergeLock` exists so two tickets never move `panel/<brief_id>/integration` at once.
//! It does **not** cover the repair: the lock is dropped the moment Phase B decides it cannot
//! merge, so a neighbouring ticket can advance the integration branch while this one is being
//! repaired — which is the whole point of the lock being short.
//!
//! On a conflict Phase B aborts the dirty merge state (`git merge --abort`) before returning, so the
//! ticket's worktree is back at the agent's own commit and the agent is told which integration
//! commit it must absorb. Absorbing it (a merge or a rebase, the agent's choice) makes the
//! integration head an ancestor of the ticket branch, which Phase B then detects and fast-forwards.
//!
//! # Stage 4 fails closed
//!
//! The bundle is the one Stage 4 artifact that leaves the workstation, and every string in it —
//! file paths, contract signatures, command log tails — has already passed
//! [`Sanitizer::scrub_value`] on the way in (see [`VerifyLoop::scrubbed_text`]). The whole bundle is
//! then run through [`Sanitizer::scrub_and_validate`] once more before it is queued, and a violation
//! is an error rather than a warning: a sign-off package that carries a credential is not published
//! at all.
//!
//! # Local finalization never touches the developer's checkout
//!
//! `FinalizeAcceptance` moves refs only: `LocalMerge` fast-forwards `target_branch` to the accepted
//! integration commit, `TagArchive` writes `refs/tags/panel/<brief_id>/accepted`. Neither checks a
//! branch out in the main working tree, so signing a requirement off cannot disturb the files the
//! developer is editing. A `target_branch` that has moved on independently is reported as
//! [`VerifyLoopError::NotFastForward`] instead of being merged behind the Commander's back.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use panel_protocol::{
    AcceptanceBundle, AcceptanceBundleReadyEvent, AcceptanceFinalizeFailedEvent,
    AttentionResolution, ContractChange, ContractDiffSummary, FileDiffSummary,
    FinalizeAcceptanceCommand, FinalizeAcceptanceMode, TicketFailedEvent, TicketSpec, TicketStatus,
    TicketStatusChangedEvent, TicketSucceededEvent, VerifyCmdResult, VerifyPhase, VerifyReport,
    WorkerEvent, WorkerEventEnvelope,
};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::{broadcast, OwnedMutexGuard};

use crate::daemon::{LiveSessionGuard, SessionRegistry};
use crate::drivers::{
    AgentDriver, AgentSessionProfile, AgentTelemetryEvent, DriverError, ManagedAgentSession,
    SpawnConfig,
};
use crate::hub_link::{HubLinkError, OutboundEventSink};
use crate::now_unix_millis;
use crate::sanitizer::{Sanitizer, SanitizerError, SanitizerViolation, REPO_ROOT_PLACEHOLDER};
use crate::worktree_mgr::{
    TicketWorktreeGuard, WorktreeError, WorktreeManager, PANEL_BRANCH_PREFIX,
};

/// Automated self-repair budget per ticket when [`TicketSpec::max_verify_retries`] is `0`.
///
/// `docs/specs/m4-panel-worker.md` fixes the number at three: enough for the common
/// out-of-bounds → test-failure → green sequence, small enough that a genuinely broken ticket
/// reaches the Commander quickly.
pub const MAX_VERIFY_RETRIES: u32 = 3;

/// How long one agent turn may run before the session is aborted and the ticket fails.
pub const DEFAULT_AGENT_TURN_TIMEOUT: Duration = Duration::from_secs(1800);

/// How long one `verify_cmds` entry may run before it is killed and reported as a failure.
pub const DEFAULT_VERIFY_CMD_TIMEOUT: Duration = Duration::from_secs(900);

/// The file name of the durable "this requirement's Stage 4 offer was made" marker.
///
/// It sits beside the requirement's ledger directories (`expected/`, `tickets/`), never inside them:
/// the expected set's file *names* are ticket ids, so a marker there would be read back as a ticket
/// the brief owes and Stage 4 would wait on it forever.
const STAGE4_OFFER_MARKER: &str = "stage4-offered";

/// How many trailing lines of a command's output travel in a [`VerifyReport::results`] tail.
pub const DEFAULT_LOG_TAIL_LINES: usize = 30;

/// Byte cap on one sanitized log tail, so a pathological command cannot bloat the sign-off package.
pub const LOG_TAIL_MAX_BYTES: usize = 4096;

/// Directory-name suffix of the Stage 4 acceptance checkout beside the ticket worktrees.
pub const ACCEPTANCE_CHECKOUT_SUFFIX: &str = "acceptance";

/// Directory-name suffix of the Stage 4 finalize-merge temporary checkout beside the ticket worktrees.
pub const FINALIZE_CHECKOUT_SUFFIX: &str = "finalize";

/// The process exit code reported for a `verify_cmds` entry that hit [`VerifyLoop::verify_cmd_timeout`].
///
/// `124` is what GNU `timeout` uses, so a report cannot be mistaken for a command that ran and
/// failed on its own terms.
pub const TIMEOUT_EXIT_CODE: i32 = 124;

/// The identity the daemon commits with when it captures an agent's uncommitted work.
///
/// A ticket worktree belongs to `panel-worker`, not to the developer, and a host whose Git has no
/// `user.email` configured must not turn "the agent forgot to commit" into a failed ticket. Uses
/// `.invalid` (RFC 2606) rather than `.local` so a commit author line never trips the sanitizer's
/// L2 private-network rule.
const DAEMON_GIT_IDENTITY: [&str; 4] = [
    "-c",
    "user.name=panel-worker",
    "-c",
    "user.email=panel-worker@panel.invalid",
];

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why Stage 3 or Stage 4 could not be carried out.
///
/// [`Self::RetryBudgetExhausted`] is the only variant that means "this ticket needs the Commander":
/// every other one is a local, explainable failure of the loop itself. A ticket that exhausts its
/// budget has already had `TicketStatus::Failed` and `WorkerEvent::TicketFailed` emitted by the time
/// this is returned, so the caller escalates from the event, not from the error.
#[derive(Debug, thiserror::Error)]
pub enum VerifyLoopError {
    /// The worktree layer failed.
    #[error("the worktree layer failed: {0}")]
    Worktree(#[from] WorktreeError),
    /// The managed agent could not be spawned, prompted, or stopped.
    #[error("the Stage 3 managed session failed: {0}")]
    Driver(#[from] DriverError),
    /// The completion event could not be buffered for the Hub.
    #[error("a Stage 3 event could not be queued for the Hub: {0}")]
    Outbound(#[from] HubLinkError),
    /// A `git` invocation failed.
    #[error("`{command}` failed{}: {stderr}", .status.map(|code| format!(" with exit code {code}")).unwrap_or_default())]
    Git {
        /// The command line, with its working directory.
        command: String,
        /// The exit code, when the process exited.
        status: Option<i32>,
        /// Git's stderr, which is the actionable part.
        stderr: String,
    },
    /// A filesystem operation failed.
    #[error("{path} could not be used: {source}")]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The request does not describe a runnable ticket.
    #[error("the Stage 3 request is unusable: {0}")]
    InvalidRequest(String),
    /// The ticket state machine refused a transition this loop attempted.
    ///
    /// The loop only ever walks `Running → VerifyingTicket → MergingIntegration → Succeeded` and the
    /// two repair edges back to `Running`, so this variant can only fire if `panel-protocol` and this
    /// module disagree about the Stage 3 state machine — a contract bug worth surfacing, not hiding.
    #[error("ticket {ticket_id} cannot move {from:?} → {to:?}: {detail}")]
    IllegalTransition {
        /// The ticket that could not move.
        ticket_id: String,
        /// The state it was in.
        from: TicketStatus,
        /// The state the loop attempted.
        to: TicketStatus,
        /// The protocol's own explanation.
        detail: String,
    },
    /// `pi` **rejected** a command (`{"type":"response","success":false,…}`), so the run never
    /// started.
    ///
    /// Waiting for `agent_end` after a rejection waits out the whole turn timeout: the rejection is
    /// the only signal the run will not begin (`crate::drivers::AgentTelemetryEvent::CommandRejected`).
    #[error("session {session_id} on ticket {ticket_id} had its command rejected by pi: {error}")]
    AgentCommandRejected {
        /// The ticket being implemented.
        ticket_id: String,
        /// The session whose command was rejected.
        session_id: String,
        /// `pi`'s own message, verbatim. Whoever reports this to the Hub renders a sanitized
        /// summary of it (as `Stage2RunError::RejectedPrompt` does), so it is not pre-scrubbed here.
        error: String,
    },
    /// The agent did not finish its turn inside [`VerifyLoop::agent_turn_timeout`].
    #[error(
        "session {session_id} running ticket {ticket_id} did not finish its turn within {after:?}"
    )]
    AgentTurnTimedOut {
        /// The ticket being implemented.
        ticket_id: String,
        /// The session that hung.
        session_id: String,
        /// The timeout that elapsed.
        after: Duration,
    },
    /// Phase A and Phase B together spent the ticket's self-repair budget.
    #[error("ticket {ticket_id} exhausted its {attempts}-attempt self-repair budget: {reason}")]
    RetryBudgetExhausted {
        /// The ticket that failed.
        ticket_id: String,
        /// How many repair prompts were sent before giving up.
        attempts: u32,
        /// The last diagnosis, already sanitized.
        reason: String,
    },
    /// Stage 4 was asked to bundle a brief whose tickets have not all succeeded.
    #[error("brief {brief_id} is not ready for acceptance; missing: {missing:?}")]
    TicketsIncomplete {
        /// The requirement.
        brief_id: String,
        /// The tickets that have not reported `Succeeded`.
        missing: Vec<String>,
    },
    /// A Stage 4 output still carried a blocking sanitizer violation.
    #[error("the acceptance bundle was rejected by the sanitizer: {0}")]
    Sanitizer(#[from] SanitizerError),
    /// `FinalizeAcceptance` named a commit the integration branch no longer points at.
    #[error("finalize was requested for {signed_off} but {integration_branch} is at {actual}")]
    SignedOffCommitMismatch {
        /// `panel/<brief_id>/integration`.
        integration_branch: String,
        /// The commit the Commander signed off.
        signed_off: String,
        /// Where the branch actually is.
        actual: String,
    },
    /// `target_branch` has commits the integration branch does not contain.
    #[error("{target_branch} at {target_head} cannot fast-forward to {integration_commit_sha}")]
    NotFastForward {
        /// The local branch that was to receive the work.
        target_branch: String,
        /// Its current head.
        target_head: String,
        /// The accepted integration commit.
        integration_commit_sha: String,
    },
    /// Merging the signed-off integration commit into `target_branch` hit a Git merge conflict.
    ///
    /// The merge was aborted cleanly, `target_branch` was left untouched, and
    /// `WorkerEvent::AcceptanceFinalizeFailed` has already been queued for the Hub.
    #[error("merging {integration_commit_sha} into {target_branch} at {target_head} conflicted: {reason}")]
    MergeConflict {
        /// The local branch that was left untouched.
        target_branch: String,
        /// Its unchanged head commit.
        target_head: String,
        /// The accepted integration commit that could not merge cleanly.
        integration_commit_sha: String,
        /// Conflicted repository-relative paths.
        files: Vec<String>,
        /// Sanitized diagnostic queued in `AcceptanceFinalizeFailed`.
        reason: String,
    },
    /// `TagArchive` would have overwritten an existing tag.
    #[error("tag {tag} already exists; refusing to move it")]
    TagExists {
        /// The tag that is already taken.
        tag: String,
    },
}

impl VerifyLoopError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

// ---------------------------------------------------------------------------
// The integration merge lock
// ---------------------------------------------------------------------------

/// The process-wide serialisation point for one requirement's integration branch.
///
/// `GLOSSARY.md` §4 calls it `IntegrationMergeLock`: ticket Phase B passes merge into
/// `panel/<brief_id>/integration` **serially**, because two simultaneous `update-ref` calls on one
/// branch can only end in one of them losing. The lock is per `(project_id, brief_id)` — never
/// global — so two requirements, or two projects, still merge in parallel.
///
/// A [`tokio::sync::Mutex`] rather than a barrier, because a Phase B is short (merge, run the
/// ticket's commands, move one ref) and a fair async mutex queues the waiting tickets in arrival
/// order instead of stampeding.
#[derive(Debug, Clone, Default)]
pub struct IntegrationMergeLock {
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl IntegrationMergeLock {
    /// A fresh, empty lock registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// The key one requirement's lock is filed under.
    pub fn key(project_id: &str, brief_id: &str) -> String {
        format!("{project_id}/{brief_id}")
    }

    /// Acquire `key`, waiting for whoever holds it.
    ///
    /// The guard is owned (`'static`), so a caller can hold it across an `await` in a task of its
    /// own without threading a borrow through the call chain.
    pub async fn acquire(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(
                locks
                    .entry(key.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        lock.lock_owned().await
    }

    /// True when nothing holds `key` right now; a diagnostic, never a substitute for [`Self::acquire`].
    pub fn is_held(&self, key: &str) -> bool {
        let lock = {
            let locks = self
                .locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            locks.get(key).map(Arc::clone)
        };
        lock.is_some_and(|lock| lock.try_lock().is_err())
    }
}

// ---------------------------------------------------------------------------
// Requests and outcomes
// ---------------------------------------------------------------------------

/// Everything Stage 3 needs to open a requirement's integration branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage3Request {
    /// The bound project, which decides where the worktrees live.
    pub project_id: String,
    /// The requirement whose integration branch is opened.
    pub brief_id: String,
    /// The commit the integration branch is created at (the brief's base commit).
    pub base_commit_sha: String,
}

/// What [`VerifyLoop::start_stage3`] left in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage3Start {
    /// `panel/<brief_id>/integration`.
    pub integration_branch: String,
    /// The brief's base commit.
    pub base_commit_sha: String,
    /// The integration branch's head after the call: `base_commit_sha` for a fresh branch, the
    /// already-merged head when an earlier Stage 3 run is being resumed.
    pub integration_head_sha: String,
}

/// One dispatched ticket to implement and land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketRunRequest {
    /// The bound project, which decides where the worktree lives.
    pub project_id: String,
    /// The frozen work item.
    pub ticket: TicketSpec,
    /// The Commander's answer, when this run is an **Escalation Resume** (`GLOSSARY.md` §4).
    ///
    /// `None` on a first dispatch. `Some` when the Hub re-dispatched the ticket after answering the
    /// escalation the previous session raised, and it is what the fresh session's prompt starts
    /// from: without it the agent re-asks the question the Commander already answered.
    pub resume: Option<AttentionResolution>,
}

impl TicketRunRequest {
    /// A request for `ticket` in `project_id`.
    pub fn new(project_id: impl Into<String>, ticket: TicketSpec) -> Self {
        Self {
            project_id: project_id.into(),
            ticket,
            resume: None,
        }
    }

    /// The same request, resuming from the Commander's answer to a previous session's escalation.
    pub fn with_resume(mut self, resume: AttentionResolution) -> Self {
        self.resume = Some(resume);
        self
    }

    fn validate(&self) -> Result<(), VerifyLoopError> {
        let ticket = &self.ticket;
        if ticket.ticket_id.trim().is_empty() {
            return Err(VerifyLoopError::InvalidRequest(
                "ticket_id is empty, so the worktree and the events cannot be correlated"
                    .to_string(),
            ));
        }
        if ticket.brief_id.trim().is_empty() {
            return Err(VerifyLoopError::InvalidRequest(
                "brief_id is empty, so the ticket has no integration branch".to_string(),
            ));
        }
        if self.project_id.trim().is_empty() {
            return Err(VerifyLoopError::InvalidRequest(
                "project_id is empty, so the ticket worktree has no home".to_string(),
            ));
        }
        if ticket
            .owned_paths
            .iter()
            .all(|pattern| pattern.trim().is_empty())
        {
            return Err(VerifyLoopError::InvalidRequest(format!(
                "ticket {} owns no path pattern, so Phase A could not bound its work",
                ticket.ticket_id
            )));
        }
        Ok(())
    }
}

/// A ticket that passed Phase A and Phase B and now sits inside `panel/<brief_id>/integration`.
///
/// Serialized to `<worktrees>/<project_id>/<brief_id>/tickets/<ticket_id>.json` the moment Phase B
/// lands it: Stage 4 has to know which tickets already landed even if the daemon was restarted in
/// between, so the record is durable rather than process-local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketVerification {
    /// The ticket that landed.
    pub ticket_id: String,
    /// The integration commit the ticket landed as.
    pub integration_commit_sha: String,
    /// The last Phase A report, taken before the ticket entered Phase B.
    pub phase_a: VerifyReport,
    /// The Phase B report, taken after the integration head was merged in.
    pub phase_b: VerifyReport,
    /// How many automated repair prompts the ticket needed.
    pub repair_attempts: u32,
    /// The ticket worktree the session ran in.
    pub worktree_path: PathBuf,
    /// Set when the ticket worktree could not be removed after the ticket landed.
    ///
    /// A local cleanup failure, not a ticket failure: Phase B already moved the integration pointer
    /// and emitted `TicketSucceeded`, and the next run on the same deterministic path reclaims the
    /// directory. Reported rather than swallowed, exactly as `explore_compare_runner` reports a
    /// leaked Stage 2 snapshot.
    pub worktree_teardown_failure: Option<String>,
}

/// Everything Stage 4 needs to build one requirement's `AcceptanceBundle`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage4Request {
    /// The bound project.
    pub project_id: String,
    /// The requirement being accepted.
    pub brief_id: String,
    /// The local branch the bundle is diffed against, e.g. `main`.
    pub target_branch: String,
    /// The commands `docs/specs/m4-panel-worker.md` calls `global_acceptance_cmds`.
    pub global_acceptance_cmds: Vec<String>,
    /// Every ticket the brief must have landed before sign-off is offered.
    pub expected_ticket_ids: Vec<String>,
}

/// The sanitized sign-off package and the envelope the Hub will deduplicate.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage4Acceptance {
    /// The package handed to the Commander.
    pub bundle: AcceptanceBundle,
    /// The queued `AcceptanceBundleReady` envelope.
    pub envelope: WorkerEventEnvelope,
}

/// What `FinalizeAcceptance` did to the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeOutcome {
    /// How the requirement was finished.
    pub mode: FinalizeAcceptanceMode,
    /// The commit that was landed or archived.
    pub commit_sha: String,
    /// The branch a [`FinalizeAcceptanceMode::LocalMerge`] fast-forwarded.
    pub target_branch: Option<String>,
    /// The tag a [`FinalizeAcceptanceMode::TagArchive`] created.
    pub tag: Option<String>,
}

// ---------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------

/// True when `path` is inside the ticket's `owned_paths` boundary.
///
/// Phase A and the L1 `local_ipc` gate must enforce the *same* boundary — one blocks a write before
/// it happens, the other rejects the diff after it — so both answer from
/// [`crate::owned_paths::path_is_owned`], which delegates to [`panel_protocol::globs_overlap`]: the
/// matcher `TicketDAGDraft::validate` used to prove concurrent tickets cannot collide.
pub use crate::owned_paths::path_is_owned;

/// The number of repair prompts a ticket may receive.
///
/// `0` means the ticket did not state a budget (it was drafted before the field existed, or the
/// drafter left it at the default), so [`MAX_VERIFY_RETRIES`] applies. A stated budget is honoured
/// as-is — including `1`, which a ticket for a one-line fix may set on purpose.
pub fn retry_budget(ticket: &TicketSpec) -> u32 {
    if ticket.max_verify_retries == 0 {
        MAX_VERIFY_RETRIES
    } else {
        ticket.max_verify_retries
    }
}

/// The tag [`VerifyLoop::finalize_acceptance`] writes for a `TagArchive` sign-off.
pub fn acceptance_tag(brief_id: &str) -> String {
    format!("{PANEL_BRANCH_PREFIX}/{brief_id}/accepted")
}

/// The managed session id one ticket runs under, for its whole life.
///
/// One owner, because three places have to agree on it: `PANEL_SESSION_ID` is injected from it
/// ([`VerifyLoop::run_ticket`]), a `HubCommand::AbortSession` names it, and the daemon's resume guard
/// keys on it — a `DispatchTicket` the Hub re-sends after an answered escalation must not spin a
/// second session while the first is still alive (`panel_worker::daemon::Daemon::execute`).
pub fn stage3_session_id(brief_id: &str, ticket_id: &str) -> String {
    format!("stage3-{brief_id}-{ticket_id}")
}

/// The structured Stage 3 prompt for `ticket`.
///
/// The prompt restates the contract the agent is *verified* against — the owned-path boundary and
/// the exact commands Phase A and Phase B will run — because an agent that has to guess either one
/// burns a repair attempt on something the prompt could have said. It also states the escalation
/// rule: failures come back as steering prompts, so the agent should repair rather than stop and
/// explain.
pub fn stage3_prompt(ticket: &TicketSpec) -> String {
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "You are implementing ticket {} for requirement {}. The work happens inside this Git \
         worktree on branch `panel/{}/{}`; commit your work there.\n\n",
        ticket.ticket_id, ticket.brief_id, ticket.brief_id, ticket.ticket_id
    ));
    prompt.push_str(&format!("Objective: {}\n\n", ticket.objective));

    prompt.push_str("Acceptance criteria:\n");
    for criterion in &ticket.acceptance_criteria {
        prompt.push_str(&format!("- {criterion}\n"));
    }
    prompt.push('\n');

    prompt.push_str("You may modify only these paths (Phase A rejects anything else):\n");
    for pattern in &ticket.owned_paths {
        prompt.push_str(&format!("- {pattern}\n"));
    }
    if !ticket.shared_readonly_paths.is_empty() {
        prompt.push_str("\nYou may read, but never write, these paths:\n");
        for pattern in &ticket.shared_readonly_paths {
            prompt.push_str(&format!("- {pattern}\n"));
        }
    }
    prompt.push('\n');

    if ticket.verify_cmds.is_empty() {
        prompt.push_str("No verification commands are configured for this ticket.\n");
    } else {
        prompt.push_str(
            "These commands must exit 0 (Phase A runs them in this worktree, Phase B re-runs them \
             after merging the integration branch):\n",
        );
        for command in &ticket.verify_cmds {
            prompt.push_str(&format!("- `{command}`\n"));
        }
    }

    prompt.push_str(&format!(
        "\nWork only inside the worktree. When you are done, commit and stop: Phase A and Phase B \
         run automatically, and any failure is fed back to you as a steering prompt for up to {} \
         repair cycles before a human is involved. Do not ask for confirmation.\n",
        retry_budget(ticket)
    ));
    prompt
}

/// The Stage 3 prompt for a ticket the Commander has **already** answered an escalation about.
///
/// An escalation the Commander answers after the asking session ended is resumed by the Hub as a
/// fresh `DispatchTicket` (`GLOSSARY.md` §4 Escalation Resume), so this session is the *replacement*
/// for the one that asked, not a continuation of it. Without the answer it would raise the same
/// question again, the Hub would open a second card, and a ticket that needs the Commander's
/// decision would spend its whole repair budget re-asking it (`docs/adr/0006-…`).
///
/// So this is [`stage3_prompt`] — the ticket contract is unchanged, and the resumed agent is verified
/// against the same boundary and commands — with the Commander's answer in front of it and the one
/// instruction the answer implies: do not ask again. Any work the previous session committed is
/// already on the ticket branch, which is where this session starts.
pub fn stage3_resume_prompt(ticket: &TicketSpec, answer: &AttentionResolution) -> String {
    let mut prompt = format!(
        "Resuming ticket {}: the Commander has already answered an escalation this ticket raised, \
         and the session that asked has ended. That decision is taken — do not ask it again. Work \
         already committed on this branch by the earlier session is yours to build on.\n\n",
        ticket.ticket_id
    );
    prompt.push_str(&format!(
        "The Commander's answer (card `{}`, answered by `{}`):\n",
        answer.card_id, answer.resolved_by
    ));
    if let Some(option) = &answer.chosen_option_id {
        prompt.push_str(&format!("- Chosen option: `{option}`\n"));
    }
    for answered in &answer.open_question_answers {
        prompt.push_str(&format!(
            "- {}: {}\n",
            answered.question_id, answered.answer
        ));
    }
    if !answer.note.trim().is_empty() {
        prompt.push_str(&format!("- Note: {}\n", answer.note.trim()));
    }
    // A Tier 2 approval is the one answer whose effect is a *command*, not a choice: the gate
    // refused it in the turn that asked, so the replacement session is where it can actually run.
    // The Worker holds a one-shot grant for exactly this operation
    // (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`), and the prompt is what tells the
    // agent to spend it instead of working around the command.
    if let Some(approved) = &answer.tier2_approval {
        prompt.push_str(&format!(
            "- Approved operation: `{}` on `{}` — issue exactly that command once and the Tier 2 \
             gate will let it through.\n",
            approved.tool_name, approved.target
        ));
    }
    prompt.push_str(
        "\nAct on that answer. If you need a different decision later, ask it as a new question \
         with the new context; do not answer the question again or restate it to the Commander.\n\n",
    );
    prompt.push_str(&stage3_prompt(ticket));
    prompt
}

/// The Rust module path a changed file declares items in, e.g.
/// `crates/panel-protocol/src/state.rs` → `panel_protocol::state`.
///
/// Used to build a [`ContractDiffSummary::item_path`]; `lib.rs`, `mod.rs`, and `main.rs` name their
/// own module, so their last segment is dropped rather than appended.
fn rust_module_path(relative: &str) -> String {
    let trimmed = relative
        .strip_prefix("crates/")
        .or_else(|| relative.strip_prefix("packages/"))
        .unwrap_or(relative);
    let segments: Vec<String> = match trimmed.split_once("/src/") {
        // `crates/<crate>/src/<module path>`: the crate names the root module.
        Some((krate, rest)) => {
            let mut segments = vec![krate.replace('-', "_")];
            segments.extend(module_segments(rest));
            segments
        }
        // Outside a crate (a repository-root `src/`, a script): the path itself is the module.
        None => module_segments(trimmed),
    };
    segments.join("::")
}

/// The module segments of `<module path>.rs`, dropping the file that names its own module.
fn module_segments(path: &str) -> Vec<String> {
    let stem = path.strip_suffix(".rs").unwrap_or(path);
    let parts: Vec<&str> = stem.split('/').filter(|part| !part.is_empty()).collect();
    let modules = match parts.split_last() {
        Some((last, head)) if matches!(*last, "lib" | "mod" | "main") => head,
        _ => &parts[..],
    };
    modules.iter().map(|module| (*module).to_string()).collect()
}

/// The declared name in one `pub …` signature line, e.g. `pub fn can_transition(self)` → `can_transition`.
///
/// The line is tokenised rather than pattern-matched so `pub async fn`, `pub const fn`,
/// `pub(crate) struct`, and `pub unsafe trait` all resolve to the same identifier: the first
/// declaration keyword is skipped, along with any further keyword qualifiers behind it, and the next
/// non-keyword token is the name.
fn contract_item_name(signature: &str) -> Option<String> {
    const KEYWORDS: [&str; 9] = [
        "fn", "struct", "enum", "trait", "union", "type", "const", "static", "mod",
    ];
    let mut tokens = signature
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty());
    while let Some(token) = tokens.next() {
        if !KEYWORDS.contains(&token) {
            continue;
        }
        // Skip qualifiers that are themselves keywords: `const fn limits`, `unsafe trait Held`.
        loop {
            let name = tokens.next()?;
            if !KEYWORDS.contains(&name) {
                return (name != "self").then(|| name.to_string());
            }
        }
    }
    None
}

/// The last `max_lines` lines of `text`, capped at `max_bytes` from the end.
///
/// The tail is kept, not the head: a compiler error or a failing assertion ends with the reason, and
/// the beginning of a build log is noise.
fn tail_of(text: &str, max_lines: usize, max_bytes: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines.max(1));
    let mut tail = lines[start..].join("\n");
    if tail.len() > max_bytes {
        let mut cut = tail.len() - max_bytes;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail = tail[cut..].to_string();
    }
    tail
}

/// One `pub …` diff line as a normalized signature, or `None` when the line is not public.
///
/// The line is a declaration *head*, so it is bodiless by construction: an implementation body
/// lives on the following lines, which never reach this function. The leading `pub` is kept
/// because the bundle is read by a human deciding whether the public surface changed.
fn contract_signature(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let is_public = trimmed == "pub" || trimmed.starts_with("pub ") || trimmed.starts_with("pub(");
    if !is_public {
        return None;
    }
    Some(trimmed.split_whitespace().collect::<Vec<_>>().join(" "))
}

// ---------------------------------------------------------------------------
// Git plumbing
// ---------------------------------------------------------------------------

/// One repository's `git` invocations, with the identity and safety flags the daemon needs.
///
/// The daemon commits on the agent's behalf when the agent left work uncommitted, so every
/// invocation carries [`DAEMON_GIT_IDENTITY`] and `commit.gpgsign=false`: a developer whose Git
/// signs commits with an unavailable key must not be able to fail a ticket.
#[derive(Debug, Clone)]
struct Git {
    repo_root: PathBuf,
    program: PathBuf,
}

impl Git {
    async fn execute(
        &self,
        dir: &Path,
        args: &[&str],
    ) -> Result<std::process::Output, VerifyLoopError> {
        let mut command = Command::new(&self.program);
        command
            .arg("-C")
            .arg(dir)
            .args(DAEMON_GIT_IDENTITY)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        command
            .output()
            .await
            .map_err(|source| VerifyLoopError::io(&self.program, source))
    }

    /// Run `git <args>` in the repository and return trimmed stdout, failing on a non-zero exit.
    async fn run(&self, args: &[&str]) -> Result<String, VerifyLoopError> {
        self.run_in(&self.repo_root, args).await
    }

    /// Run `git <args>` in `dir` and return trimmed stdout, failing on a non-zero exit.
    async fn run_in(&self, dir: &Path, args: &[&str]) -> Result<String, VerifyLoopError> {
        let output = self.execute(dir, args).await?;
        if !output.status.success() {
            return Err(self.error(dir, args, &output));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn error(&self, dir: &Path, args: &[&str], output: &std::process::Output) -> VerifyLoopError {
        VerifyLoopError::Git {
            command: format!("git -C {} {}", dir.display(), args.join(" ")),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        }
    }
}

fn utf8_path(path: &Path) -> Result<&str, VerifyLoopError> {
    path.to_str().ok_or_else(|| {
        VerifyLoopError::InvalidRequest(format!(
            "{} is not valid UTF-8, so it cannot be passed to git",
            path.display()
        ))
    })
}

// ---------------------------------------------------------------------------
// What the loop is doing right now
// ---------------------------------------------------------------------------

/// Phase A's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PhaseAVerdict {
    /// Every changed file is owned and every command exited `0`.
    Passed(VerifyReport),
    /// At least one changed file lies outside `owned_paths`; no command was run.
    OutOfBounds {
        /// Every file the ticket changed.
        changed_files: Vec<String>,
        /// The subset outside the boundary.
        out_of_bounds: Vec<String>,
    },
    /// The boundary held and a command failed.
    CommandFailed(VerifyReport),
}

/// Phase B's verdict, produced while holding the `IntegrationMergeLock` and consumed after it is
/// released.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PhaseBOutcome {
    /// The integration pointer advanced, the ledger persisted, and the success events were queued.
    Succeeded(Box<TicketVerification>),
    /// The integration head could not be merged; the dirty merge state was aborted.
    MergeConflict {
        integration_head_sha: String,
        files: Vec<String>,
        detail: String,
    },
    /// The merge was clean but the ticket's commands no longer pass against it.
    VerifyFailed {
        integration_head_sha: String,
        report: VerifyReport,
    },
}

/// Which queue a prompt goes into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    /// Work has not started: `send_prompt` opens the conversation.
    Initial,
    /// A repair: `inject_feedback` steers the warm conversation.
    Feedback,
}

/// What the loop remembers about one requirement between ticket runs.
#[derive(Debug, Clone, Default)]
struct BriefProgress {
    /// Per landed ticket, the Phase A and Phase B evidence in the order they were produced.
    reports: BTreeMap<String, Vec<VerifyReport>>,
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

/// The Stage 3 ticket sessions' `pi` coordinates and IPC credentials.
///
/// `panel-worker` starts one loopback IPC server for the whole process, so these are process
/// defaults rather than per-ticket values. They are a plain struct (unlike Stage 2's
/// `Stage2IpcEndpoint` trait) because nothing here waits for an IPC submission: the Stage 3 product
/// is the worktree's diff, and the agent needs the coordinates only for `ask_human_decision` and
/// Tier 2 gate checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSpawnDefaults {
    /// The loopback IPC base URL injected as `PANEL_IPC_URL`.
    pub ipc_url: String,
    /// The `0600` token injected as `PANEL_IPC_TOKEN`.
    pub ipc_token: String,
    /// The resolved absolute path of the agent binary.
    pub pi_binary_path: PathBuf,
}

/// Executes Stage 3 tickets and Stage 4 acceptance for one bound project.
///
/// One instance per daemon is enough: everything mutable lives behind the
/// [`IntegrationMergeLock`] registry or the per-brief progress map, and `run_ticket` may be called
/// concurrently for as many tickets as the DAG unlocks.
pub struct VerifyLoop {
    worktrees: WorktreeManager,
    driver: Arc<dyn AgentDriver>,
    outbound: Arc<dyn OutboundEventSink>,
    sanitizer: Sanitizer,
    agent: AgentSpawnDefaults,
    extension_paths: Vec<PathBuf>,
    merge_lock: IntegrationMergeLock,
    acceptance_lock: IntegrationMergeLock,
    sessions: Option<Arc<SessionRegistry>>,
    progress: Mutex<HashMap<String, BriefProgress>>,
    agent_turn_timeout: Duration,
    verify_cmd_timeout: Duration,
    log_tail_lines: usize,
}

impl VerifyLoop {
    /// A loop for one bound project.
    ///
    /// `sanitizer` is the project's already-configured sanitizer: the same instance `hub_link` and
    /// `local_ipc` use, so Stage 3/4 diagnosis and Stage 4 evidence travel through the same
    /// `<REPO_ROOT>`/`<HOME>` rewriting and the same L1/L2/L3 rules as every other outbound payload.
    pub fn new(
        worktrees: WorktreeManager,
        driver: Arc<dyn AgentDriver>,
        outbound: Arc<dyn OutboundEventSink>,
        sanitizer: Sanitizer,
        agent: AgentSpawnDefaults,
    ) -> Self {
        Self {
            worktrees,
            driver,
            outbound,
            sanitizer,
            agent,
            extension_paths: Vec::new(),
            merge_lock: IntegrationMergeLock::new(),
            acceptance_lock: IntegrationMergeLock::new(),
            sessions: None,
            progress: Mutex::new(HashMap::new()),
            agent_turn_timeout: DEFAULT_AGENT_TURN_TIMEOUT,
            verify_cmd_timeout: DEFAULT_VERIFY_CMD_TIMEOUT,
            log_tail_lines: DEFAULT_LOG_TAIL_LINES,
        }
    }

    /// Share an existing lock registry, so several loops (or a restart that reuses state) serialise
    /// against the same requirement.
    pub fn with_integration_merge_lock(mut self, merge_lock: IntegrationMergeLock) -> Self {
        self.merge_lock = merge_lock;
        self
    }

    /// Load these L1 extensions (`--extension <path>`) in every Stage 3 session.
    pub fn with_extension_paths(mut self, extension_paths: Vec<PathBuf>) -> Self {
        self.extension_paths = extension_paths;
        self
    }

    /// Attach live Stage 3 session handles to `sessions` so `HubCommand::InjectFeedback` can steer
    /// them directly via `RpcCommand::feedback`.
    pub fn with_session_registry(mut self, sessions: Arc<SessionRegistry>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// Override how long one agent turn may run.
    pub fn with_agent_turn_timeout(mut self, timeout: Duration) -> Self {
        self.agent_turn_timeout = timeout;
        self
    }

    /// Override how long one `verify_cmds` entry may run.
    pub fn with_verify_cmd_timeout(mut self, timeout: Duration) -> Self {
        self.verify_cmd_timeout = timeout;
        self
    }

    /// Override how many trailing output lines a [`VerifyReport`] tail carries.
    pub fn with_log_tail_lines(mut self, lines: usize) -> Self {
        self.log_tail_lines = lines;
        self
    }

    /// The sanitizer every outbound Stage 3/4 string passes through.
    pub fn sanitizer(&self) -> &Sanitizer {
        &self.sanitizer
    }

    /// The merge lock this loop serialises Phase B against.
    pub fn integration_merge_lock(&self) -> &IntegrationMergeLock {
        &self.merge_lock
    }

    fn git(&self) -> Git {
        Git {
            repo_root: self.worktrees.repo_root().to_path_buf(),
            // `git` comes from `PATH` for the same reason `worktree_mgr` resolves it there: it is a
            // host tool the daemon neither ships nor pins.
            program: PathBuf::from("git"),
        }
    }

    fn progress_key(project_id: &str, brief_id: &str) -> String {
        format!("{project_id}/{brief_id}")
    }

    /// The durable per-brief directory holding one JSON record per landed ticket.
    ///
    /// Under the daemon's own worktree root, never inside the developer's repository: the record is
    /// `panel-worker` state, exactly like the offline event queue.
    pub fn ticket_ledger_dir(&self, project_id: &str, brief_id: &str) -> PathBuf {
        self.worktrees
            .worktrees_dir()
            .join(project_id)
            .join(brief_id)
            .join("tickets")
    }

    /// Persist one landed ticket, so Stage 4 can reconstruct the requirement after a restart.
    ///
    /// The record is written *after* Phase B moved the integration pointer and before the ticket
    /// reports `Succeeded`, so a crash in between leaves a ticket that is on the branch and in the
    /// ledger — the conservative direction: a Stage 4 bundle is built from landed work, and a
    /// re-dispatched ticket re-lands idempotently.
    fn persist_landed_ticket(
        &self,
        project_id: &str,
        brief_id: &str,
        landed: &TicketVerification,
    ) -> std::io::Result<PathBuf> {
        let dir = self.ticket_ledger_dir(project_id, brief_id);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", landed.ticket_id));
        let body = serde_json::to_string_pretty(landed)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        std::fs::write(&path, body)?;
        Ok(path)
    }

    /// Every landed ticket of one requirement, read back from the durable ledger.
    ///
    /// This is the restart path: the in-memory progress map is empty in a fresh process, while the
    /// integration branch still carries the tickets the previous process landed.
    pub fn persisted_tickets(&self, project_id: &str, brief_id: &str) -> Vec<TicketVerification> {
        let dir = self.ticket_ledger_dir(project_id, brief_id);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut landed: Vec<TicketVerification> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .filter_map(|body| serde_json::from_str::<TicketVerification>(&body).ok())
            .collect();
        landed.sort_by(|left, right| left.ticket_id.cmp(&right.ticket_id));
        landed
    }

    /// The durable record of the tickets one requirement is expected to land.
    ///
    /// Sibling of the landed-ticket ledger, for the same reason: Stage 4 has to know which tickets
    /// complete a requirement, and "which tickets the Hub dispatched" is process memory that a
    /// restart loses. The daemon records one file per dispatched ticket, so the expectation survives
    /// a crash — and an expectation is the conservative direction, because a brief that still owes a
    /// ticket is never signed off.
    pub fn expected_ticket_dir(&self, project_id: &str, brief_id: &str) -> PathBuf {
        self.worktrees
            .worktrees_dir()
            .join(project_id)
            .join(brief_id)
            .join("expected")
    }

    /// Record `ticket_id` as a ticket `brief_id` must land, durably and idempotently.
    pub fn record_expected_ticket(
        &self,
        project_id: &str,
        brief_id: &str,
        ticket_id: &str,
    ) -> Result<PathBuf, VerifyLoopError> {
        if ticket_id.trim().is_empty() {
            return Err(VerifyLoopError::InvalidRequest(
                "an expected ticket needs an id, or Stage 4 can never be reached".to_string(),
            ));
        }
        let dir = self.expected_ticket_dir(project_id, brief_id);
        std::fs::create_dir_all(&dir).map_err(|source| VerifyLoopError::io(&dir, source))?;
        // The file *name* is the identity, so a torn write can never contribute a half id; the body
        // repeats it for anyone reading the directory by hand.
        let path = dir.join(ticket_id);
        std::fs::write(&path, ticket_id).map_err(|source| VerifyLoopError::io(&path, source))?;
        Ok(path)
    }

    /// Record every non-empty ticket id in `ticket_ids` as expected for `brief_id`.
    pub fn record_expected_tickets(
        &self,
        project_id: &str,
        brief_id: &str,
        ticket_ids: &[String],
    ) -> Result<(), VerifyLoopError> {
        for ticket_id in ticket_ids {
            let trimmed = ticket_id.trim();
            if trimmed.is_empty() {
                continue;
            }
            self.record_expected_ticket(project_id, brief_id, trimmed)?;
        }
        Ok(())
    }

    /// Every ticket `brief_id` is expected to land, in ticket-id order.
    pub fn expected_ticket_ids(&self, project_id: &str, brief_id: &str) -> Vec<String> {
        let dir = self.expected_ticket_dir(project_id, brief_id);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut expected: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_file())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        expected.sort();
        expected
    }

    /// The durable marker of "this requirement's Stage 4 offer was already made".
    ///
    /// Sibling of the expected-ticket set and for the opposite direction: the expectation is what
    /// makes Stage 4 reachable, and this marker is what keeps a completed requirement from being
    /// offered *again*. The body is the offered integration head, so an operator reading the
    /// directory by hand sees which commit was signed off.
    pub fn stage4_offer_path(&self, project_id: &str, brief_id: &str) -> PathBuf {
        self.worktrees
            .worktrees_dir()
            .join(project_id)
            .join(brief_id)
            .join(STAGE4_OFFER_MARKER)
    }

    /// Record that the Stage 4 offer for `brief_id` was made, durably and idempotently.
    ///
    /// Written *after* the `AcceptanceBundleReady` event is in the outbound WAL queue, so the marker
    /// can only ever say "an offer exists", never "an offer was attempted". That is the whole
    /// point: a daemon reboot must not rebuild the bundle (which re-runs the brief's
    /// `global_acceptance_cmds`) for a requirement whose offer is already durable, and it must not
    /// queue a second one that the Hub has to absorb.
    pub fn record_stage4_offer(
        &self,
        project_id: &str,
        brief_id: &str,
        head_commit_sha: &str,
    ) -> Result<PathBuf, VerifyLoopError> {
        let path = self.stage4_offer_path(project_id, brief_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|source| VerifyLoopError::io(parent, source))?;
        }
        std::fs::write(&path, head_commit_sha)
            .map_err(|source| VerifyLoopError::io(&path, source))?;
        Ok(path)
    }

    /// Whether this requirement's Stage 4 sign-off has already been offered.
    pub fn stage4_offered(&self, project_id: &str, brief_id: &str) -> bool {
        self.stage4_offer_path(project_id, brief_id).is_file()
    }

    /// Forget the offer marker, so a deliberate fresh Stage 3 run can offer its own sign-off.
    pub fn clear_stage4_offer(&self, project_id: &str, brief_id: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.stage4_offer_path(project_id, brief_id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Every requirement of `project_id` that has a durable record of expected tickets.
    ///
    /// This is the startup-reconcile seam: a daemon that restarts after the last ticket landed has no
    /// pending directive to react to, so it enumerates what it was told to expect and re-offers the
    /// sign-off — subject to [`Self::stage4_offered`], which keeps an offer that is already queued
    /// from being rebuilt.
    pub fn briefs_with_expectations(&self, project_id: &str) -> Vec<String> {
        let root = self.worktrees.worktrees_dir().join(project_id);
        let Ok(entries) = std::fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut briefs: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().join("expected").is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        briefs.sort();
        briefs
    }

    /// Forget the expected-ticket ledger, for an explicit fresh Stage 3 run.
    pub fn clear_expected_tickets(&self, project_id: &str, brief_id: &str) -> std::io::Result<()> {
        let dir = self.expected_ticket_dir(project_id, brief_id);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Forget a requirement's durable ledger, for an explicit fresh Stage 3 run.
    pub fn clear_ticket_ledger(&self, project_id: &str, brief_id: &str) -> std::io::Result<()> {
        let dir = self.ticket_ledger_dir(project_id, brief_id);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    // -- Stage 3 ---------------------------------------------------------

    /// Open (or resume) `panel/<brief_id>/integration` for a requirement.
    ///
    /// Idempotent by design. A requirement's branch is created at `base_commit_sha` the first time
    /// Stage 3 runs and is **not** reset afterwards: resetting it would discard the merged tickets
    /// of a Stage 3 run that is being resumed after a daemon restart, which is the opposite of what
    /// "resume" means. `worktree_mgr::WorktreeManager::ensure_integration_branch` owns that rule, so
    /// the two entry points cannot disagree.
    ///
    /// Unlike [`Self::restart_stage3`], this deliberately preserves any already-recorded in-memory
    /// progress for the requirement, because concurrent tickets of one brief each call
    /// `start_stage3` before opening their worktree and must not wipe an earlier ticket's reports.
    pub async fn start_stage3(
        &self,
        request: &Stage3Request,
    ) -> Result<Stage3Start, VerifyLoopError> {
        if request.project_id.trim().is_empty() || request.brief_id.trim().is_empty() {
            return Err(VerifyLoopError::InvalidRequest(
                "start_stage3 needs a project_id and a brief_id".to_string(),
            ));
        }
        let integration_branch = self
            .worktrees
            .ensure_integration_branch(&request.brief_id, &request.base_commit_sha)
            .await?;
        let integration_head_sha = self
            .git()
            .run(&["rev-parse", &format!("refs/heads/{integration_branch}")])
            .await?;
        Ok(Stage3Start {
            integration_branch,
            base_commit_sha: request.base_commit_sha.clone(),
            integration_head_sha,
        })
    }

    /// Start a **fresh** Stage 3 run: reset the integration branch to `base_commit_sha` and forget
    /// every landed-ticket record.
    ///
    /// [`Self::start_stage3`] resumes a requirement — the branch keeps the tickets an earlier run
    /// merged, and the ledger keeps their records. That is right after a daemon restart and wrong
    /// when the Commander deliberately re-runs a requirement: the abandoned run's commits would
    /// otherwise be stacked under the new one and land inside Stage 4's diff. This entry point is the
    /// "or resets" half of `M4-T4` AC1, and it clears the ledger in the same step so Stage 4 cannot
    /// accept a ticket the branch no longer contains.
    pub async fn restart_stage3(
        &self,
        request: &Stage3Request,
    ) -> Result<Stage3Start, VerifyLoopError> {
        if request.project_id.trim().is_empty() || request.brief_id.trim().is_empty() {
            return Err(VerifyLoopError::InvalidRequest(
                "restart_stage3 needs a project_id and a brief_id".to_string(),
            ));
        }
        let branch = self.worktrees.integration_branch(&request.brief_id)?;
        let existing = self
            .git()
            .execute(
                self.worktrees.repo_root(),
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ],
            )
            .await?
            .status
            .success()
            .then(|| format!("refs/heads/{branch}"));
        let expected_head = match &existing {
            Some(reference) => Some(self.git().run(&["rev-parse", &reference.clone()]).await?),
            None => None,
        };
        let integration_branch = self
            .worktrees
            .reset_integration_branch(
                &request.brief_id,
                &request.base_commit_sha,
                expected_head.as_deref(),
            )
            .await?;
        self.clear_ticket_ledger(&request.project_id, &request.brief_id)
            .map_err(|error| {
                VerifyLoopError::InvalidRequest(format!(
                    "the landed-ticket ledger could not be cleared: {error}"
                ))
            })?;
        // The expected-ticket set belongs to the abandoned run: the new run re-dispatches its own,
        // and keeping the old set would let Stage 4 wait for a ticket that is no longer planned.
        self.clear_expected_tickets(&request.project_id, &request.brief_id)
            .map_err(|error| {
                VerifyLoopError::InvalidRequest(format!(
                    "the expected-ticket ledger could not be cleared: {error}"
                ))
            })?;
        // And so does the Stage 4 offer: the new run's bundle describes a different integration
        // head, so keeping the marker would leave the fresh run unable to offer its own sign-off.
        self.clear_stage4_offer(&request.project_id, &request.brief_id)
            .map_err(|error| {
                VerifyLoopError::InvalidRequest(format!(
                    "the Stage 4 offer marker could not be cleared: {error}"
                ))
            })?;
        self.progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&Self::progress_key(&request.project_id, &request.brief_id));
        Ok(Stage3Start {
            integration_branch,
            base_commit_sha: request.base_commit_sha.clone(),
            integration_head_sha: request.base_commit_sha.clone(),
        })
    }

    /// Implement one ticket and land it in the integration branch.
    ///
    /// The full lifecycle is `Ready → Running → VerifyingTicket → MergingIntegration → Succeeded`,
    /// with both repair edges (`VerifyingTicket → Running` and `MergingIntegration → Running`) taken
    /// as many times as the ticket's budget allows. On success the worktree is gone, the integration
    /// pointer has moved, and `TicketSucceeded` is queued; on an exhausted budget `Failed` and
    /// `TicketFailed` are queued instead, and the ticket worktree is **kept** — the Commander
    /// escalates on the event, and a directory that still holds the agent's work is more useful than
    /// a clean repo.
    ///
    /// `Ready → Running` is reported from here, and from nowhere else: it is the one edge of the
    /// machine that belongs to the Worker, because it is true exactly when a managed session is up
    /// in the ticket's worktree (`docs/specs/m1-panel-protocol.md` §2: "when dispatched to a Worker
    /// worktree"). The Hub's own writes on this ticket are `Pending → Ready` when it queues the
    /// `DispatchTicket` and `Blocked → Running` when it answers an escalation — nothing else — so a
    /// Hub that guessed `Running` would claim an agent is working on a directive that may still be
    /// sitting in an outbox.
    ///
    /// The same entry point is the **resume**: an escalation answered after this run ended leaves the
    /// Hub row `Blocked`, and the Hub re-dispatches the ticket rather than leaving a `Running` row
    /// with no session behind it (`panel_hub::web_api::TicketScheduler::dispatch_resumes`). Nothing
    /// local has to be undone for that: the landed-ticket ledger above short-circuits a ticket that
    /// really did land, the ticket worktree is reclaimed and its branch reused
    /// (`WorktreeManager::create_ticket_worktree`), and `Ready → Running` is re-reported — a no-op
    /// against the row the Hub already resumed, which is exactly why the Hub drops a report whose
    /// `from` it has left rather than refusing it.
    ///
    /// The directive also carries the Commander's answer ([`TicketRunRequest::resume`]), and this run
    /// starts its prompt from it ([`stage3_resume_prompt`]): the session that asked is gone, so
    /// re-asking the question it had answered would only open a second card.
    pub async fn run_ticket(
        &self,
        request: TicketRunRequest,
    ) -> Result<TicketVerification, VerifyLoopError> {
        let ticket = request.ticket.clone();
        if let Err(error) = request.validate() {
            if !ticket.ticket_id.trim().is_empty() {
                let _ = self.emit_ticket_failed(&ticket.brief_id, &ticket.ticket_id, &error);
            }
            return Err(error);
        }

        // A re-delivered `DispatchTicket` is answered from the durable ledger instead of being
        // implemented twice: the Hub hands a command out until its `cmd_id` is retired, and the
        // unlock path deliberately enqueues before its compare-and-set, so the same ticket can
        // arrive twice. Re-reporting the landing is idempotent on the Hub (its transition is a
        // compare-and-set) and re-running the agent would duplicate work that is already merged.
        if let Some(landed) = self
            .persisted_tickets(&request.project_id, &ticket.brief_id)
            .into_iter()
            .find(|landed| landed.ticket_id == ticket.ticket_id)
        {
            eprintln!(
                "panel-worker: ticket {} already landed as {}; re-reporting instead of re-running it",
                ticket.ticket_id, landed.integration_commit_sha
            );
            self.emit(WorkerEvent::TicketSucceeded(TicketSucceededEvent {
                brief_id: Some(ticket.brief_id.clone()),
                ticket_id: ticket.ticket_id.clone(),
                integration_commit_sha: landed.integration_commit_sha.clone(),
                verify_report: landed.phase_b.clone(),
            }))?;
            return Ok(landed);
        }

        let expected_branch = match self.worktrees.integration_branch(&ticket.brief_id) {
            Ok(branch) => branch,
            Err(error) => {
                let error = VerifyLoopError::from(error);
                let _ = self.emit_ticket_failed(&ticket.brief_id, &ticket.ticket_id, &error);
                return Err(error);
            }
        };
        if !ticket.integration_branch.is_empty() && ticket.integration_branch != expected_branch {
            let error = VerifyLoopError::InvalidRequest(format!(
                "ticket {} names integration branch {:?} but requirement {} owns {:?}",
                ticket.ticket_id, ticket.integration_branch, ticket.brief_id, expected_branch
            ));
            let _ = self.emit_ticket_failed(&ticket.brief_id, &ticket.ticket_id, &error);
            return Err(error);
        }

        // AC 1: one isolated read-write worktree per dispatched ticket, cut from the integration
        // branch, at `<worktrees>/<project_id>/<brief_id>-<ticket_id>`.
        let guard = match self
            .worktrees
            .create_ticket_worktree(&request.project_id, &ticket.brief_id, &ticket.ticket_id)
            .await
        {
            Ok(guard) => guard,
            Err(error) => {
                let error = VerifyLoopError::from(error);
                let _ = self.emit_ticket_failed(&ticket.brief_id, &ticket.ticket_id, &error);
                return Err(error);
            }
        };
        let worktree_path = guard.path().to_path_buf();
        let mut worktree = Some(guard);

        let session_id = stage3_session_id(&ticket.brief_id, &ticket.ticket_id);
        let spawn_config = SpawnConfig {
            session_id: session_id.clone(),
            cwd: worktree_path.clone(),
            profile: AgentSessionProfile::Stage3Ticket {
                ticket_id: ticket.ticket_id.clone(),
                owned_paths: ticket.owned_paths.clone(),
            },
            ipc_url: self.agent.ipc_url.clone(),
            ipc_token: self.agent.ipc_token.clone(),
            pi_binary_path: self.agent.pi_binary_path.clone(),
            extension_paths: self.extension_paths.clone(),
            brief_id: Some(ticket.brief_id.clone()),
        };
        let session = match self.driver.spawn(spawn_config).await {
            Ok(session) => Arc::new(tokio::sync::Mutex::new(session)),
            Err(error) => {
                // Nothing was implemented, so the worktree holds nothing worth keeping.
                if let Some(guard) = worktree.take() {
                    let _ = guard.release().await;
                }
                let error = VerifyLoopError::from(error);
                let _ = self.emit_ticket_failed(&ticket.brief_id, &ticket.ticket_id, &error);
                return Err(error);
            }
        };
        let live_guard = self.sessions.as_ref().map(|registry| {
            registry.attach_live_session(&session_id, Arc::clone(&session));
            LiveSessionGuard::new(Arc::clone(registry), session_id.clone())
        });

        // The dispatched ticket is `Running` before its agent works. That is the edge the Hub cannot
        // take for itself (see this method's docs): it is also what lets the Hub attribute a
        // `HumanDecisionRequested`/`Tier2ApprovalRequested` from this session to the ticket — it only
        // blocks a `Running` row — and accept every later status report of it.
        if let Err(error) = self.transition(
            &ticket.brief_id,
            &ticket.ticket_id,
            TicketStatus::Ready,
            TicketStatus::Running,
            None,
        ) {
            drop(live_guard);
            let _ = session.lock().await.abort().await;
            return Err(error);
        }

        let mut current_status = TicketStatus::Running;
        let outcome = self
            .drive_ticket(
                &request,
                &session_id,
                &worktree_path,
                &session,
                &mut worktree,
                &mut current_status,
            )
            .await;
        // Detach before aborting so no late `InjectFeedback` races with teardown; the session is
        // over on every path: success, exhausted budget, driver failure.
        drop(live_guard);
        let _ = session.lock().await.abort().await;

        // Surface non-budget failures (`AgentCommandRejected`, `AgentTurnTimedOut`, driver/git/io
        // errors) to the Hub as `TicketStatusChanged(-> Failed)` + `TicketFailed` instead of only
        // returning an error for `eprintln!`. `RetryBudgetExhausted` already emitted both via
        // `fail_ticket`, and `Outbound` means the event sink itself just failed.
        if let Err(ref error) = outcome {
            if !matches!(
                error,
                VerifyLoopError::RetryBudgetExhausted { .. } | VerifyLoopError::Outbound(_)
            ) {
                let _ = self.transition(
                    &ticket.brief_id,
                    &ticket.ticket_id,
                    current_status,
                    TicketStatus::Failed,
                    None,
                );
                let _ = self.emit_ticket_failed(&ticket.brief_id, &ticket.ticket_id, error);
            }
        }
        outcome
    }

    fn emit_ticket_failed(
        &self,
        brief_id: &str,
        ticket_id: &str,
        error: &VerifyLoopError,
    ) -> Result<WorkerEventEnvelope, VerifyLoopError> {
        let reason = self.scrubbed_text(&error.to_string());
        self.emit(WorkerEvent::TicketFailed(TicketFailedEvent {
            brief_id: (!brief_id.trim().is_empty()).then(|| brief_id.to_string()),
            ticket_id: ticket_id.to_string(),
            reason,
        }))
    }

    /// The Phase A → Phase B loop for one ticket, with the repair edges.
    async fn drive_ticket(
        &self,
        request: &TicketRunRequest,
        session_id: &str,
        worktree_path: &Path,
        session: &Arc<tokio::sync::Mutex<Box<dyn ManagedAgentSession>>>,
        worktree: &mut Option<TicketWorktreeGuard>,
        status: &mut TicketStatus,
    ) -> Result<TicketVerification, VerifyLoopError> {
        let ticket = &request.ticket;
        let integration_branch = self.worktrees.integration_branch(&ticket.brief_id)?;
        let budget = retry_budget(ticket);
        // A resumed ticket starts from the Commander's answer instead of the plain contract: this
        // session replaced the one that asked, so it must not raise the same question again.
        let prompt = match &request.resume {
            Some(answer) => stage3_resume_prompt(ticket, answer),
            None => stage3_prompt(ticket),
        };

        let mut repairs: u32 = 0;

        let mut message = prompt;
        let mut kind = PromptKind::Initial;
        loop {
            self.drive_agent(session, session_id, &message, kind, &ticket.ticket_id)
                .await?;

            // ---- Phase A -------------------------------------------------
            self.transition(
                &ticket.brief_id,
                &ticket.ticket_id,
                *status,
                TicketStatus::VerifyingTicket,
                None,
            )?;
            *status = TicketStatus::VerifyingTicket;

            let phase_a = self
                .phase_a(worktree_path, ticket, &integration_branch)
                .await?;
            let phase_a_report = match phase_a {
                PhaseAVerdict::Passed(report) => report,
                failure => {
                    let diagnosis = self.phase_a_diagnosis(ticket, &failure);
                    if repairs >= budget {
                        return Err(self
                            .fail_ticket(
                                &ticket.brief_id,
                                &ticket.ticket_id,
                                *status,
                                repairs,
                                diagnosis,
                                None,
                            )
                            .await);
                    }
                    repairs += 1;
                    self.transition_after_repair(
                        &ticket.brief_id,
                        &ticket.ticket_id,
                        *status,
                        TicketStatus::Running,
                        repairs,
                    )?;
                    *status = TicketStatus::Running;
                    message = diagnosis;
                    kind = PromptKind::Feedback;
                    continue;
                }
            };

            // ---- Phase B -------------------------------------------------
            self.transition(
                &ticket.brief_id,
                &ticket.ticket_id,
                *status,
                TicketStatus::MergingIntegration,
                Some(phase_a_report.clone()),
            )?;
            *status = TicketStatus::MergingIntegration;

            match self
                .phase_b(
                    &request.project_id,
                    ticket,
                    worktree_path,
                    &integration_branch,
                    worktree,
                    &phase_a_report,
                    repairs,
                )
                .await?
            {
                PhaseBOutcome::Succeeded(landed) => {
                    *status = TicketStatus::Succeeded;
                    return Ok(*landed);
                }
                failure => {
                    let diagnosis = self.phase_b_diagnosis(ticket, &integration_branch, &failure);
                    if repairs >= budget {
                        return Err(self
                            .fail_ticket(
                                &ticket.brief_id,
                                &ticket.ticket_id,
                                *status,
                                repairs,
                                diagnosis,
                                Some(phase_a_report),
                            )
                            .await);
                    }
                    repairs += 1;
                    self.transition_after_repair(
                        &ticket.brief_id,
                        &ticket.ticket_id,
                        *status,
                        TicketStatus::Running,
                        repairs,
                    )?;
                    *status = TicketStatus::Running;
                    message = diagnosis;
                    kind = PromptKind::Feedback;
                }
            }
        }
    }

    /// Phase A: the `owned_paths` boundary, then the ticket's commands.
    ///
    /// The agent's uncommitted work is committed first. That is not cosmetic: `git diff` cannot see
    /// an unstaged edit, so an agent that forgot to commit could otherwise slip an out-of-bounds
    /// file past Phase A *and* leave Phase B with nothing to merge.
    async fn phase_a(
        &self,
        worktree_path: &Path,
        ticket: &TicketSpec,
        integration_branch: &str,
    ) -> Result<PhaseAVerdict, VerifyLoopError> {
        self.capture_worktree_changes(worktree_path, &ticket.ticket_id)
            .await?;
        let base = self.merge_base(worktree_path, integration_branch).await?;
        let changed_files = self.changed_files(worktree_path, &base).await?;
        let out_of_bounds: Vec<String> = changed_files
            .iter()
            .filter(|path| !path_is_owned(&ticket.owned_paths, path))
            .cloned()
            .collect();
        if !out_of_bounds.is_empty() {
            return Ok(PhaseAVerdict::OutOfBounds {
                changed_files,
                out_of_bounds,
            });
        }
        let report = self
            .run_verify_cmds(
                worktree_path,
                Some(&ticket.ticket_id),
                &ticket.verify_cmds,
                VerifyPhase::PhaseA,
            )
            .await;
        Ok(if report.passed {
            PhaseAVerdict::Passed(report)
        } else {
            PhaseAVerdict::CommandFailed(report)
        })
    }

    /// Phase B: everything `MergingIntegration` owns, entirely inside `IntegrationMergeLock`.
    ///
    /// The guard is a local of this function, so the lock is released the moment Phase B decides it
    /// cannot merge — before the caller feeds the diagnosis back, and while the neighbouring ticket
    /// may advance the integration branch. On success the ticket worktree is removed and
    /// `TicketSucceeded` is queued *before* the guard drops, which is the order the acceptance
    /// criteria name.
    ///
    /// A clean merge whose commands then fail keeps the merge commit on the ticket branch: the agent
    /// has to repair against the merged tree, and rebuilding the same merge on the next pass would
    /// only redo work that already succeeded. A *conflicted* merge is the opposite case and is
    /// aborted, because a half-merged index is not a state anyone can repair from.
    #[allow(clippy::too_many_arguments)]
    async fn phase_b(
        &self,
        project_id: &str,
        ticket: &TicketSpec,
        worktree_path: &Path,
        integration_branch: &str,
        worktree: &mut Option<TicketWorktreeGuard>,
        phase_a_report: &VerifyReport,
        repairs: u32,
    ) -> Result<PhaseBOutcome, VerifyLoopError> {
        let git = self.git();
        let lock_key = IntegrationMergeLock::key(project_id, &ticket.brief_id);
        let _guard = self.merge_lock.acquire(&lock_key).await;

        let reference = format!("refs/heads/{integration_branch}");
        let integration_head_sha = git.run(&["rev-parse", "--verify", &reference]).await?;
        let ticket_head = git.run_in(worktree_path, &["rev-parse", "HEAD"]).await?;

        let verified_head = if self
            .is_ancestor(&git, worktree_path, &integration_head_sha, &ticket_head)
            .await?
        {
            // The agent has already absorbed the integration head (a merge or a rebase of its own),
            // or nothing landed since the worktree was cut.
            ticket_head
        } else {
            match self
                .merge_integration_head(&git, worktree_path, &integration_head_sha)
                .await?
            {
                Ok(()) => git.run_in(worktree_path, &["rev-parse", "HEAD"]).await?,
                Err((files, detail)) => {
                    return Ok(PhaseBOutcome::MergeConflict {
                        integration_head_sha,
                        files,
                        detail,
                    })
                }
            }
        };

        let report = self
            .run_verify_cmds(
                worktree_path,
                Some(&ticket.ticket_id),
                &ticket.verify_cmds,
                VerifyPhase::PhaseB,
            )
            .await;
        if !report.passed {
            return Ok(PhaseBOutcome::VerifyFailed {
                integration_head_sha,
                report,
            });
        }

        // Compare-and-swap: only the pointer this Phase B read may be advanced, so a second writer
        // that slipped past the lock fails loudly instead of dropping a ticket's work.
        git.run(&[
            "update-ref",
            &reference,
            &verified_head,
            &integration_head_sha,
        ])
        .await?;

        let worktree_teardown_failure = match worktree.take() {
            Some(guard) => guard.release().await.err().map(|error| error.to_string()),
            None => None,
        };

        let landed = TicketVerification {
            ticket_id: ticket.ticket_id.clone(),
            integration_commit_sha: verified_head.clone(),
            phase_a: phase_a_report.clone(),
            phase_b: report.clone(),
            repair_attempts: repairs,
            worktree_path: worktree_path.to_path_buf(),
            worktree_teardown_failure,
        };
        // Persist `tickets/<ticket_id>.json` and update in-memory progress BEFORE emitting
        // `TicketSucceeded` and `TicketStatusChanged(MergingIntegration -> Succeeded)` so a crash
        // or a concurrent Stage 4 check observing the events always finds the ledger on disk.
        self.record_success(
            project_id,
            &ticket.brief_id,
            &ticket.ticket_id,
            vec![phase_a_report.clone(), report.clone()],
        );
        if let Err(error) = self.persist_landed_ticket(project_id, &ticket.brief_id, &landed) {
            eprintln!(
                "panel-worker: ticket {} landed but its ledger record could not be written: {error}",
                landed.ticket_id
            );
        }

        self.emit(WorkerEvent::TicketSucceeded(TicketSucceededEvent {
            brief_id: Some(ticket.brief_id.clone()),
            ticket_id: ticket.ticket_id.clone(),
            integration_commit_sha: verified_head,
            verify_report: report.clone(),
        }))?;
        self.transition(
            &ticket.brief_id,
            &ticket.ticket_id,
            TicketStatus::MergingIntegration,
            TicketStatus::Succeeded,
            Some(report),
        )?;
        Ok(PhaseBOutcome::Succeeded(Box::new(landed)))
    }

    /// Merge the integration head into the ticket worktree, aborting the dirty state on conflict.
    ///
    /// Returns `Ok(Err((conflicting_files, git_detail)))` for a conflict, and `Err` only when Git
    /// itself could not be run. Leaving a conflicted index behind would make the agent's next commit
    /// a partial merge, so the abort is part of this function rather than the caller's job.
    async fn merge_integration_head(
        &self,
        git: &Git,
        worktree_path: &Path,
        integration_head_sha: &str,
    ) -> Result<Result<(), (Vec<String>, String)>, VerifyLoopError> {
        let message = format!("merge integration {integration_head_sha} for Phase B");
        let output = git
            .execute(
                worktree_path,
                &["merge", "--no-edit", "-m", &message, integration_head_sha],
            )
            .await?;
        if output.status.success() {
            return Ok(Ok(()));
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let files = git
            .run_in(worktree_path, &["diff", "--name-only", "--diff-filter=U"])
            .await
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        // Best effort: a merge that failed before touching the index has nothing to abort.
        let _ = git.execute(worktree_path, &["merge", "--abort"]).await;
        Ok(Err((files, detail)))
    }

    /// The `OwnedMutexGuard`-protected worktree teardown is deliberately part of [`Self::phase_b`]:
    /// the spec's order is *remove worktree → release lock → report success*.
    async fn is_ancestor(
        &self,
        git: &Git,
        dir: &Path,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, VerifyLoopError> {
        let output = git
            .execute(dir, &["merge-base", "--is-ancestor", ancestor, descendant])
            .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            // `--is-ancestor` answers with exit code 1, which is a verdict rather than a failure.
            Some(1) => Ok(false),
            _ => Err(git.error(
                dir,
                &["merge-base", "--is-ancestor", ancestor, descendant],
                &output,
            )),
        }
    }

    /// Commit whatever the agent left uncommitted, so the diff Phase A reads is the whole change.
    async fn capture_worktree_changes(
        &self,
        worktree_path: &Path,
        ticket_id: &str,
    ) -> Result<(), VerifyLoopError> {
        let git = self.git();
        let status = git
            .run_in(worktree_path, &["status", "--porcelain"])
            .await?;
        if status.trim().is_empty() {
            return Ok(());
        }
        git.run_in(worktree_path, &["add", "-A"]).await?;
        let message = format!("ticket {ticket_id}: capture agent work before Phase A");
        // `--no-verify`: a ticket worktree is not the developer's commit path, and an inherited
        // pre-commit hook that needs a toolchain this session lacks would fail a good ticket.
        git.run_in(
            worktree_path,
            &["commit", "--no-verify", "--quiet", "-m", &message],
        )
        .await?;
        Ok(())
    }

    /// The merge base of the ticket worktree and the integration branch.
    async fn merge_base(
        &self,
        worktree_path: &Path,
        integration_branch: &str,
    ) -> Result<String, VerifyLoopError> {
        self.git()
            .run_in(worktree_path, &["merge-base", "HEAD", integration_branch])
            .await
    }

    /// Every file the ticket changed since it forked from the integration branch.
    async fn changed_files(
        &self,
        worktree_path: &Path,
        base: &str,
    ) -> Result<Vec<String>, VerifyLoopError> {
        let output = self
            .git()
            .run_in(worktree_path, &["diff", "--name-only", base, "HEAD"])
            .await?;
        Ok(output
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect())
    }

    /// Run `cmds` in `cwd` in order, stopping at the first failure.
    ///
    /// Stopping is deliberate: the report exists to tell the agent what to fix, and a second
    /// command's noise after the first failure hides the cause.
    async fn run_verify_cmds(
        &self,
        cwd: &Path,
        ticket_id: Option<&str>,
        cmds: &[String],
        phase: VerifyPhase,
    ) -> VerifyReport {
        let mut results = Vec::new();
        for command in cmds {
            let started = Instant::now();
            let mut command_process = Command::new("sh");
            command_process
                .arg("-c")
                .arg(command)
                .current_dir(cwd)
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                // A verify command is a whole process tree (`cargo test` spawns rustc, the test
                // binary and whatever the test itself runs). The timeout below must kill the *tree*,
                // which needs its own process group, and the leader must be killed on drop as well so
                // an abandoned `output()` future cannot leave anything behind.
                .kill_on_drop(true);
            #[cfg(unix)]
            command_process.process_group(0);
            // `spawn` + `wait_with_output` rather than `output()`, because both the timeout branch
            // and an abrupt future cancellation (e.g. `AbortSession` or daemon shutdown) need the
            // group id to kill the whole process tree; `output()` keeps the pid to itself.
            let spawn = command_process.spawn();
            let group_id = spawn.as_ref().ok().and_then(tokio::process::Child::id);
            let mut pg_guard = ProcessGroupDropGuard(group_id);
            let run = async {
                match spawn {
                    Ok(child) => child.wait_with_output().await,
                    Err(error) => Err(error),
                }
            };
            let (exit_code, raw) = match tokio::time::timeout(self.verify_cmd_timeout, run).await {
                Ok(Ok(output)) => {
                    // The child exited and was reaped: disarm so the pid is never signalled later.
                    pg_guard.disarm();
                    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if !stderr.trim().is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&stderr);
                    }
                    (output.status.code().unwrap_or(-1), combined)
                }
                Ok(Err(error)) => {
                    pg_guard.disarm();
                    (127, format!("command could not be spawned: {error}"))
                }
                Err(_) => {
                    // The `wait_with_output` future was dropped by the timeout, so `kill_on_drop`
                    // already signalled the leader. Terminate the entire process group now so no
                    // descendant survives into the next command or repair turn.
                    pg_guard.terminate_now();
                    (
                        TIMEOUT_EXIT_CODE,
                        format!(
                            "command timed out after {:?} and was killed, including its process group",
                            self.verify_cmd_timeout
                        ),
                    )
                }
            };
            let log_tail =
                self.scrubbed_text(&tail_of(&raw, self.log_tail_lines, LOG_TAIL_MAX_BYTES));
            results.push(VerifyCmdResult {
                command: command.clone(),
                exit_code,
                duration_ms: started.elapsed().as_millis() as u64,
                log_tail,
            });
            if exit_code != 0 {
                break;
            }
        }
        VerifyReport {
            ticket_id: ticket_id.map(str::to_string),
            phase,
            passed: results.len() == cmds.len()
                && results.iter().all(|result| result.exit_code == 0),
            results,
            ran_at_ms: now_unix_millis(),
        }
    }

    // -- Stage 3 diagnosis -----------------------------------------------

    /// The repair prompt Phase A's failure deserves.
    fn phase_a_diagnosis(&self, ticket: &TicketSpec, verdict: &PhaseAVerdict) -> String {
        match verdict {
            PhaseAVerdict::Passed(_) => String::new(),
            PhaseAVerdict::OutOfBounds {
                changed_files,
                out_of_bounds,
            } => {
                let mut text = format!(
                    "Phase A (VerifyingTicket) rejected ticket {}: {} file(s) changed outside \
                     owned_paths.\noutside the boundary:\n",
                    ticket.ticket_id,
                    out_of_bounds.len()
                );
                for path in out_of_bounds {
                    text.push_str(&format!("- {path}\n"));
                }
                text.push_str(&format!(
                    "owned_paths: {}\nchanged files: {}\n",
                    ticket.owned_paths.join(", "),
                    changed_files.join(", ")
                ));
                text.push_str(
                    "Revert or relocate those changes so that only owned_paths are modified, commit, \
                     and stop. Phase A re-runs automatically; no human is asked.",
                );
                text
            }
            PhaseAVerdict::CommandFailed(report) => {
                let mut text = format!(
                    "Phase A (VerifyingTicket) failed for ticket {}.\n",
                    ticket.ticket_id
                );
                text.push_str(&self.describe_failed_command(report));
                text.push_str(
                    "Fix the failure, commit, and stop. Phase A re-runs automatically; no human is \
                     asked.",
                );
                text
            }
        }
    }

    /// The repair prompt Phase B's failure deserves.
    fn phase_b_diagnosis(
        &self,
        ticket: &TicketSpec,
        integration_branch: &str,
        outcome: &PhaseBOutcome,
    ) -> String {
        match outcome {
            PhaseBOutcome::Succeeded { .. } => String::new(),
            PhaseBOutcome::MergeConflict {
                integration_head_sha,
                files,
                detail,
            } => {
                let mut text = format!(
                    "Phase B (MergingIntegration) could not merge `{integration_branch}` at \
                     {integration_head_sha} into your worktree: {} conflicted file(s).\n",
                    files.len()
                );
                for file in files {
                    text.push_str(&format!("- {file}\n"));
                }
                text.push_str(&format!("git said: {}\n", self.scrubbed_text(detail)));
                text.push_str(
                    "Absorb that integration head into your branch (merge or rebase it), resolve every \
                     conflict, keep the change inside owned_paths, commit, and stop. Phase A → Phase B \
                     re-runs automatically; no human is asked.",
                );
                text
            }
            PhaseBOutcome::VerifyFailed {
                integration_head_sha,
                report,
            } => {
                let mut text = format!(
                    "Phase B (MergingIntegration) failed for ticket {} after merging \
                     `{integration_branch}` at {integration_head_sha}: the merge was clean but the \
                     ticket's commands regressed.\n",
                    ticket.ticket_id
                );
                text.push_str(&self.describe_failed_command(report));
                text.push_str(
                    "Repair the regression caused by the merged work, commit, and stop. Phase A → \
                     Phase B re-runs automatically; no human is asked.",
                );
                text
            }
        }
    }

    fn describe_failed_command(&self, report: &VerifyReport) -> String {
        let Some(result) = report.results.last() else {
            return "no verification command ran.\n".to_string();
        };
        format!(
            "`{}` exited {} after {} ms.\noutput tail:\n```\n{}\n```\n",
            result.command, result.exit_code, result.duration_ms, result.log_tail
        )
    }

    // -- Stage 4 ---------------------------------------------------------

    /// Build, sanitize, and queue a requirement's `AcceptanceBundle`.
    ///
    /// Refuses to run until every ticket in `request.expected_ticket_ids` has reported `Succeeded`
    /// through [`Self::run_ticket`]: the sign-off package is the Commander's evidence that the whole
    /// brief landed, so a bundle built from a partial integration branch would be worse than none.
    ///
    /// A successful call also records the offer ([`Self::record_stage4_offer`]), which is what keeps
    /// [`Self::accept_when_complete`] from rebuilding the same bundle after a daemon restart.
    pub async fn stage4_accept(
        &self,
        request: Stage4Request,
    ) -> Result<Stage4Acceptance, VerifyLoopError> {
        if request.project_id.trim().is_empty() || request.brief_id.trim().is_empty() {
            return Err(VerifyLoopError::InvalidRequest(
                "stage4_accept needs a project_id and a brief_id".to_string(),
            ));
        }
        let integration_branch = self.worktrees.integration_branch(&request.brief_id)?;
        let ticket_reports = self.completed_ticket_reports(&request)?;

        let git = self.git();
        let integration_head_sha = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{integration_branch}"),
            ])
            .await?;
        let global_verify_report = self
            .run_global_acceptance(
                &request.project_id,
                &request.brief_id,
                &integration_head_sha,
                &request.global_acceptance_cmds,
            )
            .await?;

        // Both diffs are pinned to the commit the bundle names, so the file counts, the contract
        // diffs and `head_commit_sha` cannot describe three different integration states.
        let base = self
            .merge_base_with(&git, &request.target_branch, &integration_head_sha)
            .await?;
        let file_diffs = self
            .file_diff_summaries(&git, &base, &integration_head_sha)
            .await?;
        let contract_diffs = self
            .contract_diff_summaries(&git, &base, &integration_head_sha)
            .await?;

        let mut bundle = AcceptanceBundle {
            project_id: request.project_id.clone(),
            brief_id: request.brief_id.clone(),
            head_commit_sha: integration_head_sha,
            integration_branch,
            file_diffs,
            contract_diffs,
            ticket_reports,
            global_verify_report,
            generated_at_ms: now_unix_millis(),
        };
        // Fail closed: every ingredient was scrubbed as it was collected, so a violation here means
        // the package as a whole is not safe to publish and there is nothing to sign off.
        self.sanitizer.scrub_and_validate(&mut bundle)?;
        let envelope = self.emit(WorkerEvent::AcceptanceBundleReady(
            AcceptanceBundleReadyEvent {
                bundle: bundle.clone(),
            },
        ))?;
        // The offer is now durable twice over: the event is in the outbound WAL queue (`hub_link`
        // retires it only once the Hub has acked it), and this marker says "do not build it again".
        // A marker that cannot be written is reported rather than fatal — the bundle is already
        // queued, and the Hub absorbs a duplicate offer — but it is the difference between one
        // `global_acceptance_cmds` run per completed requirement and one per daemon boot.
        if let Err(error) = self.record_stage4_offer(
            &request.project_id,
            &request.brief_id,
            &bundle.head_commit_sha,
        ) {
            eprintln!(
                "panel-worker: could not record the Stage 4 offer for {}: {error}",
                request.brief_id
            );
        }
        Ok(Stage4Acceptance { bundle, envelope })
    }

    /// Build the brief's Stage 4 bundle **if** every ticket it is expected to land has landed.
    ///
    /// This is the trigger the shipped binaries were missing: nothing in the protocol asks for a
    /// bundle, so the daemon offers one after each landing and once at startup, and this call
    /// decides whether the requirement is complete. The expected set comes from the durable ledger
    /// ([`Self::expected_ticket_ids`]), never from the tickets this process happens to remember.
    ///
    /// `Ok(None)` is the normal answer and means "not complete yet" — no tickets expected, or at
    /// least one still owed — so callers do not have to interpret a refusal.
    ///
    /// A requirement whose sign-off was already offered also answers `Ok(None)`, from a durable
    /// marker ([`Self::stage4_offered`]) rather than from memory: the `AcceptanceBundleReady` event is
    /// in the outbound queue and the Hub's applied-event ledger is its retry path
    /// (`docs/adr/0001-…`), so re-building the bundle would re-run the brief's
    /// `global_acceptance_cmds` on every boot and re-deliver an offer the Hub has already closed.
    pub async fn accept_when_complete(
        &self,
        project_id: &str,
        brief_id: &str,
        target_branch: &str,
        global_acceptance_cmds: &[String],
    ) -> Result<Option<Stage4Acceptance>, VerifyLoopError> {
        // Guard with a per-brief async mutex so concurrent ticket completions cannot collide on
        // `<brief_id>-acceptance` or race past `stage4_offered` to emit duplicate bundles.
        let lock_key = IntegrationMergeLock::key(project_id, brief_id);
        let _guard = self.acceptance_lock.acquire(&lock_key).await;

        if self.stage4_offered(project_id, brief_id) {
            return Ok(None);
        }
        let expected_ticket_ids = self.expected_ticket_ids(project_id, brief_id);
        if expected_ticket_ids.is_empty() {
            return Ok(None);
        }
        let request = Stage4Request {
            project_id: project_id.to_string(),
            brief_id: brief_id.to_string(),
            target_branch: target_branch.to_string(),
            global_acceptance_cmds: global_acceptance_cmds.to_vec(),
            expected_ticket_ids,
        };
        match self.stage4_accept(request).await {
            Ok(acceptance) => Ok(Some(acceptance)),
            Err(VerifyLoopError::TicketsIncomplete { missing, .. }) => {
                // Not an error: the requirement is simply still in progress.
                eprintln!(
                    "panel-worker: {brief_id} is not ready for sign-off; still waiting on {}",
                    missing.join(", ")
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Finish the accepted requirement locally: merge the integration branch into `target_branch`,
    /// or archive it as a tag.
    ///
    /// The developer's own working tree is never touched: a fast-forward moves
    /// `refs/heads/<target_branch>` directly via `git update-ref`, and a diverged `target_branch`
    /// (for example when a sibling brief already merged into `main`) is merged inside a temporary
    /// detached checkout. If that merge hits a Git conflict, `git merge --abort` cleans up the
    /// checkout, `target_branch` is left completely untouched, `WorkerEvent::AcceptanceFinalizeFailed`
    /// is queued with the sanitized conflict summary, and [`VerifyLoopError::MergeConflict`] is
    /// returned — never silently overwriting or mutating an already-signed-off branch (ADR-0011).
    pub async fn finalize_acceptance(
        &self,
        command: FinalizeAcceptanceCommand,
    ) -> Result<FinalizeOutcome, VerifyLoopError> {
        let expected_branch = self.worktrees.integration_branch(&command.brief_id)?;
        if command.integration_branch != expected_branch {
            return Err(VerifyLoopError::InvalidRequest(format!(
                "finalize named {:?} but requirement {} owns {:?}",
                command.integration_branch, command.brief_id, expected_branch
            )));
        }
        let git = self.git();
        let actual = git
            .run(&[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{expected_branch}"),
            ])
            .await?;
        if actual != command.integration_commit_sha {
            return Err(VerifyLoopError::SignedOffCommitMismatch {
                integration_branch: expected_branch,
                signed_off: command.integration_commit_sha,
                actual,
            });
        }

        match command.mode {
            FinalizeAcceptanceMode::LocalMerge => {
                let target_ref = format!("refs/heads/{}", command.target_branch);
                let target_head = git.run(&["rev-parse", "--verify", &target_ref]).await?;
                if self
                    .is_ancestor(
                        &git,
                        self.worktrees.repo_root(),
                        &target_head,
                        &command.integration_commit_sha,
                    )
                    .await?
                {
                    git.run(&[
                        "update-ref",
                        &target_ref,
                        &command.integration_commit_sha,
                        &target_head,
                    ])
                    .await?;
                    return Ok(FinalizeOutcome {
                        mode: command.mode,
                        commit_sha: command.integration_commit_sha,
                        target_branch: Some(command.target_branch),
                        tag: None,
                    });
                }

                // If the signed-off commit is already behind `target_branch` (for example already
                // merged before newer commits landed on `target_branch`), report `NotFastForward`
                // instead of attempting a redundant merge.
                if self
                    .is_ancestor(
                        &git,
                        self.worktrees.repo_root(),
                        &command.integration_commit_sha,
                        &target_head,
                    )
                    .await?
                {
                    return Err(VerifyLoopError::NotFastForward {
                        target_branch: command.target_branch,
                        target_head,
                        integration_commit_sha: command.integration_commit_sha,
                    });
                }

                // Diverged branches (e.g. concurrent Brief #1 already merged into `main`): perform
                // a real three-way merge inside a temporary detached worktree so the developer's
                // checkout is untouched, and fail closed with `git merge --abort` +
                // `AcceptanceFinalizeFailed` on any conflict.
                let merge_dir = self.worktrees.ticket_worktree_path(
                    &command.project_id,
                    &command.brief_id,
                    FINALIZE_CHECKOUT_SUFFIX,
                )?;
                if let Some(parent) = merge_dir.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|source| VerifyLoopError::io(parent, source))?;
                }
                if merge_dir.exists() {
                    Self::remove_checkout(&git, &merge_dir).await;
                }
                let merge_dir_str = utf8_path(&merge_dir)?;
                git.run(&["worktree", "add", "--detach", merge_dir_str, &target_head])
                    .await?;

                let merge_message = format!(
                    "merge {} into {}",
                    command.integration_branch, command.target_branch
                );
                let merge_output = git
                    .execute(
                        &merge_dir,
                        &[
                            "merge",
                            "--no-edit",
                            "-m",
                            &merge_message,
                            &command.integration_commit_sha,
                        ],
                    )
                    .await;

                let merge_output = match merge_output {
                    Ok(output) => output,
                    Err(error) => {
                        Self::remove_checkout(&git, &merge_dir).await;
                        return Err(error);
                    }
                };

                if !merge_output.status.success() {
                    let stderr = String::from_utf8_lossy(&merge_output.stderr)
                        .trim()
                        .to_string();
                    let stdout = String::from_utf8_lossy(&merge_output.stdout)
                        .trim()
                        .to_string();
                    let files: Vec<String> = git
                        .run_in(&merge_dir, &["diff", "--name-only", "--diff-filter=U"])
                        .await
                        .unwrap_or_default()
                        .lines()
                        .map(|line| line.trim().to_string())
                        .filter(|line| !line.is_empty())
                        .collect();
                    // Abort the conflicted merge cleanly before removing the temporary worktree,
                    // leaving `target_branch` completely untouched.
                    let _ = git.execute(&merge_dir, &["merge", "--abort"]).await;
                    Self::remove_checkout(&git, &merge_dir).await;

                    let conflict_detail = if !stderr.is_empty() { stderr } else { stdout };
                    let raw_reason = if files.is_empty() {
                        format!(
                            "merge into `{}` failed: {}",
                            command.target_branch, conflict_detail
                        )
                    } else {
                        let rendered_files: Vec<String> = files
                            .iter()
                            .map(|file| format!("{REPO_ROOT_PLACEHOLDER}/{file}"))
                            .collect();
                        format!(
                            "merge conflict against `{}` in {}: {}",
                            command.target_branch,
                            rendered_files.join(", "),
                            conflict_detail
                        )
                    };
                    let reason = self.scrubbed_text(&raw_reason);
                    let _ = self.emit(WorkerEvent::AcceptanceFinalizeFailed(
                        AcceptanceFinalizeFailedEvent {
                            brief_id: command.brief_id.clone(),
                            target_branch: command.target_branch.clone(),
                            head_commit_sha: command.integration_commit_sha.clone(),
                            reason: reason.clone(),
                        },
                    ));
                    return Err(VerifyLoopError::MergeConflict {
                        target_branch: command.target_branch,
                        target_head,
                        integration_commit_sha: command.integration_commit_sha,
                        files,
                        reason,
                    });
                }

                let merged_sha = match git.run_in(&merge_dir, &["rev-parse", "HEAD"]).await {
                    Ok(sha) => sha,
                    Err(error) => {
                        Self::remove_checkout(&git, &merge_dir).await;
                        return Err(error);
                    }
                };
                Self::remove_checkout(&git, &merge_dir).await;

                git.run(&["update-ref", &target_ref, &merged_sha, &target_head])
                    .await?;
                Ok(FinalizeOutcome {
                    mode: command.mode,
                    commit_sha: merged_sha,
                    target_branch: Some(command.target_branch),
                    tag: None,
                })
            }
            FinalizeAcceptanceMode::TagArchive => {
                let tag = acceptance_tag(&command.brief_id);
                let tag_ref = format!("refs/tags/{tag}");
                let exists = git
                    .execute(
                        self.worktrees.repo_root(),
                        &["rev-parse", "--verify", "--quiet", &tag_ref],
                    )
                    .await?
                    .status
                    .success();
                if exists {
                    return Err(VerifyLoopError::TagExists { tag });
                }
                git.run(&["tag", &tag, &command.integration_commit_sha])
                    .await?;
                Ok(FinalizeOutcome {
                    mode: command.mode,
                    commit_sha: command.integration_commit_sha,
                    target_branch: None,
                    tag: Some(tag),
                })
            }
        }
    }

    /// The Phase A and Phase B evidence of every expected ticket, in ticket-id order.
    ///
    /// Two sources, and the in-memory map wins: it holds the tickets this process landed *and*
    /// repaired, while the per-brief ledger ([`Self::persisted_tickets`]) holds only the state Phase B
    /// recorded, so a ticket still in repair here must not be described by its older ledger row. The
    /// ledger is the fallback that makes a restarted process answerable at all: reading only the map
    /// — as this method used to — made Stage 4 answer `TicketsIncomplete` forever after a restart
    /// while the Hub's own DB-driven gate believed the brief was acceptable.
    fn completed_ticket_reports(
        &self,
        request: &Stage4Request,
    ) -> Result<Vec<VerifyReport>, VerifyLoopError> {
        let mut records: BTreeMap<String, Vec<VerifyReport>> = self
            .persisted_tickets(&request.project_id, &request.brief_id)
            .into_iter()
            .map(|landed| {
                (
                    landed.ticket_id.clone(),
                    vec![landed.phase_a.clone(), landed.phase_b.clone()],
                )
            })
            .collect();

        let progress = self
            .progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(in_memory) =
            progress.get(&Self::progress_key(&request.project_id, &request.brief_id))
        {
            for (ticket_id, reports) in &in_memory.reports {
                records.insert(ticket_id.clone(), reports.clone());
            }
        }
        drop(progress);

        let missing: Vec<String> = request
            .expected_ticket_ids
            .iter()
            .filter(|ticket_id| !records.contains_key(*ticket_id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(VerifyLoopError::TicketsIncomplete {
                brief_id: request.brief_id.clone(),
                missing,
            });
        }
        Ok(records
            .into_iter()
            .filter(|(ticket_id, _)| request.expected_ticket_ids.contains(ticket_id))
            .flat_map(|(_, reports)| reports)
            .collect())
    }

    /// Run the Stage 4 commands on a detached checkout of the integration branch.
    ///
    /// The checkout is a plain (writable) worktree beside the ticket worktrees: `global_acceptance_cmds`
    /// build and test the whole tree, so unlike a Stage 2 snapshot it must be writable. It is created
    /// and removed inside this call, so a sign-off never leaves a checkout behind.
    async fn run_global_acceptance(
        &self,
        project_id: &str,
        brief_id: &str,
        integration_head_sha: &str,
        cmds: &[String],
    ) -> Result<VerifyReport, VerifyLoopError> {
        let git = self.git();
        let path = self.worktrees.ticket_worktree_path(
            project_id,
            brief_id,
            ACCEPTANCE_CHECKOUT_SUFFIX,
        )?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|source| VerifyLoopError::io(parent, source))?;
        }
        if path.exists() {
            Self::remove_checkout(&git, &path).await;
        }
        let path_str = utf8_path(&path)?;
        git.run(&[
            "worktree",
            "add",
            "--detach",
            path_str,
            integration_head_sha,
        ])
        .await?;
        let report = self
            .run_verify_cmds(&path, None, cmds, VerifyPhase::GlobalAcceptance)
            .await;
        Self::remove_checkout(&git, &path).await;
        Ok(report)
    }

    /// Remove one acceptance checkout, falling back to a plain directory delete.
    async fn remove_checkout(git: &Git, path: &Path) {
        let Ok(path_str) = utf8_path(path) else {
            return;
        };
        if git
            .execute(
                &git.repo_root.clone(),
                &["worktree", "remove", "--force", path_str],
            )
            .await
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        // Git disowned a worktree before deleting its files, or the directory is not registered at
        // all: `worktree_mgr` handles the same two cases the same way.
        if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
            let _ = git
                .execute(&git.repo_root.clone(), &["worktree", "prune"])
                .await;
        }
    }

    /// Per-file change counts of the accepted commit against `target_branch`.
    ///
    /// `git diff --numstat` is the machine-readable form of the `git diff --stat` the module spec
    /// names: same file list, same counts, no box-drawing to parse.
    async fn file_diff_summaries(
        &self,
        git: &Git,
        base: &str,
        head_sha: &str,
    ) -> Result<Vec<FileDiffSummary>, VerifyLoopError> {
        let range = format!("{base}..{head_sha}");
        let numstat = git.run(&["diff", "--numstat", &range]).await?;
        Ok(numstat
            .lines()
            .filter_map(|line| {
                let mut columns = line.split('\t');
                let additions = columns.next()?;
                let deletions = columns.next()?;
                let path = columns.next()?;
                Some(FileDiffSummary {
                    path: format!("{REPO_ROOT_PLACEHOLDER}/{path}"),
                    // A binary file arrives as `-`/`-`: it changed, but it has no line counts.
                    additions: additions.parse().unwrap_or(0),
                    deletions: deletions.parse().unwrap_or(0),
                })
            })
            .collect())
    }

    /// The public contract signature changes between `base` and `head_sha`.
    ///
    /// A diff line that opens with `pub` is a declaration head, so it is a signature by
    /// construction: the implementation body is on later lines, which this never reads. Items are
    /// paired by declared name, which is what turns "one line removed, one added" into
    /// [`ContractChange::SignatureChanged`] instead of a spurious removal plus addition.
    async fn contract_diff_summaries(
        &self,
        git: &Git,
        base: &str,
        head_sha: &str,
    ) -> Result<Vec<ContractDiffSummary>, VerifyLoopError> {
        let range = format!("{base}..{head_sha}");
        let changed = git
            .run(&["diff", "--name-only", &range])
            .await?
            .lines()
            .filter(|path| path.ends_with(".rs"))
            .map(str::to_string)
            .collect::<Vec<_>>();

        let mut summaries = Vec::new();
        for path in changed {
            let diff = git.run(&["diff", "-U0", &range, "--", &path]).await?;
            let mut before: BTreeMap<String, String> = BTreeMap::new();
            let mut after: BTreeMap<String, String> = BTreeMap::new();
            for line in diff.lines() {
                let (bucket, body) = match line.as_bytes().first() {
                    Some(b'-') if !line.starts_with("---") => (&mut before, &line[1..]),
                    Some(b'+') if !line.starts_with("+++") => (&mut after, &line[1..]),
                    _ => continue,
                };
                let Some(signature) = contract_signature(body) else {
                    continue;
                };
                if let Some(name) = contract_item_name(&signature) {
                    bucket.insert(name, signature);
                }
            }
            let module = rust_module_path(&path);
            let sanitized_path = format!("{REPO_ROOT_PLACEHOLDER}/{path}");
            for (name, before_signature) in &before {
                let item_path = format!("{module}::{name}");
                match after.get(name) {
                    Some(after_signature) => summaries.push(ContractDiffSummary {
                        path: sanitized_path.clone(),
                        item_path,
                        change: ContractChange::SignatureChanged,
                        before_signature: Some(before_signature.clone()),
                        after_signature: Some(after_signature.clone()),
                    }),
                    None => summaries.push(ContractDiffSummary {
                        path: sanitized_path.clone(),
                        item_path,
                        change: ContractChange::Removed,
                        before_signature: Some(before_signature.clone()),
                        after_signature: None,
                    }),
                }
            }
            for (name, after_signature) in &after {
                if before.contains_key(name) {
                    continue;
                }
                summaries.push(ContractDiffSummary {
                    path: sanitized_path.clone(),
                    item_path: format!("{module}::{name}"),
                    change: ContractChange::Added,
                    before_signature: None,
                    after_signature: Some(after_signature.clone()),
                });
            }
        }
        summaries.sort_by(|left, right| {
            (left.path.as_str(), left.item_path.as_str())
                .cmp(&(right.path.as_str(), right.item_path.as_str()))
        });
        Ok(summaries)
    }

    async fn merge_base_with(
        &self,
        git: &Git,
        left: &str,
        right: &str,
    ) -> Result<String, VerifyLoopError> {
        git.run(&["merge-base", left, right]).await
    }

    // -- plumbing --------------------------------------------------------

    /// Deliver one prompt and wait for this session's run to end.
    ///
    /// `agent_end` (`SessionEnded`) is the completion signal, not `TurnCompleted`: one prompt may
    /// span several turns (a tool-heavy ticket usually does), and only the end of the run means the
    /// agent has stopped editing. A session that ends with `will_retry` set keeps waiting, because
    /// `pi` is telling us it has not finished.
    async fn drive_agent(
        &self,
        session: &Arc<tokio::sync::Mutex<Box<dyn ManagedAgentSession>>>,
        session_id: &str,
        message: &str,
        kind: PromptKind,
        ticket_id: &str,
    ) -> Result<(), VerifyLoopError> {
        // Subscribe before prompting: a broadcast channel only delivers what is published after the
        // subscription, and a fast agent can finish inside `send_prompt`. Release the session mutex
        // immediately afterwards so `HubCommand::InjectFeedback` can steer the live agent while
        // this task awaits `SessionEnded`.
        let mut events = {
            let mut guard = session.lock().await;
            let events = guard.subscribe_events();
            match kind {
                PromptKind::Initial => guard.send_prompt(message).await?,
                PromptKind::Feedback => guard.inject_feedback(message).await?,
            }
            events
        };
        let wait = async {
            loop {
                match events.recv().await {
                    Ok(AgentTelemetryEvent::SessionEnded {
                        session_id: ended,
                        will_retry,
                    }) if ended == session_id && !will_retry => return Ok(()),
                    // (ticket 26 / #28 territory) `pi` refused the command, so the run never began.
                    // Waiting for `agent_end` here would spend the whole turn timeout on a session
                    // that is idle; the rejection is `pi`'s answer and the turn is over.
                    Ok(AgentTelemetryEvent::CommandRejected {
                        session_id: rejected,
                        error,
                        ..
                    }) if rejected == session_id => {
                        return Err(VerifyLoopError::AgentCommandRejected {
                            ticket_id: ticket_id.to_string(),
                            session_id: session_id.to_string(),
                            error,
                        });
                    }
                    // Another session's event, a lagged receiver, or a run `pi` intends to retry.
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    // The event source is gone: nothing more can arrive, so the run is over.
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        };
        match tokio::time::timeout(self.agent_turn_timeout, wait).await {
            Ok(outcome) => outcome,
            Err(_) => Err(VerifyLoopError::AgentTurnTimedOut {
                ticket_id: ticket_id.to_string(),
                session_id: session_id.to_string(),
                after: self.agent_turn_timeout,
            }),
        }
    }

    /// Give up on a ticket: emit the failure the Hub turns into a card, then hand the caller its
    /// reason.
    async fn fail_ticket(
        &self,
        brief_id: &str,
        ticket_id: &str,
        status: TicketStatus,
        attempts: u32,
        diagnosis: String,
        last_report: Option<VerifyReport>,
    ) -> VerifyLoopError {
        // A failure is the one Stage 3 outcome a human sees, so it goes through the sanitizer too.
        let reason = self.scrubbed_text(&diagnosis);
        if let Err(error) = self.transition(
            brief_id,
            ticket_id,
            status,
            TicketStatus::Failed,
            last_report,
        ) {
            return error;
        }
        if let Err(error) = self.emit(WorkerEvent::TicketFailed(TicketFailedEvent {
            brief_id: Some(brief_id.to_string()),
            ticket_id: ticket_id.to_string(),
            reason: reason.clone(),
        })) {
            return error;
        }
        VerifyLoopError::RetryBudgetExhausted {
            ticket_id: ticket_id.to_string(),
            attempts,
            reason,
        }
    }

    fn record_success(
        &self,
        project_id: &str,
        brief_id: &str,
        ticket_id: &str,
        reports: Vec<VerifyReport>,
    ) {
        self.progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(Self::progress_key(project_id, brief_id))
            .or_default()
            .reports
            .insert(ticket_id.to_string(), reports);
    }

    /// Emit a `TicketStatusChanged` event after checking the transition against `panel-protocol`.
    fn transition(
        &self,
        brief_id: &str,
        ticket_id: &str,
        from: TicketStatus,
        to: TicketStatus,
        report: Option<VerifyReport>,
    ) -> Result<(), VerifyLoopError> {
        self.status_changed(brief_id, ticket_id, from, to, report, None)
    }

    /// A Phase A/B retry edge (`VerifyingTicket → Running`, `MergingIntegration → Running`).
    ///
    /// It carries the repair the loop just spent, which is the only place a `retry_count` exists:
    /// the Hub writes it into `tickets.retry_count` and the console renders the persisted number
    /// (`docs/adr/0008-the-console-reads-persisted-stage-3-4-facts.md` §2). A repair-free transition
    /// carries `None`, so a re-delivered report cannot reset a count the Hub already records.
    fn transition_after_repair(
        &self,
        brief_id: &str,
        ticket_id: &str,
        from: TicketStatus,
        to: TicketStatus,
        repairs: u32,
    ) -> Result<(), VerifyLoopError> {
        self.status_changed(brief_id, ticket_id, from, to, None, Some(repairs))
    }

    /// The one emitter behind [`Self::transition`] and [`Self::transition_after_repair`].
    fn status_changed(
        &self,
        brief_id: &str,
        ticket_id: &str,
        from: TicketStatus,
        to: TicketStatus,
        report: Option<VerifyReport>,
        repair_count: Option<u32>,
    ) -> Result<(), VerifyLoopError> {
        from.can_transition_to(to)
            .map_err(|error| VerifyLoopError::IllegalTransition {
                ticket_id: ticket_id.to_string(),
                from,
                to,
                detail: error.to_string(),
            })?;
        self.emit(WorkerEvent::TicketStatusChanged(TicketStatusChangedEvent {
            brief_id: Some(brief_id.to_string()),
            ticket_id: ticket_id.to_string(),
            from,
            to,
            verify_report: report,
            repair_count,
        }))?;
        Ok(())
    }

    fn emit(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, VerifyLoopError> {
        Ok(self.outbound.enqueue_event(event)?)
    }

    /// Path-normalize `text` and refuse to forward anything a sanitizer layer still blocks.
    ///
    /// Diagnosis travels to the *local* agent and evidence travels to the *Hub*, but both leave this
    /// process: a credential printed by a failing test would otherwise be handed to an agent that
    /// may paste it into an outbound submission. So a string that still carries a violation is
    /// replaced by a redaction notice naming the rules, never forwarded.
    fn scrubbed_text(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut value = serde_json::Value::String(text.to_string());
        let violations = self.sanitizer.scrub_value(&mut value);
        let scrubbed = match value {
            serde_json::Value::String(text) => text,
            _ => String::new(),
        };
        if violations.is_empty() {
            return scrubbed;
        }
        format!(
            "<REDACTED: {} sanitizer violation(s) in this output: {}>",
            violations.len(),
            violation_codes(&violations)
        )
    }
}

impl std::fmt::Debug for VerifyLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifyLoop")
            .field("repo_root", &self.worktrees.repo_root())
            .field("worktrees_dir", &self.worktrees.worktrees_dir())
            .field("agent_turn_timeout", &self.agent_turn_timeout)
            .field("verify_cmd_timeout", &self.verify_cmd_timeout)
            .finish_non_exhaustive()
    }
}

/// RAII guard that kills a `verify_cmds` child's entire OS process group if the command times out
/// or if the surrounding task is cancelled/dropped before the child exits cleanly.
struct ProcessGroupDropGuard(Option<u32>);

impl ProcessGroupDropGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }

    fn terminate_now(&mut self) {
        if let Some(group_id) = self.0.take() {
            crate::drivers::process_group::terminate_process_group(group_id);
        }
    }
}

impl Drop for ProcessGroupDropGuard {
    fn drop(&mut self) {
        self.terminate_now();
    }
}

fn violation_codes(violations: &[SanitizerViolation]) -> String {
    let mut codes: Vec<&str> = violations.iter().map(SanitizerViolation::code).collect();
    codes.sort_unstable();
    codes.dedup();
    codes.join(", ")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use panel_protocol::{
        AttentionResolution, AttentionResolutionKind, FinalizeAcceptanceCommand,
        FinalizeAcceptanceMode, HumanAskIdentity, TicketSucceededEvent, Tier2ApprovalTarget,
    };
    use tokio::sync::Notify;

    use super::*;
    use crate::drivers::ManagedAgentSession;
    use crate::hub_link::OutboundEventSink;
    use crate::sanitizer::SanitizerConfig;
    use crate::worktree_mgr::WorktreeManager;

    const PROJECT_ID: &str = "project-7";
    const BRIEF_ID: &str = "b1";
    const INTEGRATION: &str = "panel/b1/integration";

    /// The agent executable these tests point the driver at. The scripted driver never executes it,
    /// but [`AgentSpawnDefaults`] has no implicit default: production must name the resolved `pi`.
    const TEST_AGENT_BINARY: &str = "/bin/true";

    // -- the real Git fixture ---------------------------------------------
    //
    // A deliberate copy of `worktree_mgr`'s and `explore_compare_runner`'s fixture: every module
    // keeps `mod tests` private, and a shared test-scaffolding module would widen the crate's
    // surface for no production benefit.

    struct TempRepo {
        dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl TempRepo {
        fn init() -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let root = dir.path().join("repo");
            std::fs::create_dir_all(&root).expect("repo dir");
            let repo = Self { dir, root };
            repo.git(&["init", "--initial-branch=main", "--quiet"]);
            repo.write("README.md", "baseline\n");
            repo.write("src/shared.rs", "pub const A: u32 = 0;\n");
            repo.write(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u32 {\n    1\n}\n",
            );
            repo.commit_all("initial commit");
            repo
        }

        fn root(&self) -> &Path {
            &self.root
        }

        fn temp_dir(&self) -> &Path {
            self.dir.path()
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir");
            }
            std::fs::write(&path, contents).expect("write fixture file");
        }

        fn commit_all(&self, message: &str) -> String {
            self.git(&["add", "-A"]);
            self.git(&["commit", "--quiet", "-m", message]);
            self.head_sha()
        }

        fn head_sha(&self) -> String {
            self.git(&["rev-parse", "HEAD"])
        }

        /// Run `git` in the fixture repository and panic on failure, returning trimmed stdout.
        fn git(&self, args: &[&str]) -> String {
            let output = git_command(&self.root, args);
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
    }

    /// Run `git` with the identity `panel-worker` itself commits with, so a host without a global
    /// Git identity still gets a real commit.
    fn git_command(cwd: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args([
                "-c",
                "user.name=panel test",
                "-c",
                "user.email=panel@example.test",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("run git")
    }

    fn manager(repo: &TempRepo) -> WorktreeManager {
        WorktreeManager::with_worktrees_dir(repo.root(), repo.temp_dir().join("worktrees"))
    }

    fn sanitizer(repo: &TempRepo) -> Sanitizer {
        Sanitizer::new(SanitizerConfig::new(repo.root(), repo.temp_dir()))
    }

    /// The ticket worktree path the acceptance criteria name.
    fn ticket_worktree(repo: &TempRepo, ticket_id: &str) -> PathBuf {
        repo.temp_dir()
            .join("worktrees")
            .join(PROJECT_ID)
            .join(format!("{BRIEF_ID}-{ticket_id}"))
    }

    // -- the outbound seam -------------------------------------------------

    /// The outbound seam, recorded instead of written to SQLite.
    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<WorkerEvent>>,
        assigned: AtomicU64,
    }

    impl RecordingSink {
        fn events(&self) -> Vec<WorkerEvent> {
            self.events.lock().unwrap().clone()
        }

        fn succeeded(&self) -> Vec<TicketSucceededEvent> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    WorkerEvent::TicketSucceeded(succeeded) => Some(succeeded),
                    _ => None,
                })
                .collect()
        }

        fn failed(&self) -> Vec<TicketFailedEvent> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    WorkerEvent::TicketFailed(failed) => Some(failed),
                    _ => None,
                })
                .collect()
        }

        /// The repair count each status report carried, in emission order.
        fn repairs(&self) -> Vec<Option<u32>> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    WorkerEvent::TicketStatusChanged(changed) => Some(changed.repair_count),
                    _ => None,
                })
                .collect()
        }

        fn transitions(&self) -> Vec<(String, TicketStatus, TicketStatus)> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    WorkerEvent::TicketStatusChanged(changed) => {
                        Some((changed.ticket_id, changed.from, changed.to))
                    }
                    _ => None,
                })
                .collect()
        }

        fn bundles(&self) -> Vec<AcceptanceBundle> {
            self.events()
                .into_iter()
                .filter_map(|event| match event {
                    WorkerEvent::AcceptanceBundleReady(ready) => Some(ready.bundle),
                    _ => None,
                })
                .collect()
        }
    }

    impl OutboundEventSink for RecordingSink {
        fn enqueue_event(&self, event: WorkerEvent) -> Result<WorkerEventEnvelope, HubLinkError> {
            let seq_id = self.assigned.fetch_add(1, Ordering::SeqCst) + 1;
            self.events.lock().unwrap().push(event.clone());
            Ok(WorkerEventEnvelope {
                seq_id,
                worker_id: "worker-test".to_string(),
                emitted_at_ms: 1_732_000_000_000,
                event,
            })
        }
    }

    // -- the scripted Stage 3 agent ---------------------------------------

    /// One thing the scripted agent does when it is prompted.
    enum Step {
        /// Write and/or delete files, commit them, then optionally wait for the test's gate.
        ///
        /// The gate is how a test controls *when* a concurrent ticket lands: the agent has finished
        /// its edits but has not yet reported completion, so the test can advance
        /// `panel/<brief_id>/integration` in the gap and make Phase B's merge deterministic.
        Apply {
            write: Vec<(&'static str, &'static str)>,
            delete: Vec<&'static str>,
            gate: bool,
        },
        /// Merge the integration branch (expecting a real conflict), then write the resolution and
        /// commit the merge — exactly what a `pi` session does after a Phase B conflict diagnosis.
        MergeResolution {
            branch: &'static str,
            write: Vec<(&'static str, &'static str)>,
            delete: Vec<&'static str>,
        },
        /// Finish the turn without touching the worktree.
        Idle,
        /// Answer the prompt the way `pi` does when it refuses it
        /// (`{"type":"response","success":false,…}`): no run starts.
        RejectCommand(&'static str),
    }

    impl Step {
        fn write(files: Vec<(&'static str, &'static str)>) -> Self {
            Self::Apply {
                write: files,
                delete: Vec::new(),
                gate: false,
            }
        }

        fn write_at_gate(files: Vec<(&'static str, &'static str)>) -> Self {
            Self::Apply {
                write: files,
                delete: Vec::new(),
                gate: true,
            }
        }

        fn delete_and_write(
            delete: Vec<&'static str>,
            write: Vec<(&'static str, &'static str)>,
        ) -> Self {
            Self::Apply {
                write,
                delete,
                gate: false,
            }
        }
    }

    /// What the scripted sessions said and did, shared by the driver and the test.
    #[derive(Default)]
    struct Diary {
        spawns: Mutex<Vec<SpawnConfig>>,
        prompts: Mutex<Vec<(String, String)>>,
        feedback: Mutex<Vec<(String, String)>>,
        aborts: AtomicUsize,
        merges: AtomicUsize,
        at_gate: Notify,
        open_gate: Notify,
    }

    impl Diary {
        fn spawn_for(&self, ticket_id: &str) -> SpawnConfig {
            self.spawns
                .lock()
                .unwrap()
                .iter()
                .find(|config| match &config.profile {
                    AgentSessionProfile::Stage3Ticket { ticket_id: id, .. } => id == ticket_id,
                    _ => false,
                })
                .cloned()
                .unwrap_or_else(|| panic!("no session was spawned for ticket {ticket_id}"))
        }

        fn prompts_for(&self, ticket_id: &str) -> Vec<String> {
            self.prompts
                .lock()
                .unwrap()
                .iter()
                .filter(|(id, _)| id == ticket_id)
                .map(|(_, message)| message.clone())
                .collect()
        }

        fn feedback_for(&self, ticket_id: &str) -> Vec<String> {
            self.feedback
                .lock()
                .unwrap()
                .iter()
                .filter(|(id, _)| id == ticket_id)
                .map(|(_, message)| message.clone())
                .collect()
        }

        fn aborts(&self) -> usize {
            self.aborts.load(Ordering::SeqCst)
        }
    }

    #[derive(Clone)]
    struct ScriptedDriver {
        steps: Arc<Mutex<HashMap<String, VecDeque<Step>>>>,
        diary: Arc<Diary>,
    }

    impl ScriptedDriver {
        fn new(diary: Arc<Diary>) -> Self {
            Self {
                steps: Arc::new(Mutex::new(HashMap::new())),
                diary,
            }
        }

        fn with_steps(self, ticket_id: &str, steps: Vec<Step>) -> Self {
            self.steps
                .lock()
                .unwrap()
                .insert(ticket_id.to_string(), steps.into_iter().collect());
            self
        }
    }

    #[async_trait]
    impl AgentDriver for ScriptedDriver {
        async fn spawn(
            &self,
            cfg: SpawnConfig,
        ) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
            let ticket_id = match &cfg.profile {
                AgentSessionProfile::Stage3Ticket { ticket_id, .. } => ticket_id.clone(),
                other => panic!("a Stage 3 loop must spawn Stage3Ticket, got {other:?}"),
            };
            self.diary.spawns.lock().unwrap().push(cfg.clone());
            let (events, _) = broadcast::channel(32);
            Ok(Box::new(ScriptedSession {
                cfg,
                ticket_id,
                steps: Arc::clone(&self.steps),
                diary: Arc::clone(&self.diary),
                events,
            }))
        }
    }

    struct ScriptedSession {
        cfg: SpawnConfig,
        ticket_id: String,
        steps: Arc<Mutex<HashMap<String, VecDeque<Step>>>>,
        diary: Arc<Diary>,
        events: broadcast::Sender<AgentTelemetryEvent>,
    }

    impl ScriptedSession {
        fn write_files(&self, files: &[(&str, &str)]) {
            for (relative, contents) in files {
                let path = self.cfg.cwd.join(relative);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).expect("parent dir");
                }
                std::fs::write(&path, contents).expect("agent write");
            }
        }

        fn delete_files(&self, files: &[&str]) {
            for relative in files {
                let path = self.cfg.cwd.join(relative);
                if path.exists() {
                    std::fs::remove_file(&path).expect("agent delete");
                }
            }
        }

        fn commit_all(&self, message: &str) {
            let add = git_command(&self.cfg.cwd, &["add", "-A"]);
            assert!(add.status.success(), "git add: {:?}", add);
            let commit = git_command(
                &self.cfg.cwd,
                &["commit", "--no-verify", "--quiet", "-m", message],
            );
            assert!(
                commit.status.success(),
                "git commit failed: {}",
                String::from_utf8_lossy(&commit.stderr)
            );
        }

        fn next_step(&self) -> Step {
            self.steps
                .lock()
                .unwrap()
                .get_mut(&self.ticket_id)
                .and_then(VecDeque::pop_front)
                .unwrap_or(Step::Idle)
        }

        async fn run_step(&self) {
            match self.next_step() {
                Step::Apply {
                    write,
                    delete,
                    gate,
                } => {
                    self.write_files(&write);
                    self.delete_files(&delete);
                    self.commit_all(&format!("ticket {}: agent work", self.ticket_id));
                    if gate {
                        // The edits are committed but the turn is not over: the test may now move
                        // the integration branch before Phase A/Phase B run.
                        self.diary.at_gate.notify_one();
                        self.diary.open_gate.notified().await;
                    }
                }
                Step::MergeResolution {
                    branch,
                    write,
                    delete,
                } => {
                    let merge = git_command(&self.cfg.cwd, &["merge", "--no-edit", branch]);
                    assert!(
                        !merge.status.success(),
                        "the fixture must produce a real conflict on {branch}"
                    );
                    self.diary.merges.fetch_add(1, Ordering::SeqCst);
                    self.write_files(&write);
                    self.delete_files(&delete);
                    self.commit_all(&format!(
                        "ticket {}: resolve the Phase B conflict",
                        self.ticket_id
                    ));
                }
                Step::Idle => {}
                Step::RejectCommand(error) => {
                    // The rejection *is* the turn's outcome: no `SessionEnded` follows, which is
                    // exactly why waiting for one hangs.
                    let _ = self.events.send(AgentTelemetryEvent::CommandRejected {
                        session_id: self.cfg.session_id.clone(),
                        command_id: Some("cmd-1".to_string()),
                        error: error.to_string(),
                    });
                    return;
                }
            }
            let _ = self.events.send(AgentTelemetryEvent::SessionEnded {
                session_id: self.cfg.session_id.clone(),
                will_retry: false,
            });
        }
    }

    #[async_trait]
    impl ManagedAgentSession for ScriptedSession {
        async fn send_prompt(&mut self, message: &str) -> Result<(), DriverError> {
            self.diary
                .prompts
                .lock()
                .unwrap()
                .push((self.ticket_id.clone(), message.to_string()));
            let _ = self.events.send(AgentTelemetryEvent::SessionStarted {
                session_id: self.cfg.session_id.clone(),
            });
            self.run_step().await;
            Ok(())
        }

        async fn inject_feedback(&mut self, message: &str) -> Result<(), DriverError> {
            self.diary
                .feedback
                .lock()
                .unwrap()
                .push((self.ticket_id.clone(), message.to_string()));
            self.run_step().await;
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            self.diary.aborts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
            self.events.subscribe()
        }
    }

    // -- harness ----------------------------------------------------------

    fn ticket(ticket_id: &str, owned: &[&str], verify: &[&str]) -> TicketSpec {
        TicketSpec {
            brief_id: BRIEF_ID.to_string(),
            ticket_id: ticket_id.to_string(),
            title: format!("{ticket_id} title"),
            objective: format!("{ticket_id} objective"),
            depends_on: Vec::new(),
            owned_paths: owned.iter().map(|path| (*path).to_string()).collect(),
            shared_readonly_paths: vec!["README.md".to_string()],
            verify_cmds: verify.iter().map(|cmd| (*cmd).to_string()).collect(),
            acceptance_criteria: vec![format!("{ticket_id} satisfies its criteria")],
            integration_branch: INTEGRATION.to_string(),
            max_verify_retries: MAX_VERIFY_RETRIES,
        }
    }

    fn stage3_request(repo: &TempRepo) -> Stage3Request {
        Stage3Request {
            project_id: PROJECT_ID.to_string(),
            brief_id: BRIEF_ID.to_string(),
            base_commit_sha: repo.head_sha(),
        }
    }

    /// The option a Stage 3 agent offers when it asks whether to reuse the existing glob helper.
    const AGENT_OPTION_REUSE: &str = "reuse";

    /// A Tier 2 approval is the answer whose effect is a *command*, not a choice: the prompt names
    /// the approved operation, so the replacement session spends the Worker's one-shot grant instead
    /// of working around a command the Commander explicitly allowed (`docs/adr/0009-…`).
    #[test]
    fn a_resume_prompt_names_the_tier2_operation_the_commander_allowed() {
        let spec = ticket("T1", &["README.md"], &["grep -q usage README.md"]);
        let mut answer = escalation_answer();
        answer.tier2_approval = Some(Tier2ApprovalTarget {
            brief_id: None,
            ticket_id: "T1".to_string(),
            tool_name: "bash".to_string(),
            target: "git push origin main".to_string(),
        });

        let prompt = stage3_resume_prompt(&spec, &answer);
        assert!(
            prompt.contains("Approved operation: `bash` on `git push origin main`"),
            "the approved command is named: {prompt}"
        );
        assert!(
            prompt.contains("issue exactly that command once"),
            "the agent is told to spend the one-shot approval: {prompt}"
        );
        assert!(
            !stage3_resume_prompt(&spec, &escalation_answer()).contains("Approved operation"),
            "an answer that approved no command says nothing about one"
        );
    }

    /// The Commander's answer to that question, as the Hub re-dispatches it.
    fn escalation_answer() -> AttentionResolution {
        AttentionResolution {
            card_id: "card_answered".to_string(),
            answer_to: Some(HumanAskIdentity {
                session_id: "stage3-b1-T1".to_string(),
                ask_id: Some("ask-000001".to_string()),
            }),
            tier2_approval: None,
            resolution_kind: AttentionResolutionKind::Resolved,
            chosen_option_id: Some(AGENT_OPTION_REUSE.to_string()),
            open_question_answers: Vec::new(),
            note: "reuse the existing glob helper".to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 1_732_000_000_000,
        }
    }

    fn verify_loop(
        repo: &TempRepo,
        driver: ScriptedDriver,
        sink: Arc<RecordingSink>,
    ) -> VerifyLoop {
        VerifyLoop::new(
            manager(repo),
            Arc::new(driver),
            sink,
            sanitizer(repo),
            AgentSpawnDefaults {
                ipc_url: "http://127.0.0.1:43117".to_string(),
                ipc_token: "ipc-token".to_string(),
                pi_binary_path: PathBuf::from(TEST_AGENT_BINARY),
            },
        )
        .with_agent_turn_timeout(Duration::from_secs(20))
        .with_verify_cmd_timeout(Duration::from_secs(60))
    }

    /// A verify command that fails until `src/auth/mod.rs` says `good`, printing its own directory
    /// so the test can prove the diagnosis was path-normalized.
    const AUTH_VERIFY: &str = "if grep -q good src/auth/mod.rs; then exit 0; else \
                               echo \"auth check failed in $PWD\"; exit 1; fi";

    // -- pure helpers ------------------------------------------------------

    // The `owned_paths` boundary cases live in `owned_paths::tests` and are deliberately not
    // repeated here: one matcher, one set of cases (`crate::owned_paths`).

    #[test]
    fn a_ticket_that_states_no_retry_budget_gets_the_module_default() {
        let mut spec = ticket("T1", &["src/**"], &[]);
        spec.max_verify_retries = 0;
        assert_eq!(retry_budget(&spec), MAX_VERIFY_RETRIES);
        spec.max_verify_retries = 5;
        assert_eq!(retry_budget(&spec), 5);
        spec.max_verify_retries = 1;
        assert_eq!(retry_budget(&spec), 1);
    }

    #[test]
    fn the_stage3_prompt_states_the_boundary_and_the_commands_under_verification() {
        let spec = ticket("T1", &["src/auth/**"], &["cargo test -p demo"]);
        let prompt = stage3_prompt(&spec);
        assert!(prompt.contains("T1 objective"));
        assert!(prompt.contains("T1 satisfies its criteria"));
        assert!(
            prompt.contains("- src/auth/**"),
            "the owned paths: {prompt}"
        );
        assert!(
            prompt.contains("`cargo test -p demo`"),
            "the commands: {prompt}"
        );
        assert!(
            prompt.contains("README.md"),
            "the read-only paths: {prompt}"
        );
        assert!(
            prompt.contains("commit and stop"),
            "the agent must know to hand back rather than wait: {prompt}"
        );
        assert!(
            prompt.contains("steering prompt"),
            "the escalation rule must be stated: {prompt}"
        );

        let mut unverified = ticket("T2", &["src/**"], &[]);
        unverified.shared_readonly_paths.clear();
        let prompt = stage3_prompt(&unverified);
        assert!(prompt.contains("No verification commands"));
        assert!(!prompt.contains("read, but never write"));
    }

    #[test]
    fn contract_signatures_and_item_names_survive_the_usual_qualifiers() {
        assert_eq!(
            rust_module_path("crates/panel-protocol/src/state.rs"),
            "panel_protocol::state"
        );
        assert_eq!(
            rust_module_path("crates/panel-worker/src/lib.rs"),
            "panel_worker"
        );
        assert_eq!(rust_module_path("src/main.rs"), "src");
        assert_eq!(
            rust_module_path("crates/a/src/drivers/mod.rs"),
            "a::drivers"
        );

        assert_eq!(
            contract_item_name("fn can_transition_to(self)").as_deref(),
            Some("can_transition_to")
        );
        assert_eq!(
            contract_item_name("async fn settle(&mut self)").as_deref(),
            Some("settle")
        );
        assert_eq!(
            contract_item_name("const fn limits() -> u8").as_deref(),
            Some("limits")
        );
        assert_eq!(
            contract_item_name("struct TicketSpec {").as_deref(),
            Some("TicketSpec")
        );
        assert_eq!(
            contract_item_name("enum TicketStatus {").as_deref(),
            Some("TicketStatus")
        );
        assert_eq!(
            contract_item_name("const LIMIT: u32 = 3;").as_deref(),
            Some("LIMIT")
        );
        assert_eq!(contract_item_name("fn ()"), None);
        assert_eq!(contract_item_name("let x = 1;"), None);

        assert_eq!(
            contract_signature("pub fn base() -> u32 {").as_deref(),
            Some("pub fn base() -> u32 {")
        );
        assert_eq!(
            contract_signature("pub(crate)   struct Held {").as_deref(),
            Some("pub(crate) struct Held {")
        );
        assert_eq!(
            contract_signature("    pub const A: u32 = 0;").as_deref(),
            Some("pub const A: u32 = 0;")
        );
        assert_eq!(
            contract_signature("pub trait Contract {").as_deref(),
            Some("pub trait Contract {")
        );
        assert_eq!(contract_signature(" let local = 1;"), None);
        assert_eq!(contract_signature("    }"), None);
        assert_eq!(
            contract_item_name(
                &contract_signature("pub async fn settle(&mut self) {").expect("public")
            )
            .as_deref(),
            Some("settle")
        );
    }

    #[test]
    fn a_log_tail_keeps_the_end_where_the_reason_is() {
        let text = (1..=50)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = tail_of(&text, 3, 1024);
        assert_eq!(tail, "line 48\nline 49\nline 50");

        let bytes = tail_of(&"x".repeat(100), 10, 10);
        assert_eq!(bytes.len(), 10);

        assert_eq!(tail_of("", 10, 10), "");
    }

    #[test]
    fn the_acceptance_tag_is_namespaced_under_the_requirement() {
        assert_eq!(acceptance_tag("b1"), "panel/b1/accepted");
    }

    // -- the integration merge lock ---------------------------------------

    #[tokio::test]
    async fn the_integration_merge_lock_serialises_one_requirement_only() {
        let lock = IntegrationMergeLock::new();
        let key = IntegrationMergeLock::key(PROJECT_ID, BRIEF_ID);

        let first = lock.acquire(&key).await;
        assert!(lock.is_held(&key), "the holder is observable");

        let attempted = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        let second = {
            let lock = lock.clone();
            let key = key.clone();
            let attempted = Arc::clone(&attempted);
            let entered = Arc::clone(&entered);
            tokio::spawn(async move {
                attempted.notify_one();
                let _guard = lock.acquire(&key).await;
                entered.notify_one();
            })
        };
        // Wait until the second Phase B is really trying, then prove it is still waiting.
        attempted.notified().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), entered.notified())
                .await
                .is_err(),
            "a second Phase B must not enter while the first holds the lock"
        );

        // A different requirement is a different lock: Phase B is per brief, never global.
        let other_key = IntegrationMergeLock::key(PROJECT_ID, "b2");
        let other = tokio::time::timeout(Duration::from_secs(2), lock.acquire(&other_key))
            .await
            .expect("another brief is not blocked by this one");
        drop(other);

        drop(first);
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("the waiting Phase B enters once the lock is released");
        second.await.expect("the waiting task finishes");
        assert!(!lock.is_held(&key));
    }

    // -- Stage 3 -----------------------------------------------------------

    #[tokio::test]
    async fn start_stage3_opens_the_integration_branch_and_resumes_it() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let sink = Arc::new(RecordingSink::default());
        let loop_ = verify_loop(&repo, ScriptedDriver::new(Arc::new(Diary::default())), sink);

        let start = loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");
        assert_eq!(start.integration_branch, INTEGRATION);
        assert_eq!(start.base_commit_sha, base);
        assert_eq!(start.integration_head_sha, base);
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/panel/b1/integration"]),
            base
        );

        // Stage 3 resumed after a daemon restart must not reset merged work.
        let moved = {
            repo.git(&["commit", "--allow-empty", "--quiet", "-m", "ticket merged"]);
            repo.head_sha()
        };
        repo.git(&[
            "update-ref",
            "refs/heads/panel/b1/integration",
            &moved,
            &base,
        ]);
        let resumed = loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("resume");
        assert_eq!(resumed.integration_head_sha, moved);
        assert_eq!(resumed.base_commit_sha, repo.head_sha());

        // An unknown base commit is refused by the worktree layer, not silently created.
        let unknown = Stage3Request {
            project_id: PROJECT_ID.to_string(),
            brief_id: "b9".to_string(),
            base_commit_sha: "0123456789abcdef".to_string(),
        };
        assert!(matches!(
            loop_.start_stage3(&unknown).await,
            Err(VerifyLoopError::Worktree(
                WorktreeError::UnknownCommit { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn a_ticket_whose_request_is_unusable_never_touches_git() {
        let repo = TempRepo::init();
        let sink = Arc::new(RecordingSink::default());
        let loop_ = verify_loop(&repo, ScriptedDriver::new(Arc::new(Diary::default())), sink);

        let mut spec = ticket("T1", &["src/**"], &["true"]);
        spec.integration_branch = "panel/somewhere-else/integration".to_string();
        let error = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, spec))
            .await
            .expect_err("a ticket on the wrong branch is refused");
        assert!(
            matches!(error, VerifyLoopError::InvalidRequest(_)),
            "{error:?}"
        );

        let mut empty_owner = ticket("T2", &[" "], &["true"]);
        empty_owner.owned_paths = vec![" ".to_string()];
        let error = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, empty_owner))
            .await
            .expect_err("a ticket that owns nothing is refused");
        assert!(
            matches!(error, VerifyLoopError::InvalidRequest(_)),
            "{error:?}"
        );
        assert!(!repo.temp_dir().join("worktrees").exists());
    }

    /// (ticket 26 / #28 territory) `pi` refusing the prompt must end the turn at once. Before the
    /// consumer, the loop waited for an `agent_end` that never comes and spent the whole turn timeout.
    #[tokio::test]
    async fn a_rejected_prompt_fails_the_ticket_turn_immediately() {
        let repo = TempRepo::init();
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::new(Diary::default())).with_steps(
            "T1",
            vec![Step::RejectCommand(
                "Agent is already processing. Specify streamingBehavior.",
            )],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let started = std::time::Instant::now();
        let error = loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T1", &["src/auth/**"], &[AUTH_VERIFY]),
            ))
            .await
            .expect_err("a rejected prompt never produced any work");

        match error {
            VerifyLoopError::AgentCommandRejected {
                ticket_id, error, ..
            } => {
                assert_eq!(ticket_id, "T1");
                assert!(
                    error.contains("streamingBehavior"),
                    "pi's own message is surfaced: {error}"
                );
            }
            other => panic!("expected AgentCommandRejected, got {other:?}"),
        }
        assert!(
            started.elapsed() < loop_.agent_turn_timeout,
            "the rejection must not wait out the turn timeout ({:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn phase_a_rejects_an_out_of_bounds_edit_then_a_failing_command_and_repairs_both() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary))
            // 1. an edit outside owned_paths *and* a failing verification command.
            .with_steps(
                "T1",
                vec![
                    Step::write(vec![
                        (
                            "src/billing/pay.rs",
                            "pub fn pay() -> &'static str { \"paid\" }\n",
                        ),
                        (
                            "src/auth/mod.rs",
                            "pub fn auth() -> &'static str { \"bad\" }\n",
                        ),
                    ]),
                    // 2. the boundary is respected, but the check still fails.
                    Step::delete_and_write(
                        vec!["src/billing/pay.rs"],
                        vec![(
                            "src/auth/mod.rs",
                            "pub fn auth() -> &'static str { \"still-bad\" }\n",
                        )],
                    ),
                    // 3. the check goes green.
                    Step::write(vec![(
                        "src/auth/mod.rs",
                        "pub fn auth() -> &'static str { \"good\" }\n",
                    )]),
                ],
            );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let spec = ticket("T1", &["src/auth/**"], &[AUTH_VERIFY]);
        let verification = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, spec))
            .await
            .expect("the ticket self-heals into Phase B");

        // AC 1: one isolated read-write worktree at the documented path.
        let worktree = ticket_worktree(&repo, "T1");
        assert_eq!(diary.spawn_for("T1").cwd, worktree);
        assert_eq!(
            diary.spawn_for("T1").profile,
            AgentSessionProfile::Stage3Ticket {
                ticket_id: "T1".to_string(),
                owned_paths: vec!["src/auth/**".to_string()],
            }
        );
        // The same ticket travels to the child as `PANEL_TICKET_ID`, which is the identity the L1
        // bridge stamps on an ask and the Hub resolves the blocked ticket through.
        assert_eq!(diary.spawn_for("T1").profile.ticket_id(), Some("T1"));

        // AC 2: two automatic repairs, no human card, and the diagnosis names the real cause.
        assert_eq!(verification.repair_attempts, 2);
        let feedback = diary.feedback_for("T1");
        assert_eq!(feedback.len(), 2, "one steering prompt per repair");
        assert!(
            feedback[0].contains("src/billing/pay.rs") && feedback[0].contains("owned_paths"),
            "the boundary violation must be named: {}",
            feedback[0]
        );
        assert!(
            feedback[1].contains("exited 1"),
            "the failing command must be reported: {}",
            feedback[1]
        );
        assert!(
            feedback[1].contains("<HOME>/worktrees/project-7/b1-T1"),
            "the log tail must be path-normalized: {}",
            feedback[1]
        );
        assert!(
            !feedback[1].contains(repo.temp_dir().to_str().expect("utf-8")),
            "no raw home path may reach the agent: {}",
            feedback[1]
        );

        // The prompt the agent started from states its contract.
        let prompts = diary.prompts_for("T1");
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("src/auth/**"));

        // AC 5: the worktree is gone, the integration branch moved, and no card was raised.
        assert!(!worktree.exists(), "the ticket worktree is removed");
        assert_eq!(verification.worktree_teardown_failure, None);
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/panel/b1/integration"]),
            verification.integration_commit_sha
        );
        assert_ne!(verification.integration_commit_sha, base);
        assert_eq!(
            repo.git(&["show", "panel/b1/integration:src/auth/mod.rs"]),
            "pub fn auth() -> &'static str { \"good\" }"
        );
        assert!(
            !repo
                .git(&["ls-tree", "-r", "--name-only", "panel/b1/integration"])
                .contains("src/billing"),
            "the out-of-bounds file never reached the integration branch"
        );

        let events = sink.events();
        assert!(sink.failed().is_empty(), "no TicketFailed before success");
        assert_eq!(sink.succeeded().len(), 1);
        // The escalated ticket starts where the Hub left it — `Ready`, because only the dispatcher
        // moves a row out of `Pending` — and the Worker is what takes the `Ready -> Running` edge.
        assert_eq!(
            sink.transitions().first().cloned(),
            Some(("T1".to_string(), TicketStatus::Ready, TicketStatus::Running)),
            "a dispatched ticket is Running before its agent works"
        );
        assert_eq!(
            sink.transitions(),
            vec![
                ("T1".to_string(), TicketStatus::Ready, TicketStatus::Running),
                (
                    "T1".to_string(),
                    TicketStatus::Running,
                    TicketStatus::VerifyingTicket
                ),
                (
                    "T1".to_string(),
                    TicketStatus::VerifyingTicket,
                    TicketStatus::Running
                ),
                (
                    "T1".to_string(),
                    TicketStatus::Running,
                    TicketStatus::VerifyingTicket
                ),
                (
                    "T1".to_string(),
                    TicketStatus::VerifyingTicket,
                    TicketStatus::Running
                ),
                (
                    "T1".to_string(),
                    TicketStatus::Running,
                    TicketStatus::VerifyingTicket
                ),
                (
                    "T1".to_string(),
                    TicketStatus::VerifyingTicket,
                    TicketStatus::MergingIntegration
                ),
                (
                    "T1".to_string(),
                    TicketStatus::MergingIntegration,
                    TicketStatus::Succeeded
                ),
            ]
        );
        // Only the two repair edges carry a count, and each carries the repair it just spent: the
        // Hub writes it into `tickets.retry_count` (ADR-0008 §2), so a repair-free report must not
        // claim one and reset a count the Hub already recorded.
        assert_eq!(
            sink.repairs(),
            vec![None, None, Some(1), None, Some(2), None, None, None],
            "one count per repair edge, in the order the loop spent them"
        );
        assert!(matches!(
            events.last(),
            Some(WorkerEvent::TicketStatusChanged(_))
        ));
        assert_eq!(verification.phase_a.phase, VerifyPhase::PhaseA);
        assert_eq!(verification.phase_b.phase, VerifyPhase::PhaseB);
        assert!(verification.phase_a.passed && verification.phase_b.passed);
        assert_eq!(diary.aborts(), 1, "the session is stopped once");
    }

    #[tokio::test]
    async fn concurrent_tickets_serialise_phase_b_and_self_heal_a_real_merge_conflict() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        // Both tickets append a marker at the same anchor in one file, so whichever lands second
        // meets a real Git conflict; both agents repair it by committing the union.
        let union = "pub const A: u32 = 0;\n// T1\n// T2\n";
        let driver = ScriptedDriver::new(Arc::clone(&diary))
            .with_steps(
                "T1",
                vec![
                    Step::write(vec![("src/shared.rs", "pub const A: u32 = 0;\n// T1\n")]),
                    Step::MergeResolution {
                        branch: INTEGRATION,
                        write: vec![("src/shared.rs", union)],
                        delete: Vec::new(),
                    },
                ],
            )
            .with_steps(
                "T2",
                vec![
                    Step::write(vec![("src/shared.rs", "pub const A: u32 = 0;\n// T2\n")]),
                    Step::MergeResolution {
                        branch: INTEGRATION,
                        write: vec![("src/shared.rs", union)],
                        delete: Vec::new(),
                    },
                ],
            );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let t1 = ticket("T1", &["src/shared.rs"], &["grep -q '// T1' src/shared.rs"]);
        let t2 = ticket("T2", &["src/shared.rs"], &["grep -q '// T2' src/shared.rs"]);
        let (first, second) = tokio::join!(
            loop_.run_ticket(TicketRunRequest::new(PROJECT_ID, t1)),
            loop_.run_ticket(TicketRunRequest::new(PROJECT_ID, t2)),
        );
        let first = first.expect("T1 lands");
        let second = second.expect("T2 lands after self-healing");

        // AC 4: the lock serialised the two Phase B passes and exactly one of them met the conflict.
        let conflicts: Vec<(String, String)> = diary
            .feedback
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, message)| message.contains("could not merge"))
            .cloned()
            .collect();
        assert_eq!(
            conflicts.len(),
            1,
            "exactly one Phase B must conflict, got {conflicts:?}"
        );
        assert!(
            conflicts[0].1.contains("src/shared.rs"),
            "the conflict diagnosis names the file: {}",
            conflicts[0].1
        );
        assert!(
            conflicts[0].1.contains(INTEGRATION),
            "the conflict diagnosis names the integration branch: {}",
            conflicts[0].1
        );
        assert_eq!(
            diary.merges.load(Ordering::SeqCst),
            1,
            "one real merge was replayed"
        );

        // AC 4: both tickets are in the integration branch, in a linear history.
        let head = repo.git(&["rev-parse", "refs/heads/panel/b1/integration"]);
        assert_ne!(head, base, "the integration branch advanced");
        assert!(
            head == first.integration_commit_sha || head == second.integration_commit_sha,
            "the integration head is the later ticket's commit: {head}"
        );
        assert_eq!(
            repo.git(&["show", "panel/b1/integration:src/shared.rs"]),
            union.trim_end()
        );
        for ticket_sha in [
            &first.integration_commit_sha,
            &second.integration_commit_sha,
        ] {
            let ancestor = git_command(
                repo.root(),
                &["merge-base", "--is-ancestor", ticket_sha, &head],
            );
            assert!(
                ancestor.status.success(),
                "{ticket_sha} must be an ancestor of the integration head {head}"
            );
        }

        // AC 5: both worktrees removed, both successes reported.
        assert!(!ticket_worktree(&repo, "T1").exists());
        assert!(!ticket_worktree(&repo, "T2").exists());
        let mut succeeded: Vec<String> = sink
            .succeeded()
            .into_iter()
            .map(|event| event.ticket_id)
            .collect();
        succeeded.sort();
        assert_eq!(succeeded, vec!["T1".to_string(), "T2".to_string()]);
        assert!(sink.failed().is_empty());
    }

    #[tokio::test]
    async fn phase_b_feeds_a_post_merge_regression_back_to_the_agent() {
        let repo = TempRepo::init();
        // Each module listed in `src/registry.txt` must appear in `docs/README.md`.
        repo.write("src/registry.txt", "alpha\n");
        repo.write("docs/README.md", "alpha\n");
        repo.write(
            "tests/in_sync.sh",
            "missing=0\nwhile read -r module; do\n  [ -n \"$module\" ] || continue\n  \
             grep -q \"$module\" docs/README.md || missing=1\ndone < src/registry.txt\nexit $missing\n",
        );
        repo.commit_all("add the registry invariant");
        let base = repo.head_sha();

        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T2",
            vec![
                // Committed, but not reported: the test lands a neighbour first.
                Step::write_at_gate(vec![(
                    "docs/README.md",
                    "alpha\n\n## Usage\nalpha is the baseline module.\n",
                )]),
                // The repair: document the module the neighbour added.
                Step::write(vec![(
                    "docs/README.md",
                    "alpha\n\n## Usage\nalpha is the baseline module.\n\n## Modules\nalpha\nbeta\n",
                )]),
            ],
        );
        let loop_ = Arc::new(verify_loop(&repo, driver, Arc::clone(&sink)));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let spec = ticket("T2", &["docs/README.md"], &["sh tests/in_sync.sh"]);
        let running = {
            let loop_ = Arc::clone(&loop_);
            tokio::spawn(async move {
                loop_
                    .run_ticket(TicketRunRequest::new(PROJECT_ID, spec))
                    .await
            })
        };

        // The neighbour T1 lands while T2's agent is still mid-turn.
        diary.at_gate.notified().await;
        {
            let scratch = repo.temp_dir().join("neighbour");
            repo.git(&[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "neighbour",
                scratch.to_str().expect("utf-8"),
                INTEGRATION,
            ]);
            std::fs::create_dir_all(scratch.join("src")).expect("scratch src");
            std::fs::write(scratch.join("src/registry.txt"), "alpha\nbeta\n").expect("registry");
            git_command(&scratch, &["add", "-A"]);
            let commit = git_command(&scratch, &["commit", "--quiet", "-m", "T1 adds beta"]);
            assert!(commit.status.success(), "neighbour commit: {commit:?}");
            let landed = git_command(&scratch, &["rev-parse", "HEAD"]);
            let landed = String::from_utf8_lossy(&landed.stdout).trim().to_string();
            repo.git(&[
                "update-ref",
                "refs/heads/panel/b1/integration",
                &landed,
                &base,
            ]);
            repo.git(&[
                "worktree",
                "remove",
                "--force",
                scratch.to_str().expect("utf-8"),
            ]);
        }
        diary.open_gate.notify_one();

        let verification = running
            .await
            .expect("the run task finished")
            .expect("T2 lands");

        // Phase A passed on T2's own work, Phase B's merge was clean, and the ticket's own check
        // caught the drift the merged work introduced — so the loop repaired it rather than a human.
        assert_eq!(verification.repair_attempts, 1);
        let feedback = diary.feedback_for("T2");
        assert_eq!(feedback.len(), 1);
        assert!(
            feedback[0].contains("Phase B") && feedback[0].contains("regressed"),
            "the regression must be named as a Phase B failure: {}",
            feedback[0]
        );
        assert!(
            feedback[0].contains("sh tests/in_sync.sh") && feedback[0].contains("exited 1"),
            "the failing command must be reported: {}",
            feedback[0]
        );
        assert_eq!(
            repo.git(&["show", "panel/b1/integration:src/registry.txt"])
                .trim_end(),
            "alpha\nbeta",
            "the neighbour's work survived"
        );
        assert!(
            repo.git(&["show", "panel/b1/integration:docs/README.md"])
                .contains("beta"),
            "the repair landed on the integration branch"
        );
        assert!(!ticket_worktree(&repo, "T2").exists());
        assert!(sink.failed().is_empty());
        assert_eq!(sink.succeeded().len(), 1);
    }

    #[tokio::test]
    async fn an_exhausted_retry_budget_escalates_through_ticket_failed() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![(
                "src/shared.rs",
                "pub const A: u32 = 1;\n",
            )])],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        // A command that can never pass, and a budget of one repair.
        let mut spec = ticket("T1", &["src/shared.rs"], &["sh -c 'exit 9'"]);
        spec.max_verify_retries = 1;
        let error = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, spec))
            .await
            .expect_err("the budget runs out");
        match &error {
            VerifyLoopError::RetryBudgetExhausted {
                ticket_id,
                attempts,
                reason,
            } => {
                assert_eq!(ticket_id, "T1");
                assert_eq!(*attempts, 1);
                assert!(reason.contains("exited 9"), "{reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        assert_eq!(
            diary.feedback_for("T1").len(),
            1,
            "one repair prompt was spent"
        );
        assert!(sink.succeeded().is_empty());
        let failed = sink.failed();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].ticket_id, "T1");
        assert!(
            failed[0].reason.contains("exited 9"),
            "the card reason carries the diagnosis: {}",
            failed[0].reason
        );
        assert_eq!(
            sink.transitions().last().cloned(),
            Some((
                "T1".to_string(),
                TicketStatus::VerifyingTicket,
                TicketStatus::Failed
            ))
        );
        assert!(
            ticket_worktree(&repo, "T1").exists(),
            "a failed ticket's worktree is kept so its work can be inspected"
        );
        assert_eq!(diary.aborts(), 1);
    }

    /// A re-delivered `DispatchTicket` for a ticket that already landed is answered from the ledger
    /// instead of being implemented a second time (the Hub's unlock path enqueues before its
    /// compare-and-set, so a duplicate directive is possible by design).
    #[tokio::test]
    async fn a_redispatched_ticket_is_reported_from_the_ledger_not_reimplemented() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![("README.md", "baseline\nusage\n")])],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");
        let first = loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T1", &["README.md"], &["grep -q usage README.md"]),
            ))
            .await
            .expect("T1 lands");
        let spawns_after_first = diary.spawns.lock().unwrap().len();

        let again = loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T1", &["README.md"], &["grep -q usage README.md"]),
            ))
            .await
            .expect("the duplicate directive is answered from the ledger");

        assert_eq!(again, first);
        assert_eq!(
            diary.spawns.lock().unwrap().len(),
            spawns_after_first,
            "no second agent session is spawned for a ticket that already landed"
        );
        assert_eq!(
            sink.succeeded().len(),
            2,
            "the duplicate re-reports TicketSucceeded, which the Hub's CAS absorbs"
        );
    }

    /// The resume half of the same directive: a ticket whose **previous session ended** (it failed,
    /// or its escalation outlived its run) runs again from a fresh session, on the ticket branch the
    /// old session left behind, and reports the whole lifecycle a Hub that resumed the row can
    /// follow (`Ready → Running → VerifyingTicket → MergingIntegration → Succeeded`).
    ///
    /// The Hub sends this `DispatchTicket` when it answers an escalation, because it cannot know
    /// whether the session that asked is still there (`panel_hub::web_api::TicketScheduler::
    /// dispatch_resumes`); this test is the Worker's half of that contract.
    #[tokio::test]
    async fn a_ticket_whose_previous_session_ended_runs_again_from_a_fresh_session() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![
                // 1. The abandoned session left the work half done: it wrote, then could not make
                //    the check pass within its budget.
                Step::write(vec![(
                    "src/auth/mod.rs",
                    "pub fn auth() -> &'static str { \"bad\" }\n",
                )]),
                Step::Idle,
                // 2. The re-dispatched session finishes what it started.
                Step::write(vec![(
                    "src/auth/mod.rs",
                    "pub fn auth() -> &'static str { \"good\" }\n",
                )]),
            ],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let mut spec = ticket("T1", &["src/auth/**"], &[AUTH_VERIFY]);
        spec.max_verify_retries = 1;
        let _ = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, spec.clone()))
            .await
            .expect_err("the first session runs out of budget");
        let worktree = ticket_worktree(&repo, "T1");
        assert!(worktree.exists(), "the failed session's worktree is kept");

        // The resume: a fresh session, the same ticket branch, and the whole lifecycle on the wire.
        let resumed = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, spec))
            .await
            .expect("the resumed session lands the ticket");

        assert_eq!(
            diary.spawns.lock().unwrap().len(),
            2,
            "the resume is a second managed session for the same ticket"
        );
        let reported: Vec<(TicketStatus, TicketStatus)> = sink
            .transitions()
            .into_iter()
            .filter(|(ticket_id, _, _)| ticket_id == "T1")
            .map(|(_, from, to)| (from, to))
            .collect();
        let resumed_report = &reported[reported.len() - 4..];
        assert_eq!(
            resumed_report,
            [
                (TicketStatus::Ready, TicketStatus::Running),
                (TicketStatus::Running, TicketStatus::VerifyingTicket),
                (
                    TicketStatus::VerifyingTicket,
                    TicketStatus::MergingIntegration
                ),
                (TicketStatus::MergingIntegration, TicketStatus::Succeeded),
            ],
            "the resumed session reports the lifecycle a resumed Hub row can follow: {reported:?}"
        );
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/panel/b1/integration"]),
            resumed.integration_commit_sha,
            "the resumed ticket landed on the requirement's integration branch"
        );
        assert_eq!(
            repo.git(&["show", "panel/b1/integration:src/auth/mod.rs"]),
            "pub fn auth() -> &'static str { \"good\" }"
        );
        assert!(
            !worktree.exists(),
            "the resumed session tears its worktree down"
        );
        assert_eq!(sink.succeeded().len(), 1);
    }

    /// A resumed ticket starts from the Commander's answer, not from the plain prompt: the Hub
    /// re-dispatches an escalation it answered after the asking session ended and carries the answer
    /// on the directive (`panel_hub::web_api::TicketScheduler::dispatch_resumes`), so the fresh
    /// session must see the decision instead of re-asking it into a second card (`docs/adr/0006-…`).
    #[tokio::test]
    async fn a_resumed_ticket_starts_from_the_commanders_answer() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![("README.md", "baseline\nusage\n")])],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let spec = ticket("T1", &["README.md"], &["grep -q usage README.md"]);
        let answer = escalation_answer();
        let _ = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, spec.clone()).with_resume(answer.clone()))
            .await
            .expect("the resumed ticket lands");

        let prompt = diary
            .prompts_for("T1")
            .into_iter()
            .next()
            .expect("the resumed session was prompted");
        assert!(
            prompt.ends_with(&stage3_prompt(&spec)),
            "the ticket contract is unchanged: the resume leads into it, never replaces it"
        );
        assert!(
            prompt.contains("already answered"),
            "the prompt says the decision is taken, not pending: {prompt}"
        );
        assert!(
            prompt.contains(AGENT_OPTION_REUSE),
            "the chosen option reaches the agent: {prompt}"
        );
        assert!(
            prompt.contains("reuse the existing glob helper"),
            "the Commander's note reaches the agent: {prompt}"
        );
        assert!(
            prompt.contains("answer the question again"),
            "the one instruction the replay exists for: the agent must not re-ask: {prompt}"
        );
    }

    /// The other half of the same contract: an ordinary first dispatch is prompted with the plain
    /// ticket contract and no decision, because there is none yet.
    #[tokio::test]
    async fn a_first_dispatch_is_prompted_with_no_decision() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![("README.md", "baseline\nusage\n")])],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let spec = ticket("T1", &["README.md"], &["grep -q usage README.md"]);
        let _ = loop_
            .run_ticket(TicketRunRequest::new(PROJECT_ID, spec.clone()))
            .await
            .expect("T1 lands");

        assert_eq!(
            diary.prompts_for("T1"),
            vec![stage3_prompt(&spec)],
            "a first dispatch is prompted exactly as before the resume payload existed"
        );
    }

    /// A verify command that exceeds its timeout must be killed *as a tree*: `cargo test` (or the
    /// shell in this test) leaves descendants behind, and they would otherwise keep writing into the
    /// ticket worktree the agent is about to repair — making "timed out and was killed" a lie in the
    /// report the agent and the Commander read.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_timed_out_verify_command_kills_its_whole_process_group() {
        let repo = TempRepo::init();
        let pid_file = repo.temp_dir().join("descendant.pid");
        let loop_ = VerifyLoop::new(
            manager(&repo),
            Arc::new(ScriptedDriver::new(Arc::new(Diary::default()))),
            Arc::new(RecordingSink::default()),
            sanitizer(&repo),
            AgentSpawnDefaults {
                ipc_url: "http://127.0.0.1:43117".to_string(),
                ipc_token: "ipc-token".to_string(),
                pi_binary_path: PathBuf::from(TEST_AGENT_BINARY),
            },
        )
        .with_verify_cmd_timeout(Duration::from_millis(400));

        let commands = vec![format!(
            "sleep 120 & echo $! > {} ; wait",
            pid_file.display()
        )];
        let report = loop_
            .run_verify_cmds(repo.root(), None, &commands, VerifyPhase::PhaseA)
            .await;

        assert_eq!(report.results[0].exit_code, TIMEOUT_EXIT_CODE, "{report:?}");
        assert!(
            report.results[0].log_tail.contains("process group"),
            "the report says what was killed: {report:?}"
        );

        let descendant: u32 = std::fs::read_to_string(&pid_file)
            .expect("the descendant reported its pid")
            .trim()
            .parse()
            .expect("pid");
        assert!(
            panel_process::wait_until_process_dead(descendant, Duration::from_secs(5)),
            "the timed-out command's descendant {descendant} survived the group kill"
        );
        assert!(
            !panel_process::is_process_alive(descendant),
            "panel_process::is_process_alive must report the killed descendant as dead"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_run_verify_cmds_kills_its_whole_process_group() {
        let repo = TempRepo::init();
        let pid_file = repo.temp_dir().join("cancelled-descendant.pid");
        let loop_ = Arc::new(
            VerifyLoop::new(
                manager(&repo),
                Arc::new(ScriptedDriver::new(Arc::new(Diary::default()))),
                Arc::new(RecordingSink::default()),
                sanitizer(&repo),
                AgentSpawnDefaults {
                    ipc_url: "http://127.0.0.1:43117".to_string(),
                    ipc_token: "ipc-token".to_string(),
                    pi_binary_path: PathBuf::from(TEST_AGENT_BINARY),
                },
            )
            .with_verify_cmd_timeout(Duration::from_secs(60)),
        );

        let commands = vec![format!(
            "sleep 120 & echo $! > {} ; wait",
            pid_file.display()
        )];
        let task = tokio::spawn({
            let loop_ = Arc::clone(&loop_);
            let root = repo.root().to_path_buf();
            async move {
                loop_
                    .run_verify_cmds(&root, None, &commands, VerifyPhase::PhaseA)
                    .await
            }
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let descendant: u32 = loop {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "descendant pid file was never written"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        task.abort();
        let _ = task.await;

        assert!(
            panel_process::wait_until_process_dead(descendant, Duration::from_secs(5)),
            "aborting run_verify_cmds must kill its whole process group"
        );
        assert!(!panel_process::is_process_alive(descendant));
    }

    // -- Stage 4 across a restart ------------------------------------------

    /// The landed-ticket ledger is what makes Stage 4 survivable: a fresh `VerifyLoop` (as a
    /// restarted daemon builds) has an empty progress map but still finds the tickets the previous
    /// process landed, instead of answering `TicketsIncomplete` forever.
    #[tokio::test]
    async fn stage4_accepts_after_a_restart_from_the_persisted_ticket_ledger() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u64 {\n    1\n}\n\npub fn extra() -> u32 {\n    2\n}\n",
            )])],
        );
        let first = verify_loop(&repo, driver, Arc::clone(&sink));
        first
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");
        first
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket(
                    "T1",
                    &["crates/demo/**"],
                    &["grep -q 'pub fn extra' crates/demo/src/lib.rs"],
                ),
            ))
            .await
            .expect("T1 lands");

        // The ledger record is durable and names the landed commit.
        let branch_head = repo.git(&["rev-parse", &format!("refs/heads/{INTEGRATION}")]);
        let persisted = first.persisted_tickets(PROJECT_ID, BRIEF_ID);
        assert_eq!(persisted.len(), 1, "{persisted:?}");
        assert_eq!(persisted[0].ticket_id, "T1");
        assert_eq!(persisted[0].integration_commit_sha, branch_head);
        assert!(first.ticket_ledger_dir(PROJECT_ID, BRIEF_ID).exists());

        // A restart: same worktrees, same repository, a brand-new loop with no in-memory progress.
        let restarted = verify_loop(
            &repo,
            ScriptedDriver::new(Arc::clone(&diary)),
            Arc::new(RecordingSink::default()),
        );
        assert!(
            restarted
                .completed_ticket_reports(&Stage4Request {
                    project_id: PROJECT_ID.to_string(),
                    brief_id: BRIEF_ID.to_string(),
                    target_branch: "main".to_string(),
                    global_acceptance_cmds: vec![],
                    expected_ticket_ids: vec!["T1".to_string()],
                })
                .is_ok(),
            "the restarted loop reconstructs T1's evidence from the ledger"
        );

        let acceptance = restarted
            .stage4_accept(Stage4Request {
                project_id: PROJECT_ID.to_string(),
                brief_id: BRIEF_ID.to_string(),
                target_branch: "main".to_string(),
                global_acceptance_cmds: vec![
                    "grep -q 'pub fn extra' crates/demo/src/lib.rs".to_string()
                ],
                expected_ticket_ids: vec!["T1".to_string()],
            })
            .await
            .expect("the restarted daemon still accepts the requirement");
        assert_eq!(
            acceptance.bundle.ticket_reports.len(),
            2,
            "Phase A and Phase B"
        );
        assert!(acceptance
            .bundle
            .ticket_reports
            .iter()
            .all(|report| report.passed));

        // A ticket the restarted process never landed is still refused.
        assert!(matches!(
            restarted
                .stage4_accept(Stage4Request {
                    project_id: PROJECT_ID.to_string(),
                    brief_id: BRIEF_ID.to_string(),
                    target_branch: "main".to_string(),
                    global_acceptance_cmds: vec![],
                    expected_ticket_ids: vec!["T1".to_string(), "T2".to_string()],
                })
                .await,
            Err(VerifyLoopError::TicketsIncomplete { missing, .. }) if missing == vec!["T2".to_string()]
        ));
    }

    // -- the Stage 4 trigger -----------------------------------------------

    /// The expectation ledger is what makes "is this requirement complete?" answerable by a process
    /// that landed none of the tickets: it is written at dispatch time, and read back by a new loop.
    #[tokio::test]
    async fn the_expected_ticket_ledger_survives_a_restart() {
        let repo = TempRepo::init();
        let first = verify_loop(
            &repo,
            ScriptedDriver::new(Arc::new(Diary::default())),
            Arc::new(RecordingSink::default()),
        );
        assert!(
            first.expected_ticket_ids(PROJECT_ID, BRIEF_ID).is_empty(),
            "a requirement nobody dispatched expects nothing"
        );

        first
            .record_expected_ticket(PROJECT_ID, BRIEF_ID, "T2")
            .expect("T2 is expected");
        first
            .record_expected_ticket(PROJECT_ID, BRIEF_ID, "T1")
            .expect("T1 is expected");
        // Idempotent: a re-delivered directive must not duplicate the expectation.
        first
            .record_expected_ticket(PROJECT_ID, BRIEF_ID, "T1")
            .expect("T1 is expected twice");

        let restarted = verify_loop(
            &repo,
            ScriptedDriver::new(Arc::new(Diary::default())),
            Arc::new(RecordingSink::default()),
        );
        assert_eq!(
            restarted.expected_ticket_ids(PROJECT_ID, BRIEF_ID),
            vec!["T1".to_string(), "T2".to_string()],
            "the expectation is on disk, in ticket-id order"
        );
        assert_eq!(
            restarted.briefs_with_expectations(PROJECT_ID),
            vec![BRIEF_ID.to_string()],
            "the startup reconcile finds the requirement to re-offer"
        );

        restarted
            .clear_expected_tickets(PROJECT_ID, BRIEF_ID)
            .expect("cleared");
        assert!(restarted
            .expected_ticket_ids(PROJECT_ID, BRIEF_ID)
            .is_empty());
        assert!(restarted.briefs_with_expectations(PROJECT_ID).is_empty());
    }

    /// The trigger itself: no `HubCommand` asks for a bundle, so `accept_when_complete` is what
    /// makes Stage 4 reachable. It refuses while a ticket is still owed and produces the bundle —
    /// with the `AcceptanceBundleReady` event the Hub is waiting for — once the last one lands.
    #[tokio::test]
    async fn accept_when_complete_waits_for_every_expected_ticket_then_bundles() {
        let repo = TempRepo::init();
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::new(Diary::default())).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u64 {\n    1\n}\n\npub fn extra() -> u32 {\n    2\n}\n",
            )])],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        // Nothing was dispatched, so nothing is expected and nothing is offered.
        assert!(loop_
            .accept_when_complete(PROJECT_ID, BRIEF_ID, "main", &[])
            .await
            .expect("no expectation is not a failure")
            .is_none());

        loop_
            .record_expected_ticket(PROJECT_ID, BRIEF_ID, "T1")
            .expect("T1 is expected");
        loop_
            .record_expected_ticket(PROJECT_ID, BRIEF_ID, "T2")
            .expect("T2 is expected");

        // T1 lands: the requirement still owes T2, so no bundle is offered.
        loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket(
                    "T1",
                    &["crates/demo/**"],
                    &["grep -q 'pub fn extra' crates/demo/src/lib.rs"],
                ),
            ))
            .await
            .expect("T1 lands");
        assert!(
            loop_
                .accept_when_complete(PROJECT_ID, BRIEF_ID, "main", &[])
                .await
                .expect("an incomplete requirement is not an error")
                .is_none(),
            "T2 has not landed, so the brief cannot be signed off"
        );
        assert!(
            sink.events()
                .iter()
                .all(|event| !matches!(event, WorkerEvent::AcceptanceBundleReady(_))),
            "no bundle is queued before the last ticket lands"
        );

        // A restart lands T2 — the process that finally completes the brief never saw T1.
        let restarted = verify_loop(
            &repo,
            ScriptedDriver::new(Arc::new(Diary::default())).with_steps(
                "T2",
                vec![Step::write(vec![("README.md", "baseline\nusage\n")])],
            ),
            Arc::clone(&sink),
        );
        restarted
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("resume");
        restarted
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T2", &["README.md"], &["grep -q usage README.md"]),
            ))
            .await
            .expect("T2 lands");

        let acceptance = restarted
            .accept_when_complete(
                PROJECT_ID,
                BRIEF_ID,
                "main",
                &["grep -q 'pub fn extra' crates/demo/src/lib.rs".to_string()],
            )
            .await
            .expect("the last landing completes the requirement")
            .expect("a bundle is offered");
        assert_eq!(acceptance.bundle.brief_id, BRIEF_ID);
        assert_eq!(
            acceptance.bundle.ticket_reports.len(),
            4,
            "T1 and T2, each with Phase A and Phase B"
        );
        assert!(acceptance
            .bundle
            .ticket_reports
            .iter()
            .all(|report| report.passed));
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, WorkerEvent::AcceptanceBundleReady(_))),
            "the bundle is queued for the Hub: {:?}",
            sink.events()
        );

        // Offering it again is not: the offer is now durable, so the same requirement is not
        // re-bundled — that is what stops a reboot from re-running `global_acceptance_cmds` and
        // delivering a second bundle the Hub would only have to absorb.
        assert!(restarted
            .accept_when_complete(PROJECT_ID, BRIEF_ID, "main", &[])
            .await
            .expect("a re-offer is not a failure")
            .is_none());
    }

    /// P1: a daemon reboot must not re-bundle a completed requirement. The offer marker is the only
    /// thing that can carry that across a process boundary — the in-memory map and the outbound queue
    /// both start again — and it must be cleared by a deliberate re-run, which re-plans the tickets.
    #[tokio::test]
    async fn a_restarted_daemon_does_not_re_offer_an_accepted_requirement() {
        let repo = TempRepo::init();
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::new(Diary::default())).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u64 {\n    1\n}\n\npub fn extra() -> u32 {\n    2\n}\n",
            )])],
        );
        let first = verify_loop(&repo, driver, Arc::clone(&sink));
        first
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");
        first
            .record_expected_ticket(PROJECT_ID, BRIEF_ID, "T1")
            .expect("T1 is expected");
        first
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket(
                    "T1",
                    &["crates/demo/**"],
                    &["grep -q 'pub fn extra' crates/demo/src/lib.rs"],
                ),
            ))
            .await
            .expect("T1 lands");

        let acceptance = first
            .accept_when_complete(
                PROJECT_ID,
                BRIEF_ID,
                "main",
                &["grep -q 'pub fn extra' crates/demo/src/lib.rs".to_string()],
            )
            .await
            .expect("the requirement is complete")
            .expect("a bundle is offered");
        assert!(
            first.stage4_offered(PROJECT_ID, BRIEF_ID),
            "the offer is recorded durably"
        );
        let offered_path = first.stage4_offer_path(PROJECT_ID, BRIEF_ID);
        assert_eq!(
            std::fs::read_to_string(&offered_path).expect("the marker is readable"),
            acceptance.bundle.head_commit_sha,
            "the marker names the head that was offered"
        );
        assert!(
            first
                .expected_ticket_ids(PROJECT_ID, BRIEF_ID)
                .contains(&"T1".to_string()),
            "the marker never lands inside `expected/`: those file names are ticket ids"
        );

        // A reboot: same worktrees, same ledgers, a brand-new process with an empty queue.
        let rebooted_sink = Arc::new(RecordingSink::default());
        let rebooted = verify_loop(
            &repo,
            ScriptedDriver::new(Arc::new(Diary::default())),
            Arc::clone(&rebooted_sink),
        );
        assert!(
            rebooted
                .accept_when_complete(
                    PROJECT_ID,
                    BRIEF_ID,
                    "main",
                    // The commands would fail if they ran: a re-offer that still built a bundle
                    // could not hide behind them.
                    &["false".to_string()],
                )
                .await
                .expect("a completed requirement is not a failure")
                .is_none(),
            "the rebooted daemon does not rebuild the bundle"
        );
        assert!(
            rebooted_sink
                .events()
                .iter()
                .all(|event| !matches!(event, WorkerEvent::AcceptanceBundleReady(_))),
            "and queues no second offer: {:?}",
            rebooted_sink.events()
        );

        // A deliberate fresh Stage 3 run re-plans the tickets, so the marker goes with the ledger.
        rebooted
            .restart_stage3(&stage3_request(&repo))
            .await
            .expect("restart");
        assert!(
            !rebooted.stage4_offered(PROJECT_ID, BRIEF_ID),
            "a fresh run may offer its own sign-off"
        );
    }

    /// AC 1 says Stage 3 "creates **or resets**" the integration branch: a deliberate re-run starts
    /// from the current base instead of stacking the abandoned run's commits, and the ledger is
    /// cleared with it so Stage 4 cannot accept work the branch no longer contains.
    #[tokio::test]
    async fn restarting_stage3_resets_the_branch_and_clears_the_landed_ledger() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![("README.md", "baseline\nusage\n")])],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");
        loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T1", &["README.md"], &["grep -q usage README.md"]),
            ))
            .await
            .expect("T1 lands");
        let landed_head = repo.git(&["rev-parse", &format!("refs/heads/{INTEGRATION}")]);
        assert_ne!(landed_head, base);
        assert_eq!(loop_.persisted_tickets(PROJECT_ID, BRIEF_ID).len(), 1);

        let started = loop_
            .restart_stage3(&stage3_request(&repo))
            .await
            .expect("the fresh run starts");

        assert_eq!(started.integration_head_sha, base);
        assert_eq!(
            repo.git(&["rev-parse", &format!("refs/heads/{INTEGRATION}")]),
            base,
            "the abandoned run's commits are no longer on the integration branch"
        );
        assert!(
            loop_.persisted_tickets(PROJECT_ID, BRIEF_ID).is_empty(),
            "the ledger is cleared with the branch, so Stage 4 cannot accept stale tickets"
        );
        assert!(matches!(
            loop_
                .stage4_accept(Stage4Request {
                    project_id: PROJECT_ID.to_string(),
                    brief_id: BRIEF_ID.to_string(),
                    target_branch: "main".to_string(),
                    global_acceptance_cmds: vec![],
                    expected_ticket_ids: vec!["T1".to_string()],
                })
                .await,
            Err(VerifyLoopError::TicketsIncomplete { .. })
        ));
    }

    // -- Stage 4 -----------------------------------------------------------

    #[tokio::test]
    async fn stage4_bundles_sanitized_evidence_and_finalize_lands_the_branch() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary))
            .with_steps(
                "T1",
                vec![Step::write(vec![(
                    "crates/demo/src/lib.rs",
                    "pub fn base() -> u64 {\n    1\n}\n\npub fn extra() -> u32 {\n    2\n}\n",
                )])],
            )
            .with_steps(
                "T2",
                vec![Step::write(vec![("README.md", "baseline\nusage\n")])],
            );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket(
                    "T1",
                    &["crates/demo/**"],
                    &["grep -q 'pub fn extra' crates/demo/src/lib.rs"],
                ),
            ))
            .await
            .expect("T1 lands");
        loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T2", &["README.md"], &["grep -q usage README.md"]),
            ))
            .await
            .expect("T2 lands");

        let request = Stage4Request {
            project_id: PROJECT_ID.to_string(),
            brief_id: BRIEF_ID.to_string(),
            target_branch: "main".to_string(),
            global_acceptance_cmds: vec![
                "grep -q 'pub fn extra' crates/demo/src/lib.rs".to_string(),
                "grep -q usage README.md".to_string(),
            ],
            expected_ticket_ids: vec!["T1".to_string(), "T2".to_string()],
        };

        // A brief with a ticket that has not landed cannot be signed off.
        let mut incomplete = request.clone();
        incomplete.expected_ticket_ids.push("T3".to_string());
        assert!(matches!(
            loop_.stage4_accept(incomplete).await,
            Err(VerifyLoopError::TicketsIncomplete { .. })
        ));

        let acceptance = loop_.stage4_accept(request).await.expect("bundle");
        let bundle = &acceptance.bundle;
        let head = repo.git(&["rev-parse", "refs/heads/panel/b1/integration"]);
        assert_eq!(bundle.head_commit_sha, head);
        assert_eq!(bundle.integration_branch, INTEGRATION);
        assert_eq!(bundle.project_id, PROJECT_ID);
        assert_eq!(bundle.brief_id, BRIEF_ID);

        // AC 6: file counts, contract signature diffs, and the verification evidence chain.
        let paths: Vec<&str> = bundle
            .file_diffs
            .iter()
            .map(|diff| diff.path.as_str())
            .collect();
        assert!(
            paths.contains(&"<REPO_ROOT>/crates/demo/src/lib.rs"),
            "{paths:?}"
        );
        assert!(paths.contains(&"<REPO_ROOT>/README.md"), "{paths:?}");
        let demo = bundle
            .file_diffs
            .iter()
            .find(|diff| diff.path.ends_with("crates/demo/src/lib.rs"))
            .expect("the demo file changed");
        assert!(demo.additions > 0 && demo.deletions > 0, "{demo:?}");

        let added = bundle
            .contract_diffs
            .iter()
            .find(|diff| diff.item_path == "demo::extra")
            .expect("the new public function is a contract diff");
        assert_eq!(added.change, ContractChange::Added);
        assert_eq!(
            added.after_signature.as_deref(),
            Some("pub fn extra() -> u32 {")
        );
        assert_eq!(added.path, "<REPO_ROOT>/crates/demo/src/lib.rs");
        let changed = bundle
            .contract_diffs
            .iter()
            .find(|diff| diff.item_path == "demo::base")
            .expect("the signature change is a contract diff");
        assert_eq!(changed.change, ContractChange::SignatureChanged);
        assert!(changed
            .before_signature
            .as_deref()
            .is_some_and(|sig| sig.contains("-> u32")));
        assert!(changed
            .after_signature
            .as_deref()
            .is_some_and(|sig| sig.contains("-> u64")));

        assert_eq!(
            bundle.ticket_reports.len(),
            4,
            "Phase A + Phase B per ticket"
        );
        assert_eq!(
            bundle
                .ticket_reports
                .iter()
                .map(|report| (report.ticket_id.clone(), report.phase))
                .collect::<Vec<_>>(),
            vec![
                (Some("T1".to_string()), VerifyPhase::PhaseA),
                (Some("T1".to_string()), VerifyPhase::PhaseB),
                (Some("T2".to_string()), VerifyPhase::PhaseA),
                (Some("T2".to_string()), VerifyPhase::PhaseB),
            ]
        );
        assert!(bundle.global_verify_report.passed);
        assert_eq!(
            bundle.global_verify_report.phase,
            VerifyPhase::GlobalAcceptance
        );
        assert_eq!(bundle.global_verify_report.ticket_id, None);
        assert_eq!(bundle.global_verify_report.results.len(), 2);
        // The commands ran on the integration branch, not on the base commit.
        assert_eq!(
            repo.git(&["show", "main:README.md"]),
            "baseline",
            "the base commit is untouched"
        );

        // The bundle travels through the sanitizer and is queued as one event.
        assert_eq!(sink.bundles(), vec![bundle.clone()]);
        assert_eq!(acceptance.envelope.seq_id, sink.events().len() as u64);
        let json = serde_json::to_string(bundle).expect("bundle serializes");
        assert!(
            !json.contains(repo.root().to_str().expect("utf-8")),
            "no absolute repository path may leave the workstation"
        );
        assert!(
            !repo
                .temp_dir()
                .join("worktrees")
                .join(PROJECT_ID)
                .join("b1-acceptance")
                .exists(),
            "the Stage 4 checkout is removed"
        );

        // AC 6: FinalizeAcceptance merges the target branch, or archives a tag.
        let finalize = |mode: FinalizeAcceptanceMode| FinalizeAcceptanceCommand {
            project_id: PROJECT_ID.to_string(),
            brief_id: BRIEF_ID.to_string(),
            integration_branch: INTEGRATION.to_string(),
            integration_commit_sha: head.clone(),
            target_branch: "main".to_string(),
            mode,
        };
        let merged = loop_
            .finalize_acceptance(finalize(FinalizeAcceptanceMode::LocalMerge))
            .await
            .expect("local merge");
        assert_eq!(merged.target_branch.as_deref(), Some("main"));
        assert_eq!(merged.tag, None);
        assert_eq!(repo.git(&["rev-parse", "refs/heads/main"]), head);

        let archived = loop_
            .finalize_acceptance(finalize(FinalizeAcceptanceMode::TagArchive))
            .await
            .expect("tag archive");
        assert_eq!(archived.tag.as_deref(), Some("panel/b1/accepted"));
        assert_eq!(
            repo.git(&["rev-parse", "refs/tags/panel/b1/accepted"]),
            head
        );
        assert!(matches!(
            loop_
                .finalize_acceptance(finalize(FinalizeAcceptanceMode::TagArchive))
                .await,
            Err(VerifyLoopError::TagExists { .. })
        ));

        // A sign-off for a commit the integration branch no longer points at is refused.
        let mut stale = finalize(FinalizeAcceptanceMode::LocalMerge);
        stale.integration_commit_sha = base;
        assert!(matches!(
            loop_.finalize_acceptance(stale).await,
            Err(VerifyLoopError::SignedOffCommitMismatch { .. })
        ));

        // A target branch that moved on independently is reported, never merged silently.
        repo.git(&[
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            "developer work on main",
        ]);
        assert!(matches!(
            loop_
                .finalize_acceptance(finalize(FinalizeAcceptanceMode::LocalMerge))
                .await,
            Err(VerifyLoopError::NotFastForward { .. })
        ));
    }

    #[test]
    fn daemon_git_identity_avoids_private_local_domain() {
        for arg in DAEMON_GIT_IDENTITY {
            assert!(
                !arg.contains(".local"),
                "DAEMON_GIT_IDENTITY must not use .local (trips L2 sanitizer): {arg}"
            );
        }
        assert!(DAEMON_GIT_IDENTITY
            .iter()
            .any(|arg| arg.contains("panel.invalid")));
    }

    #[tokio::test]
    async fn start_stage3_preserves_existing_brief_progress() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u32 {\n    1\n}\n\npub fn extra() -> u32 {\n    2\n}\n",
            )])],
        );
        let loop_ = verify_loop(&repo, driver, Arc::clone(&sink));
        let request = stage3_request(&repo);

        loop_.start_stage3(&request).await.expect("first start");
        loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket(
                    "T1",
                    &["crates/demo/**"],
                    &["grep -q 'pub fn extra' crates/demo/src/lib.rs"],
                ),
            ))
            .await
            .expect("T1 lands");

        // A second concurrent ticket calling `start_stage3` must not wipe T1's in-memory progress.
        loop_.start_stage3(&request).await.expect("second start");
        let progress = loop_.progress.lock().unwrap();
        let brief = progress
            .get(&VerifyLoop::progress_key(PROJECT_ID, BRIEF_ID))
            .expect("brief progress survives start_stage3");
        assert!(brief.reports.contains_key("T1"));
    }

    /// Proves that `tickets/<ticket_id>.json` is persisted on disk BEFORE `TicketSucceeded` and
    /// `TicketStatusChanged(MergingIntegration -> Succeeded)` are emitted, and that every Stage 3
    /// event carries `brief_id: Some(BRIEF_ID)`.
    #[tokio::test]
    async fn ticket_ledger_persists_before_success_events_and_all_stage3_events_stamp_brief_id() {
        struct LedgerOrderCheckingSink {
            ledger_path: PathBuf,
            events: Mutex<Vec<WorkerEvent>>,
            assigned: AtomicU64,
            saw_succeeded_with_ledger: std::sync::atomic::AtomicBool,
            saw_status_succeeded_with_ledger: std::sync::atomic::AtomicBool,
        }

        impl OutboundEventSink for LedgerOrderCheckingSink {
            fn enqueue_event(
                &self,
                event: WorkerEvent,
            ) -> Result<WorkerEventEnvelope, HubLinkError> {
                match &event {
                    WorkerEvent::TicketSucceeded(succeeded) => {
                        assert_eq!(succeeded.brief_id.as_deref(), Some(BRIEF_ID));
                        assert!(
                            self.ledger_path.is_file(),
                            "tickets/<ticket_id>.json must exist before TicketSucceeded is emitted"
                        );
                        self.saw_succeeded_with_ledger.store(true, Ordering::SeqCst);
                    }
                    WorkerEvent::TicketStatusChanged(changed) => {
                        assert_eq!(changed.brief_id.as_deref(), Some(BRIEF_ID));
                        if changed.from == TicketStatus::MergingIntegration
                            && changed.to == TicketStatus::Succeeded
                        {
                            assert!(
                                self.ledger_path.is_file(),
                                "tickets/<ticket_id>.json must exist before Succeeded transition"
                            );
                            self.saw_status_succeeded_with_ledger
                                .store(true, Ordering::SeqCst);
                        }
                    }
                    _ => {}
                }
                let seq_id = self.assigned.fetch_add(1, Ordering::SeqCst) + 1;
                self.events.lock().unwrap().push(event.clone());
                Ok(WorkerEventEnvelope {
                    seq_id,
                    worker_id: "worker-test".to_string(),
                    emitted_at_ms: 1_732_000_000_000,
                    event,
                })
            }
        }

        let repo = TempRepo::init();
        let ledger_path = repo
            .temp_dir()
            .join("worktrees")
            .join(PROJECT_ID)
            .join(BRIEF_ID)
            .join("tickets")
            .join("T1.json");
        let sink = Arc::new(LedgerOrderCheckingSink {
            ledger_path,
            events: Mutex::new(Vec::new()),
            assigned: AtomicU64::new(0),
            saw_succeeded_with_ledger: std::sync::atomic::AtomicBool::new(false),
            saw_status_succeeded_with_ledger: std::sync::atomic::AtomicBool::new(false),
        });
        let diary = Arc::new(Diary::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u32 {\n    1\n}\n\npub fn extra() -> u32 {\n    2\n}\n",
            )])],
        );
        let loop_ = VerifyLoop::new(
            manager(&repo),
            Arc::new(driver),
            Arc::clone(&sink) as Arc<dyn OutboundEventSink>,
            sanitizer(&repo),
            AgentSpawnDefaults {
                ipc_url: "http://127.0.0.1:43117".to_string(),
                ipc_token: "ipc-token".to_string(),
                pi_binary_path: PathBuf::from(TEST_AGENT_BINARY),
            },
        )
        .with_extension_paths(vec![PathBuf::from("/opt/panel/bridge.ts")]);

        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");
        loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket(
                    "T1",
                    &["crates/demo/**"],
                    &["grep -q 'pub fn extra' crates/demo/src/lib.rs"],
                ),
            ))
            .await
            .expect("T1 lands");

        assert!(sink.saw_succeeded_with_ledger.load(Ordering::SeqCst));
        assert!(sink.saw_status_succeeded_with_ledger.load(Ordering::SeqCst));
        let spawns = diary.spawns.lock().unwrap();
        assert_eq!(spawns[0].brief_id.as_deref(), Some(BRIEF_ID));
        assert_eq!(
            spawns[0].extension_paths,
            vec![PathBuf::from("/opt/panel/bridge.ts")]
        );
    }

    #[tokio::test]
    async fn non_budget_stage3_failures_emit_ticket_failed_with_brief_id() {
        struct FailingDriver;

        #[async_trait]
        impl AgentDriver for FailingDriver {
            async fn spawn(
                &self,
                _cfg: SpawnConfig,
            ) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
                Err(DriverError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "pi executable missing",
                )))
            }
        }

        let repo = TempRepo::init();
        let sink = Arc::new(RecordingSink::default());
        let loop_ = VerifyLoop::new(
            manager(&repo),
            Arc::new(FailingDriver),
            Arc::clone(&sink) as Arc<dyn OutboundEventSink>,
            sanitizer(&repo),
            AgentSpawnDefaults {
                ipc_url: "http://127.0.0.1:43117".to_string(),
                ipc_token: "ipc-token".to_string(),
                pi_binary_path: PathBuf::from(TEST_AGENT_BINARY),
            },
        );
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");

        let error = loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T1", &["crates/demo/**"], &["true"]),
            ))
            .await
            .expect_err("spawn failure fails ticket");
        assert!(matches!(error, VerifyLoopError::Driver(_)), "{error:?}");
        assert!(
            sink.events().iter().any(|event| matches!(
                event,
                WorkerEvent::TicketFailed(failed)
                    if failed.brief_id.as_deref() == Some(BRIEF_ID)
                        && failed.ticket_id == "T1"
                        && failed.reason.contains("pi executable missing")
            )),
            "spawn failure must emit TicketFailed: {:?}",
            sink.events()
        );
    }

    #[tokio::test]
    async fn concurrent_accept_when_complete_serializes_and_emits_only_one_bundle() {
        let repo = TempRepo::init();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());
        let driver = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u32 {\n    1\n}\n\npub fn extra() -> u32 {\n    2\n}\n",
            )])],
        );
        let loop_ = Arc::new(verify_loop(&repo, driver, Arc::clone(&sink)));
        loop_
            .start_stage3(&stage3_request(&repo))
            .await
            .expect("start");
        loop_
            .record_expected_tickets(PROJECT_ID, BRIEF_ID, &["T1".to_string()])
            .expect("expected");
        loop_
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T1", &["crates/demo/**"], &["true"]),
            ))
            .await
            .expect("T1 lands");

        // Fire 4 concurrent `accept_when_complete` calls: the per-brief mutex serializes them so
        // they never collide on `<brief_id>-acceptance` and exactly one bundle is produced.
        let cmds = vec!["sleep 0.05 && test -f crates/demo/src/lib.rs".to_string()];
        let (r1, r2, r3, r4) = tokio::join!(
            loop_.accept_when_complete(PROJECT_ID, BRIEF_ID, "main", &cmds),
            loop_.accept_when_complete(PROJECT_ID, BRIEF_ID, "main", &cmds),
            loop_.accept_when_complete(PROJECT_ID, BRIEF_ID, "main", &cmds),
            loop_.accept_when_complete(PROJECT_ID, BRIEF_ID, "main", &cmds),
        );
        let outcomes = [r1, r2, r3, r4];
        let offered_count = outcomes
            .into_iter()
            .map(|res| res.expect("no worktree collision").is_some())
            .filter(|offered| *offered)
            .count();
        assert_eq!(offered_count, 1, "exactly one concurrent caller bundles");
        assert_eq!(sink.bundles().len(), 1);
    }

    #[tokio::test]
    async fn finalize_acceptance_aborts_main_merge_conflict_and_emits_acceptance_finalize_failed() {
        let repo = TempRepo::init();
        let base = repo.head_sha();
        let diary = Arc::new(Diary::default());
        let sink = Arc::new(RecordingSink::default());

        // Brief 1 modifies `crates/demo/src/lib.rs` and lands into `main`.
        let driver1 = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u32 {\n    101\n}\n",
            )])],
        );
        let loop1 = verify_loop(&repo, driver1, Arc::clone(&sink));
        loop1
            .start_stage3(&Stage3Request {
                project_id: PROJECT_ID.to_string(),
                brief_id: "b1".to_string(),
                base_commit_sha: base.clone(),
            })
            .await
            .expect("start b1");
        let t1 = loop1
            .run_ticket(TicketRunRequest::new(
                PROJECT_ID,
                ticket("T1", &["crates/demo/**"], &["true"]),
            ))
            .await
            .expect("b1 T1 lands");
        loop1
            .finalize_acceptance(FinalizeAcceptanceCommand {
                project_id: PROJECT_ID.to_string(),
                brief_id: "b1".to_string(),
                integration_branch: "panel/b1/integration".to_string(),
                integration_commit_sha: t1.integration_commit_sha.clone(),
                target_branch: "main".to_string(),
                mode: FinalizeAcceptanceMode::LocalMerge,
            })
            .await
            .expect("b1 fast-forwards main");
        let main_after_b1 = repo.git(&["rev-parse", "refs/heads/main"]);
        assert_eq!(main_after_b1, t1.integration_commit_sha);

        // Brief 2 forked from the original `base` and makes a conflicting edit to the same file.
        let mut b2_ticket = ticket("T1", &["crates/demo/**"], &["true"]);
        b2_ticket.brief_id = "b2".to_string();
        b2_ticket.integration_branch = "panel/b2/integration".to_string();
        let driver2 = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![(
                "crates/demo/src/lib.rs",
                "pub fn base() -> u32 {\n    202\n}\n",
            )])],
        );
        let loop2 = verify_loop(&repo, driver2, Arc::clone(&sink));
        loop2
            .start_stage3(&Stage3Request {
                project_id: PROJECT_ID.to_string(),
                brief_id: "b2".to_string(),
                base_commit_sha: base.clone(),
            })
            .await
            .expect("start b2");
        let t2 = loop2
            .run_ticket(TicketRunRequest::new(PROJECT_ID, b2_ticket))
            .await
            .expect("b2 T1 lands");

        let err = loop2
            .finalize_acceptance(FinalizeAcceptanceCommand {
                project_id: PROJECT_ID.to_string(),
                brief_id: "b2".to_string(),
                integration_branch: "panel/b2/integration".to_string(),
                integration_commit_sha: t2.integration_commit_sha.clone(),
                target_branch: "main".to_string(),
                mode: FinalizeAcceptanceMode::LocalMerge,
            })
            .await
            .expect_err("conflicting merge into main must fail closed");

        assert!(
            matches!(err, VerifyLoopError::MergeConflict { ref files, .. } if files.iter().any(|f| f == "crates/demo/src/lib.rs")),
            "expected MergeConflict naming crates/demo/src/lib.rs, got {err:?}"
        );
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/main"]),
            main_after_b1,
            "main must remain completely untouched after a finalize merge conflict"
        );
        assert!(
            !repo
                .temp_dir()
                .join("worktrees")
                .join(PROJECT_ID)
                .join("b2-finalize")
                .exists(),
            "temporary finalize worktree must be cleaned up after git merge --abort"
        );
        let finalize_failed = sink
            .events()
            .into_iter()
            .find_map(|event| match event {
                WorkerEvent::AcceptanceFinalizeFailed(failed) => Some(failed),
                _ => None,
            })
            .expect("AcceptanceFinalizeFailed event must be emitted");
        assert_eq!(finalize_failed.brief_id, "b2");
        assert_eq!(finalize_failed.target_branch, "main");
        assert_eq!(finalize_failed.head_commit_sha, t2.integration_commit_sha);
        assert!(
            finalize_failed
                .reason
                .contains("<REPO_ROOT>/crates/demo/src/lib.rs"),
            "conflict summary must cite sanitized paths: {}",
            finalize_failed.reason
        );
        assert!(
            !finalize_failed
                .reason
                .contains(repo.root().to_str().expect("utf-8")),
            "conflict summary must not leak repo_root: {}",
            finalize_failed.reason
        );

        // Clean diverged Brief 3 (edits a disjoint file `README.md`) still merges cleanly into main.
        let mut b3_ticket = ticket("T1", &["README.md"], &["true"]);
        b3_ticket.brief_id = "b3".to_string();
        b3_ticket.integration_branch = "panel/b3/integration".to_string();
        let driver3 = ScriptedDriver::new(Arc::clone(&diary)).with_steps(
            "T1",
            vec![Step::write(vec![("README.md", "brief 3 update\n")])],
        );
        let loop3 = verify_loop(&repo, driver3, Arc::clone(&sink));
        loop3
            .start_stage3(&Stage3Request {
                project_id: PROJECT_ID.to_string(),
                brief_id: "b3".to_string(),
                base_commit_sha: base,
            })
            .await
            .expect("start b3");
        let t3 = loop3
            .run_ticket(TicketRunRequest::new(PROJECT_ID, b3_ticket))
            .await
            .expect("b3 T1 lands");
        let merged = loop3
            .finalize_acceptance(FinalizeAcceptanceCommand {
                project_id: PROJECT_ID.to_string(),
                brief_id: "b3".to_string(),
                integration_branch: "panel/b3/integration".to_string(),
                integration_commit_sha: t3.integration_commit_sha.clone(),
                target_branch: "main".to_string(),
                mode: FinalizeAcceptanceMode::LocalMerge,
            })
            .await
            .expect("non-conflicting diverged brief merges cleanly");
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/main"]),
            merged.commit_sha
        );
        assert_eq!(repo.git(&["show", "main:README.md"]), "brief 3 update");
        assert!(repo
            .git(&["show", "main:crates/demo/src/lib.rs"])
            .contains("101"));
    }
}
