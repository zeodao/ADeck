//! Hub ↔ Worker wire envelopes, reconcile frames, and the `solution-mcp` tool schemas.
//!
//! Everything that crosses a process boundary between `panel-hub` and `panel-worker`, or
//! between `panel-hub` and `solution-mcp`, is defined here as one serde-tagged union plus a
//! data-only struct. See `GLOSSARY.md` §5 for the vocabulary and `docs/architecture.md` for the
//! end-to-end sequence.
//!
//! # Idempotent delivery
//!
//! `panel-hub` deduplicates Worker uploads by `(worker_id, seq_id)`, where `seq_id` is a
//! monotonically increasing counter the Worker assigns before persisting an event in its local
//! WAL queue. A retried batch therefore re-sends the same `seq_id` and is applied exactly once;
//! `ack_cmd_ids` is what retires Hub commands from the outbox. `panel-worker` never re-assigns a
//! `seq_id` to a different event, so the counter — not the delivery attempt — is the identity.
//!
//! # Reconcile
//!
//! On startup or reconnect the Worker reports a [`ReconcileSnapshot`] of the sessions it is
//! actually running; the Hub answers with a [`ReconcileDirective`] naming the orphan sessions to
//! abort, the commands still in flight, and the commands to re-queue. Neither side needs a
//! durable handshake: the snapshot is the truth about live sessions, the directive is the truth
//! about the outbox.
//!
//! # Blind proposal isolation
//!
//! [`McpToolSchemas`] is the `solution-mcp` input contract. Its arguments carry `RequirementBrief`
//! and `SanitizedRepoFacts` only — never a `ProposalBody` and never a `WorkerProposal` — and
//! every input struct denies unknown fields, so a smuggled `worker_proposal` key is rejected at
//! the schema boundary rather than silently ignored.

use schemars::{schema_for, JsonSchema, Schema};
use serde::{Deserialize, Serialize};

use crate::domain::{
    AcceptanceBundle, AgentRuntimeKind, AttentionResolution, ComparisonReport, DomainDocDraft,
    ImplementFlowLedgerSnapshot, OpenQuestion, ProposalBody, RepoBaselineFacts, RequirementBrief,
    SanitizedRepoFacts, SpecQueryRequest, SpecQueryResult, Stage2ChatTurn, Stage2GrillLedger,
    Stage2SpecSnapshot, TicketDAGDraft, VerifyReport,
};
use crate::state::{AgentRunState, Stage2SubState, TicketStatus};

/// The JSON key carrying a tagged union's variant name.
pub const WIRE_TAG_KEY: &str = "type";

/// The JSON key carrying a tagged union's variant payload.
pub const WIRE_DATA_KEY: &str = "data";

// ---------------------------------------------------------------------------
// Hub → Worker directives
// ---------------------------------------------------------------------------

/// A control-plane directive `panel-hub` hands to a Worker on the 25-second long poll.
///
/// Wire shape: `{"type": "<snake_case>", "data": {...}}`, so a TypeScript consumer can
/// discriminate the union exhaustively instead of probing for fields.
///
/// The payloads are carried inline rather than boxed: a directive is built once per long-poll
/// answer and consumed once by the Worker, so a heap hop per variant would buy nothing and would
/// force every downstream `match` arm to dereference.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum HubCommand {
    /// Re-scan the bound repository and report fresh [`RepoBaselineFacts`].
    ScanBaseline(ScanBaselineCommand),
    /// Stage 2.1: explore the requirement in a read-only snapshot worktree.
    DispatchExplore(DispatchExploreCommand),
    /// Stage 2 (`ADR-0020`): start, continue, wrap up, or revise a persistent `Stage2GrillSession`.
    DispatchStage2Grill(DispatchStage2GrillCommand),
    /// Stage 2.3: compare the Worker proposal against the blind external proposal.
    DispatchCompare(DispatchCompareCommand),
    /// Stage 2: run a fresh read-only `pi` session to summarize or answer a spec query.
    RunSpecQuery(RunSpecQueryCommand),
    /// Stage 2->3 pre-flight: prepare `panel/<brief_id>/integration` and commit domain docs.
    PrepareImplementFlowBranch(PrepareImplementFlowBranchCommand),
    /// Stage 3: run session-mode `/pi-matt-implement-flow` on `panel/<brief_id>/integration`.
    DispatchImplementFlow(DispatchImplementFlowCommand),
    /// Stage 4: reject acceptance and resume `/pi-matt-implement-flow` with Commander feedback.
    ReworkStage4(ReworkStage4Command),
    /// Stage 4: merge the current `target_branch` into the integration branch, re-run
    /// acceptance, and re-offer the bundle when the head changed (re-sign-off).
    ReconcileIntegration(ReconcileIntegrationCommand),
    /// Stage 4: run the conflict-resolution agent on the integration branch (ticket 03).
    ResolveConflictWithAgent(ResolveConflictWithAgentCommand),
    /// Hand one or more Commander decisions to the Worker.
    DecisionReply(DecisionReplyCommand),
    /// Abort a managed agent session, including reconcile-discovered orphans.
    AbortSession(AbortSessionCommand),
    /// Stage 4: finish the acceptance — local merge or tag archival.
    FinalizeAcceptance(FinalizeAcceptanceCommand),
    /// Fleet Monitor: inject live steering feedback into one running managed session.
    InjectFeedback(InjectFeedbackCommand),
    /// Requirement cancellation: abort sessions, clean worktrees/branches, and mark `.scratch/`.
    CancelBrief(CancelBriefCommand),
    /// Unified archive-driven reclamation (`ADR-0024`).
    ArchiveBrief(ArchiveBriefCommand),
    /// Retry cleaning residual worktree paths, symlinks, or branches after a cleanup alert (`ADR-0024`).
    RetryWorktreeCleanup(RetryWorktreeCleanupCommand),
}

impl HubCommand {
    /// The wire tag of this directive, matching both serde and the exported JSON Schema.
    pub const fn wire_kind(&self) -> &'static str {
        match self {
            HubCommand::ScanBaseline(_) => "scan_baseline",
            HubCommand::DispatchExplore(_) => "dispatch_explore",
            HubCommand::DispatchStage2Grill(_) => "dispatch_stage2_grill",
            HubCommand::DispatchCompare(_) => "dispatch_compare",
            HubCommand::RunSpecQuery(_) => "run_spec_query",
            HubCommand::PrepareImplementFlowBranch(_) => "prepare_implement_flow_branch",
            HubCommand::DispatchImplementFlow(_) => "dispatch_implement_flow",
            HubCommand::ReworkStage4(_) => "rework_stage4",
            HubCommand::ReconcileIntegration(_) => "reconcile_integration",
            HubCommand::ResolveConflictWithAgent(_) => "resolve_conflict_with_agent",
            HubCommand::DecisionReply(_) => "decision_reply",
            HubCommand::AbortSession(_) => "abort_session",
            HubCommand::FinalizeAcceptance(_) => "finalize_acceptance",
            HubCommand::InjectFeedback(_) => "inject_feedback",
            HubCommand::CancelBrief(_) => "cancel_brief",
            HubCommand::ArchiveBrief(_) => "archive_brief",
            HubCommand::RetryWorktreeCleanup(_) => "retry_worktree_cleanup",
        }
    }
}

/// One outbox-directive envelope: the unit `panel-hub` retires with `ack_cmd_ids`.
///
/// `seq_id` is the per-Worker dispatch sequence the Hub assigns; `cmd_id` is the stable identity
/// the Worker echoes back in [`WorkerEventBatch::ack_cmd_ids`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HubCommandEnvelope {
    /// Stable command identity, acknowledged by `cmd_id` on the next event batch.
    pub cmd_id: String,
    /// The Worker the directive is addressed to.
    pub worker_id: String,
    /// Per-Worker dispatch sequence, monotonic from the Hub outbox.
    pub seq_id: u64,
    /// When the Hub enqueued the directive, in Unix milliseconds.
    pub issued_at_ms: i64,
    /// The directive itself.
    pub command: HubCommand,
}

/// Re-scan the bound repository baseline (project binding, or `HEAD` advanced).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScanBaselineCommand {
    /// The project whose repository should be scanned.
    pub project_id: String,
}

/// Stage 2.1: explore the requirement in a read-only snapshot worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DispatchExploreCommand {
    /// The frozen Stage 1 output driving the exploration.
    pub brief: RequirementBrief,
    /// 1-based Stage 2 round being explored.
    pub proposal_round: u32,
    /// Commit the read-only snapshot worktree is detached at.
    pub head_commit_sha: String,
    /// 1-based `/grill-with-docs` Q&A round within `proposal_round` (0/1 for initial).
    #[serde(default)]
    pub grill_round: u32,
    /// Accumulated exposed files, prior Q&A history, and Commander notes from earlier rounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grill_ledger: Option<Stage2GrillLedger>,
}

/// Dispatch mode for [`DispatchStage2GrillCommand`] (`ADR-0020`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Stage2GrillDispatchMode {
    /// Start a fresh `/grill-with-docs` conversation in `IntegrationWorktree`.
    Initial,
    /// Continue the conversation with a Commander natural-language reply.
    CommanderReply {
        /// Non-empty Commander reply message.
        message: String,
    },
    /// Instruct the session to finalize domain docs, `.scratch/<brief_id>/spec.md`, and `issues/*.md`.
    WrapUp {
        /// Optional Commander closing note.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Return from `WaitDecision` to revise `spec.md`, `issues/*.md`, or domain docs.
    ReviseFromDecision {
        /// Non-empty Commander revision feedback.
        feedback: String,
    },
}

/// Stage 2 (`ADR-0020`): drive the persistent `Stage2GrillSession` inside `IntegrationWorktree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DispatchStage2GrillCommand {
    /// The frozen Stage 1 output driving the exploration.
    pub brief: RequirementBrief,
    /// 1-based Stage 2 round being explored.
    pub proposal_round: u32,
    /// Target branch from which `panel/<brief_id>/integration` is cut.
    pub target_branch: String,
    /// Which turn/action to execute in the persistent session.
    pub mode: Stage2GrillDispatchMode,
    /// Prior conversation turns used for cold recovery if the Worker restarted.
    #[serde(default)]
    pub chat_history: Vec<Stage2ChatTurn>,
}

/// Stage 2.3: compare and synthesise, given both proposals.
///
/// In fast-track mode `mcp_proposal` is `None` and the Worker synthesises from its own proposal
/// alone, which is exactly what `fast_track == true` means.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DispatchCompareCommand {
    /// The frozen Stage 1 output driving the comparison.
    pub brief: RequirementBrief,
    /// 1-based Stage 2 round being compared.
    pub proposal_round: u32,
    /// Commit the read-only snapshot worktree is detached at.
    pub head_commit_sha: String,
    /// The Worker's own proposal, from Stage 2.1.
    pub worker_proposal: ProposalBody,
    /// The blind external proposal; absent in fast-track mode.
    pub mcp_proposal: Option<ProposalBody>,
    /// Sanitized `/grill-with-docs` Q&A ledger and Commander notes finalized in Stage 2.1b.
    #[serde(default)]
    pub grill_ledger: Option<Stage2GrillLedger>,
    /// Stage 2.1 domain doc draft carried forward to Stage 2.3.
    #[serde(default)]
    pub domain_doc_draft: Option<DomainDocDraft>,
}

/// Stage 2: run a fresh read-only `pi` session over `.scratch/<brief_id>/`, `GLOSSARY.md`,
/// and `docs/adr/` to summarize or answer a spec audit question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunSpecQueryCommand {
    /// Owning project identifier.
    pub project_id: String,
    /// Stable query identifier generated by the Hub.
    pub query_id: String,
    /// The query payload (`brief_id`, `proposal_round`, `question`).
    pub request: SpecQueryRequest,
}

/// Stage 2->3 pre-flight: sync `.scratch/<brief_id>/`, check `git status --porcelain`, and
/// commit brief domain docs onto `panel/<brief_id>/integration` before Stage 3 worktrees open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PrepareImplementFlowBranchCommand {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement whose branch is being prepared.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`.
    pub integration_branch: String,
    /// Target branch to cut from if `integration_branch` does not yet exist.
    pub target_branch: String,
    /// Latest frozen `TicketDAGDraft` to materialize into `.scratch/<brief_id>/issues/`.
    pub execution_plan: TicketDAGDraft,
    /// Optional resolution from a `PreFlightDirtyTree` card.
    #[serde(default)]
    pub resolution: Option<AttentionResolution>,
    /// Approved Stage 2 domain doc updates to commit inside the isolated `IntegrationWorktree`.
    #[serde(default)]
    pub domain_doc_draft: Option<DomainDocDraft>,
    /// Optional target-branch commit SHA to base the integration branch on.
    #[serde(default)]
    pub base_commit_sha: Option<String>,
}

/// Stage 3: execute or resume session-mode `/pi-matt-implement-flow` (`ADR-0014`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DispatchImplementFlowCommand {
    /// The requirement being implemented.
    pub brief_id: String,
    /// `<REPO_ROOT>`-relative path to the materialized spec (e.g. `.scratch/<brief_id>/spec.md`).
    pub spec_path: String,
    /// `panel/<brief_id>/integration`, the branch the orchestrator works on.
    pub integration_branch: String,
    /// Target branch for Stage 4 acceptance.
    pub target_branch: String,
    /// Commander's resolution when resuming a paused `/pi-matt-implement-flow` run.
    #[serde(default)]
    pub resume: Option<AttentionResolution>,
}

/// Stage 4: reject acceptance and resume `/pi-matt-implement-flow` on `panel/<brief_id>/integration`
/// with Commander Git-inspection feedback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReworkStage4Command {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement being reworked.
    pub brief_id: String,
    /// `<REPO_ROOT>`-relative path to `.scratch/<brief_id>/spec.md`.
    pub spec_path: String,
    /// `panel/<brief_id>/integration`.
    pub integration_branch: String,
    /// Target branch for Stage 4 acceptance.
    pub target_branch: String,
    /// Commander's Git-inspection feedback explaining what must be fixed.
    pub feedback: String,
}

/// Stage 4 re-reconcile: merge the current `target_branch` into `panel/<brief_id>/integration`,
/// re-run acceptance on the merged head, and re-offer the `AcceptanceBundle` when the head
/// changed (ticket 02 re-sign-off). Conflicts are never forced: the Worker reports them through
/// the Stage 4 conflict path instead of leaving the integration branch dirty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReconcileIntegrationCommand {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement being re-reconciled.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`, the branch the target is merged into.
    pub integration_branch: String,
    /// Target branch to merge into the integration branch.
    pub target_branch: String,
    /// Commands re-run on the merged head before a new bundle is offered.
    #[serde(default)]
    pub global_acceptance_cmds: Vec<String>,
    /// The signed-off head the re-reconcile must move past, when the Hub dispatched it from the
    /// ticket-03 `conflict_resolved_retry` option: a merge that leaves the head at this SHA
    /// means nothing was resolved, so the Worker reports a failure instead of silently
    /// re-offering nothing. `#[serde(default)]`/`None` for every other caller (ticket 02's
    /// restart reconcile and the e2e outbox path keep the lenient idempotent behaviour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_previous_head: Option<String>,
}

/// Stage 4 conflict resolution (ticket 03): run the conflict-resolution agent inside the
/// integration worktree. The agent follows `docs/merge-conflict-policy.md`: whitelist
/// documentation conflicts (`.gitignore`, `GLOSSARY.md`, `docs/STATUS.md`) are unioned and
/// committed; anything else opens a Commander question instead of being auto-resolved. After a
/// resolution the `global_acceptance_cmds` are re-run and the bundle re-offered only when they
/// pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolveConflictWithAgentCommand {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement whose merge conflict is being resolved.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`, the conflicted branch.
    pub integration_branch: String,
    /// Target branch that conflicts with the integration branch.
    pub target_branch: String,
    /// Commands re-run on the resolved head before a new bundle is offered.
    #[serde(default)]
    pub global_acceptance_cmds: Vec<String>,
}

/// Hand Commander decisions to the Worker so it can unblock waiting sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionReplyCommand {
    /// The resolutions, in the order the Commander made them.
    pub resolutions: Vec<AttentionResolution>,
}

/// Abort a managed agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AbortSessionCommand {
    /// The session to terminate.
    pub session_id: String,
    /// Why it is being aborted, for the Worker log.
    pub reason: String,
}

/// Live steering feedback for one running managed session (`docs/adr/0008` §4).
///
/// The Worker hands `message` to the live `pi` session as a `steer` feedback turn, so the
/// Commander can correct course without aborting and restarting the session. Only a managed
/// session can be steered: an unmanaged terminal session is observed, never driven.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InjectFeedbackCommand {
    /// The managed session to steer, from `PANEL_SESSION_ID`.
    pub session_id: String,
    /// What the Commander wants different, delivered mid-turn.
    pub message: String,
}

/// Stage 4: finish the accepted requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FinalizeAcceptanceCommand {
    /// The project being finished.
    pub project_id: String,
    /// The accepted requirement.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`, the branch to land.
    pub integration_branch: String,
    /// The integration commit the Commander signed off.
    pub integration_commit_sha: String,
    /// The local branch the integration branch lands on.
    pub target_branch: String,
    /// How to finish: merge into `target_branch`, or archive a tag.
    pub mode: FinalizeAcceptanceMode,
}

/// How a [`FinalizeAcceptanceCommand`] finishes the requirement locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FinalizeAcceptanceMode {
    /// Merge the integration branch into the target branch.
    LocalMerge,
    /// Archive the integration commit as a tag instead of merging.
    TagArchive,
}

/// Explicitly cancel an in-flight requirement and tear down its worktrees/branch (`ADR-0016`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancelBriefCommand {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement being cancelled.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`, to delete if unmerged.
    pub integration_branch: String,
}

/// Archive a brief and reclaim its local worktrees/branches (`ADR-0024`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ArchiveBriefCommand {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement being archived.
    pub brief_id: String,
    /// When `false`, abort live sessions/subagents, delete unmerged integration branch, and mark
    /// `spec.md` as `Closed (Archived)`. When `true`, idempotently reclaim residual worktrees
    /// while preserving an existing `Merged` / `Accepted (Tagged)` status and tag.
    pub already_accepted: bool,
}

/// Retry removing residual worktree paths, symlinks, or branches reported in a cleanup alert (`ADR-0024`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RetryWorktreeCleanupCommand {
    /// Owning project identifier.
    pub project_id: String,
    /// Associated brief identifier, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// Residual paths to retry removing (validated within project worktree bounds by Worker).
    #[serde(default)]
    pub target_paths: Vec<String>,
    /// Residual managed/subagent branch names to retry deleting.
    #[serde(default)]
    pub target_branches: Vec<String>,
}

// ---------------------------------------------------------------------------
// Worker → Hub events
// ---------------------------------------------------------------------------

/// One event `panel-worker` reports to `panel-hub`, carrying the stage artifacts it produced.
///
/// Wire shape: `{"type": "<snake_case>", "data": {...}}`, matching [`HubCommand`].
///
/// As with [`HubCommand`], the payloads stay inline: an event is emitted once and consumed once.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// A repository baseline scan finished.
    BaselineScanned(BaselineScannedEvent),
    /// Stage 2.1 finished: sanitized facts plus the Worker's own proposal.
    Stage2ExploreCompleted(Stage2ExploreCompletedEvent),
    /// Stage 2 (`ADR-0020`): one conversational `/grill-with-docs` turn finished.
    Stage2GrillTurnCompleted(Stage2GrillTurnCompletedEvent),
    /// Stage 2 (`ADR-0020`): wrap-up finished and produced a `Stage2SpecSnapshot`.
    Stage2WrapUpCompleted(Stage2WrapUpCompletedEvent),
    /// Stage 2.3 finished: the bias-checked decision package.
    Stage2CompareCompleted(Stage2CompareCompletedEvent),
    /// A Stage 2 session failed and needs a Commander decision.
    Stage2Failed(Stage2FailedEvent),
    /// A ticket moved between lifecycle states.
    TicketStatusChanged(TicketStatusChangedEvent),
    /// Phase B is green and the integration pointer advanced.
    TicketSucceeded(TicketSucceededEvent),
    /// A ticket can no longer proceed.
    TicketFailed(TicketFailedEvent),
    /// Stage 2->3 pre-flight found unrelated dirty files in `repo_root` and paused.
    PreFlightDirtyTree(PreFlightDirtyTreeEvent),
    /// A read-only `SpecQuery` `pi` session answered the Commander's question.
    SpecQueryAnswered(SpecQueryAnsweredEvent),
    /// Periodic/incremental projection of `.pi/matt-implement/<brief_id>/ledger.md`.
    ImplementFlowLedgerUpdated(ImplementFlowLedgerUpdatedEvent),
    /// Session-mode `/pi-matt-implement-flow` completed on `panel/<brief_id>/integration`.
    ImplementFlowCompleted(ImplementFlowCompletedEvent),
    /// Session-mode `/pi-matt-implement-flow` exited or crashed unexpectedly (`ADR-0017`).
    ImplementFlowFailed(ImplementFlowFailedEvent),
    /// A Stage 3 or unmanaged agent asks the Commander a structured question.
    HumanDecisionRequested(HumanDecisionRequestedEvent),
    /// An unmanaged agent emitted a non-blocking notification (`notify_human`).
    UnmanagedNotificationRequested(UnmanagedNotificationRequestedEvent),
    /// An unmanaged agent finished a long turn and entered interactive `Idle`.
    UnmanagedInteractiveIdleReported(UnmanagedInteractiveIdleReportedEvent),
    /// An unmanaged agent has a single tool running past `long_tool_threshold_secs`.
    UnmanagedLongToolDetected(UnmanagedLongToolDetectedEvent),
    /// An active tool on an unmanaged agent finished (or was replaced).
    UnmanagedToolCompleted(UnmanagedToolCompletedEvent),
    /// An unmanaged agent process vanished without graceful shutdown.
    UnmanagedUnexpectedStopDetected(UnmanagedUnexpectedStopDetectedEvent),
    /// Stage 4 evidence is ready for sign-off.
    AcceptanceBundleReady(AcceptanceBundleReadyEvent),
    /// An agent session heartbeat, managed or unmanaged.
    AgentHeartbeat(AgentHeartbeatEvent),
    /// A session ended, for whatever reason.
    SessionEnded(SessionEndedEvent),
    /// The Worker declared the projects it runs from its own configuration.
    ProjectSync(ProjectSyncEvent),
    /// Stage 4 could not finish: landing the integration commit would have rewritten or clobbered
    /// the target branch, so nothing was changed and the Commander must choose a recovery.
    AcceptanceFinalizeFailed(AcceptanceFinalizeFailedEvent),
    /// Stage 4 finalization succeeded (`LocalMerge` or `TagArchive`) and local worktrees were reclaimed (`ADR-0024`).
    AcceptanceFinalized(AcceptanceFinalizedEvent),
    /// One or more worktree paths, symlinks, or branches could not be removed after forced cleanup (`ADR-0024`).
    WorktreeCleanupFailed(WorktreeCleanupFailedEvent),
    /// The Worker's repository lives on a WSL `/mnt/<drive>` 9p mount, which cannot lock files.
    WslMountWarning(WslMountWarningEvent),
}

impl WorkerEvent {
    /// The wire tag of this event, matching both serde and the exported JSON Schema.
    pub const fn event_kind(&self) -> &'static str {
        match self {
            WorkerEvent::BaselineScanned(_) => "baseline_scanned",
            WorkerEvent::Stage2ExploreCompleted(_) => "stage2_explore_completed",
            WorkerEvent::Stage2GrillTurnCompleted(_) => "stage2_grill_turn_completed",
            WorkerEvent::Stage2WrapUpCompleted(_) => "stage2_wrap_up_completed",
            WorkerEvent::Stage2CompareCompleted(_) => "stage2_compare_completed",
            WorkerEvent::Stage2Failed(_) => "stage2_failed",
            WorkerEvent::TicketStatusChanged(_) => "ticket_status_changed",
            WorkerEvent::TicketSucceeded(_) => "ticket_succeeded",
            WorkerEvent::TicketFailed(_) => "ticket_failed",
            WorkerEvent::PreFlightDirtyTree(_) => "pre_flight_dirty_tree",
            WorkerEvent::SpecQueryAnswered(_) => "spec_query_answered",
            WorkerEvent::ImplementFlowLedgerUpdated(_) => "implement_flow_ledger_updated",
            WorkerEvent::ImplementFlowCompleted(_) => "implement_flow_completed",
            WorkerEvent::ImplementFlowFailed(_) => "implement_flow_failed",
            WorkerEvent::HumanDecisionRequested(_) => "human_decision_requested",
            WorkerEvent::UnmanagedNotificationRequested(_) => "unmanaged_notification_requested",
            WorkerEvent::UnmanagedInteractiveIdleReported(_) => {
                "unmanaged_interactive_idle_reported"
            }
            WorkerEvent::UnmanagedLongToolDetected(_) => "unmanaged_long_tool_detected",
            WorkerEvent::UnmanagedToolCompleted(_) => "unmanaged_tool_completed",
            WorkerEvent::UnmanagedUnexpectedStopDetected(_) => "unmanaged_unexpected_stop_detected",
            WorkerEvent::AcceptanceBundleReady(_) => "acceptance_bundle_ready",
            WorkerEvent::AgentHeartbeat(_) => "agent_heartbeat",
            WorkerEvent::SessionEnded(_) => "session_ended",
            WorkerEvent::ProjectSync(_) => "project_sync",
            WorkerEvent::AcceptanceFinalizeFailed(_) => "acceptance_finalize_failed",
            WorkerEvent::AcceptanceFinalized(_) => "acceptance_finalized",
            WorkerEvent::WorktreeCleanupFailed(_) => "worktree_cleanup_failed",
            WorkerEvent::WslMountWarning(_) => "wsl_mount_warning",
        }
    }
}

/// One event envelope: the unit `panel-hub` deduplicates by `(worker_id, seq_id)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerEventEnvelope {
    /// Monotonic per-Worker sequence, assigned before the event is persisted locally.
    /// A retried upload reuses the same `seq_id`, which is what makes ingestion idempotent.
    pub seq_id: u64,
    /// The Worker that emitted the event.
    pub worker_id: String,
    /// When the Worker observed the event, in Unix milliseconds.
    pub emitted_at_ms: i64,
    /// The event itself.
    pub event: WorkerEvent,
}

/// One upload batch: the Worker's pending events plus the commands it has retired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerEventBatch {
    /// The Worker uploading the batch.
    pub worker_id: String,
    /// `cmd_id`s the Worker has fully handled; the Hub may retire them from its outbox.
    pub ack_cmd_ids: Vec<String>,
    /// Events in ascending `seq_id` order.
    pub events: Vec<WorkerEventEnvelope>,
}

impl WorkerEventBatch {
    /// The highest `seq_id` the batch carries, or `None` when it is empty.
    ///
    /// The Hub advances `last_ack_seq_id` to this value, which is what makes an overlapping
    /// retry batch (`[1, 2, 3]` then `[2, 3, 4]`) advance to `4` without re-applying `2` and `3`.
    pub fn highest_seq_id(&self) -> Option<u64> {
        self.events.iter().map(|event| event.seq_id).max()
    }
}

/// The Hub's answer to one [`WorkerEventBatch`] upload (`POST /api/v1/worker/events`).
///
/// This is the *only* definition of that response on the wire: `panel-hub` renders it and
/// `panel-worker` consumes it, so the two sides cannot drift into two hand-written envelopes
/// (`GLOSSARY.md`: `panel-protocol` is the single source of truth for wire contracts).
///
/// `applied_seq_ids` and `ignored_seq_ids` make idempotency observable from the wire: an
/// overlapping retry reports the duplicates it dropped instead of applying them twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsAccepted {
    /// The Worker that uploaded the batch.
    pub worker_id: String,
    /// Highest `seq_id` the Hub now considers ingested; the Worker may prune up to here.
    pub last_accepted_seq_id: u64,
    /// The events this batch applied, in ascending `seq_id` order.
    #[serde(default)]
    pub applied_seq_ids: Vec<u64>,
    /// The events this batch silently dropped because a previous batch already applied them.
    #[serde(default)]
    pub ignored_seq_ids: Vec<u64>,
    /// The commands this batch retired from the outbox.
    #[serde(default)]
    pub acked_cmd_ids: Vec<String>,
}

/// A baseline scan finished; the facts are ready for Stage 1 and Stage 2 reuse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BaselineScannedEvent {
    /// The `<REPO_ROOT>`-normalized baseline facts.
    pub facts: RepoBaselineFacts,
}

/// Stage 2.1 output: the requirement-specific facts and the Worker's own proposal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2ExploreCompletedEvent {
    /// The requirement explored.
    pub brief_id: String,
    /// 1-based Stage 2 round explored.
    pub proposal_round: u32,
    /// The sanitized facts Stage 2.2 sends to `solution-mcp`.
    pub repo_facts: SanitizedRepoFacts,
    /// The Worker's own proposal, authored with full access to the source tree.
    pub worker_proposal: ProposalBody,
    /// Optional `/grill-with-docs` questions for the Commander before proceeding to MCP.
    #[serde(default)]
    pub grill_questions: Vec<OpenQuestion>,
    /// Additional `<REPO_ROOT>/...` file paths exposed during this exploration round.
    #[serde(default)]
    pub exposed_files: Vec<String>,
    /// Optional `/grill-with-docs` domain doc updates (`GLOSSARY.md` + `docs/adr/`).
    #[serde(default)]
    pub domain_doc_draft: Option<DomainDocDraft>,
}

/// Stage 2 (`ADR-0020`): one conversational `/grill-with-docs` turn finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2GrillTurnCompletedEvent {
    /// The requirement explored.
    pub brief_id: String,
    /// 1-based Stage 2 round.
    pub proposal_round: u32,
    /// 1-based turn index of this assistant reply.
    pub turn_index: u32,
    /// Raw Markdown reply emitted by the persistent `Stage2GrillSession`.
    pub assistant_message: String,
    /// `<REPO_ROOT>`-relative paths rolled back by the Worker after this turn, if any.
    #[serde(default)]
    pub rolled_back_paths: Vec<String>,
}

/// Stage 2 (`ADR-0020`): wrap-up finished, domain docs were committed, and `spec.md` + `issues/*.md`
/// are ready for read-only review at `WaitDecision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2WrapUpCompletedEvent {
    /// The requirement wrapped up.
    pub brief_id: String,
    /// 1-based Stage 2 round.
    pub proposal_round: u32,
    /// The read-only snapshot presented at `WaitDecision`.
    pub snapshot: Stage2SpecSnapshot,
}

/// Stage 2.3 output: the complete, bias-checked decision package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2CompareCompletedEvent {
    /// The requirement compared.
    pub brief_id: String,
    /// 1-based Stage 2 round compared.
    pub proposal_round: u32,
    /// The report the Hub validates before moving to `WaitDecision`.
    pub report: ComparisonReport,
}

/// A Stage 2 session could not finish; the Commander must choose retry or degrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2FailedEvent {
    /// The requirement that failed.
    pub brief_id: String,
    /// 1-based Stage 2 round that failed.
    pub proposal_round: u32,
    /// The sub-state the round is left in.
    pub substate: Stage2SubState,
    /// Sanitized failure summary.
    pub error: String,
}

/// A ticket changed lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TicketStatusChangedEvent {
    /// The requirement that owns this ticket, so two concurrent briefs declaring the same
    /// `ticket_id` never share a row (`docs/adr/0011-…`). Absent from a Worker built before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// The ticket that moved.
    pub ticket_id: String,
    /// The state it left.
    pub from: TicketStatus,
    /// The state it entered.
    pub to: TicketStatus,
    /// Verification evidence, when the transition ran a verification phase.
    pub verify_report: Option<VerifyReport>,
    /// How many Phase A/B repair rounds the Worker has spent on this ticket so far.
    ///
    /// Present on a repair edge (`VerifyingTicket → Running`, `MergingIntegration → Running`), which
    /// is the only moment a repair actually happens; absent elsewhere, so a report that carries no
    /// repair can never reset the count the Hub already records (`tickets.retry_count`).
    #[serde(default)]
    pub repair_count: Option<u32>,
}

/// Phase B is green: the integration branch advanced past this ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TicketSucceededEvent {
    /// The requirement that owns this ticket (`docs/adr/0011-…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// The ticket that succeeded.
    pub ticket_id: String,
    /// The integration commit the ticket landed as.
    pub integration_commit_sha: String,
    /// The Phase B evidence the sign-off package will carry.
    pub verify_report: VerifyReport,
}

/// A ticket cannot proceed: the retry budget is exhausted or the work was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TicketFailedEvent {
    /// The requirement that owns this ticket (`docs/adr/0011-…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// The ticket that failed.
    pub ticket_id: String,
    /// Sanitized failure summary.
    pub reason: String,
}

/// Stage 2->3 pre-flight found unrelated dirty files in `repo_root` and paused for Commander choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PreFlightDirtyTreeEvent {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement whose pre-flight check paused.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`.
    pub integration_branch: String,
    /// Target branch.
    pub target_branch: String,
    /// Sanitized `<REPO_ROOT>`-relative paths of unrelated dirty files.
    pub dirty_paths: Vec<String>,
    /// Human-readable summary of the dirty state.
    pub summary: String,
}

/// A read-only `SpecQuery` `pi` session finished answering the Commander's question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SpecQueryAnsweredEvent {
    /// Owning project identifier.
    pub project_id: String,
    /// The sanitized query result.
    pub result: SpecQueryResult,
}

/// Incremental projection of `.pi/matt-implement/<brief_id>/ledger.md` and `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImplementFlowLedgerUpdatedEvent {
    /// Owning project identifier.
    pub project_id: String,
    /// Current sanitized ledger snapshot.
    pub snapshot: ImplementFlowLedgerSnapshot,
}

/// Session-mode `/pi-matt-implement-flow` reached `state: complete` (`final: ready`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImplementFlowCompletedEvent {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement that completed Stage 3.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`.
    pub integration_branch: String,
    /// Head commit SHA reached on `integration_branch`.
    pub head_commit_sha: String,
    /// Final ledger snapshot at completion.
    pub snapshot: ImplementFlowLedgerSnapshot,
}

/// Session-mode `/pi-matt-implement-flow` crashed or exited with an unexpected failure (`ADR-0017`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImplementFlowFailedEvent {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement whose Stage 3 session failed.
    pub brief_id: String,
    /// `panel/<brief_id>/integration`.
    pub integration_branch: String,
    /// Sanitized failure diagnostic.
    pub error: String,
}

/// A Stage 3 or unmanaged agent asks a structured question that only the Commander can answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanDecisionRequestedEvent {
    /// The session asking.
    pub session_id: String,
    /// The Worker's local ask id for that session's `/ipc/v1/human/ask`, echoed back in the
    /// `AttentionResolution` so the answer reaches the ask that is waiting.
    ///
    /// `#[serde(default)]` for the deploy order: a Worker built before this field existed omits it,
    /// and one missing correlation key must not make the whole `WorkerEventBatch` undeserialisable
    /// (its WAL queue would retry a poison batch forever). An absent id deserialises as `""`, which
    /// the Hub reads as "no ask id" — the same session-only identity a `Tier2ApprovalGate` carries
    /// (`docs/adr/0006-decisions-are-delivered-by-the-ask-identity.md`).
    #[serde(default)]
    pub ask_id: String,
    /// Owning project identifier (`project_id` or `anon:<worker_id>`), when resolved by Worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The requirement that owns this ticket, so the answer is addressed to the right brief
    /// (`docs/adr/0011-…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// The ticket the session is implementing (empty string for unmanaged asks).
    pub ticket_id: String,
    /// Runtime of the asking unmanaged session (`pi`, `opencode`, `antigravity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized working directory of the asking unmanaged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// Sanitized human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// The question.
    pub question: String,
    /// The answers offered.
    pub options: Vec<String>,
    /// The answer the agent recommends.
    pub recommended_option: String,
    /// Repository context the Commander needs to decide.
    pub context: String,
}

/// An unmanaged agent emitted a non-blocking notification (`notify_human`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedNotificationRequestedEvent {
    /// Stable notification identifier generated by the Worker.
    pub notification_id: String,
    /// The unmanaged session notifying.
    pub session_id: String,
    /// Resolved project identifier (`project_id` or `anon:<worker_id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Runtime of the unmanaged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// Sanitized human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// Short notification title.
    pub title: String,
    /// Notification body.
    pub message: String,
    /// Observation timestamp in Unix milliseconds.
    pub reported_at_ms: i64,
}

/// An unmanaged agent finished a turn >= `idle_notify_min_turn_secs` and entered `Idle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedInteractiveIdleReportedEvent {
    /// The unmanaged session that entered `Idle`.
    pub session_id: String,
    /// Resolved project identifier (`project_id` or `anon:<worker_id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Runtime of the unmanaged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// Sanitized human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// Duration of the completed turn in milliseconds.
    pub last_turn_duration_ms: u64,
    /// Sanitized turn summary, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_summary: Option<String>,
    /// Observation timestamp in Unix milliseconds.
    pub reported_at_ms: i64,
}

/// An unmanaged agent has a single tool running past `long_tool_threshold_secs` while its PID is alive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedLongToolDetectedEvent {
    /// The unmanaged session executing the long tool.
    pub session_id: String,
    /// Resolved project identifier (`project_id` or `anon:<worker_id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Runtime of the unmanaged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// Sanitized human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// Name of the active tool.
    pub tool_name: String,
    /// Optional tool call identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Start timestamp of the tool invocation in Unix milliseconds.
    pub tool_started_at_ms: i64,
    /// Elapsed tool duration in seconds at detection time.
    pub elapsed_secs: u64,
    /// Detection timestamp in Unix milliseconds.
    pub detected_at_ms: i64,
}

/// An active tool on an unmanaged agent finished (or was replaced).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedToolCompletedEvent {
    /// The unmanaged session whose tool completed.
    pub session_id: String,
    /// Optional tool call identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Optional tool name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Completion timestamp in Unix milliseconds.
    pub completed_at_ms: i64,
}

/// An unmanaged agent process vanished without graceful shutdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedUnexpectedStopDetectedEvent {
    /// The unmanaged session whose process vanished.
    pub session_id: String,
    /// Resolved project identifier (`project_id` or `anon:<worker_id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Runtime of the unmanaged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// Sanitized human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// Open ask id that was superseded by the crash, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_ask_id: Option<String>,
    /// Question text of the superseded open ask, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_question: Option<String>,
    /// Detection timestamp in Unix milliseconds.
    pub detected_at_ms: i64,
}

/// Stage 4 evidence is ready; a `Stage4SignOff` card is created from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptanceBundleReadyEvent {
    /// The sanitized sign-off package.
    pub bundle: AcceptanceBundle,
}

/// Periodic agent-session telemetry, for managed and unmanaged sessions alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentHeartbeatEvent {
    /// The session reporting.
    pub session_id: String,
    /// True when the session was spawned by `panel-worker`, false for a manual terminal run.
    pub managed: bool,
    /// Runtime of the unmanaged session (`pi`, `opencode`, `antigravity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// The session's run state.
    pub state: AgentRunState,
    /// The tool the agent is currently executing, when it is inside one.
    pub active_tool: Option<String>,
    /// Start timestamp (Unix ms) of the active tool invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_started_at_ms: Option<i64>,
    /// The `<REPO_ROOT>`- or `<HOME>`-normalized directory the session runs in, when the Worker knows it.
    ///
    /// This is what lets the Fleet Monitor spell `Unmanaged · Terminal <cwd>` (`docs/adr/0008`
    /// §5). Absent for a managed session, whose worktree is already implied by its ticket, and for
    /// a Worker built before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Sanitized human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// Observation timestamp in Unix milliseconds.
    pub reported_at_ms: i64,
}

/// A session ended, so the Fleet Monitor can drop it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionEndedEvent {
    /// The session that ended.
    pub session_id: String,
    /// True when the session was spawned by `panel-worker`.
    pub managed: bool,
    /// The state it ended in.
    pub final_state: AgentRunState,
}

/// One project a multi-project Worker runs, as it declares itself to the Hub.
///
/// The descriptor is sanitized **by construction**: it carries the Hub's own `project_id`, a
/// display name and the branch acceptance lands on. There is deliberately no field able to
/// transport the Worker's local `repo_root` or any other filesystem path — the Hub learns which
/// projects exist without ever learning where they live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerProjectDescriptor {
    /// The Hub's project identifier the Worker is bound to.
    pub project_id: String,
    /// Human-facing project name, as the Commander configured it.
    pub name: String,
    /// The local branch Stage 4 lands on unless the Commander says otherwise.
    pub default_target_branch: String,
    /// True when this descriptor represents a Worker's `AnonymousProject` (`anon:<worker_id>`).
    #[serde(default)]
    pub is_anonymous: bool,
}

/// The projects a Worker runs, reported on startup and whenever its configuration changes.
///
/// This is the auto-registration half of multi-project support: a Worker started against a
/// `worker.toml` declares every project in it, so the Hub needs no manual binding step and no
/// knowledge of the Worker's disk layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectSyncEvent {
    /// Every project the Worker currently runs, in configuration order.
    pub projects: Vec<WorkerProjectDescriptor>,
}

/// Stage 4 could not land the accepted requirement, so nothing was changed.
///
/// The Worker fails closed when landing the integration commit would conflict with the target
/// branch: an already-signed-off branch is never rewritten or silently overwritten
/// (`docs/adr/0011-…`). The Hub opens a recovery card from this diagnostic and lets the Commander
/// resolve with the conflict agent, retry after a manual resolution, or `accept_and_tag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptanceFinalizeFailedEvent {
    /// The requirement that could not be finished.
    pub brief_id: String,
    /// The branch the integration commit was to land on.
    pub target_branch: String,
    /// The integration commit that could not be landed, unchanged.
    pub head_commit_sha: String,
    /// Sanitized conflict diagnostic, naming the paths that conflicted.
    pub reason: String,
    /// Sanitized `<REPO_ROOT>`-relative conflicted paths, when the failure was a Git merge
    /// conflict (ticket 03). Empty for non-conflict failures; `#[serde(default)]` keeps the
    /// deploy order — an older Worker that embeds the list only in `reason` still deserialises.
    #[serde(default)]
    pub conflict_files: Vec<String>,
}

/// Stage 4 finalization succeeded (`LocalMerge` or `TagArchive`), authorizing Hub auto-archive (`ADR-0024`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptanceFinalizedEvent {
    /// Owning project identifier.
    pub project_id: String,
    /// The accepted requirement.
    pub brief_id: String,
    /// How acceptance was finalized (`local_merge` or `tag_archive`).
    pub mode: FinalizeAcceptanceMode,
    /// Finalized commit SHA.
    pub commit_sha: String,
    /// Target branch merged into (for `local_merge`), if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    /// Tag created (for `tag_archive`), if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

/// Residual worktree paths or managed branches could not be removed after forced cleanup (`ADR-0024`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeCleanupFailedEvent {
    /// Owning project identifier.
    pub project_id: String,
    /// Associated brief identifier, when the failed targets belong to one brief.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// Sanitized residual paths (including `.stale-*` directories) still present on disk.
    pub failed_paths: Vec<String>,
    /// Residual managed or subagent branch names that could not be deleted.
    #[serde(default)]
    pub failed_branches: Vec<String>,
    /// Sanitized summary of the underlying OS/Git cleanup failure.
    pub reason: String,
}

/// The Worker's repository sits on a WSL `/mnt/<drive>` 9p mount, where Git cannot lock reliably.
///
/// The fields are the ones `panel-worker`'s local detector already produces, plus the detection
/// timestamp the Hub and the console need; the console renders this as its banner
/// (`docs/adr/0008` §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WslMountWarningEvent {
    /// Stable warning code, e.g. `wsl_mnt_9p_path`.
    pub code: String,
    /// The `<REPO_ROOT>`-normalized path that triggered the warning.
    pub repo_path: String,
    /// The mount root the path lives under, e.g. `/mnt/c`.
    pub mount_root: String,
    /// The single-letter Windows drive the mount root names.
    pub drive_letter: String,
    /// True when `/proc/version` identifies a WSL kernel, i.e. this really is the 9p path.
    pub wsl_kernel: bool,
    /// Human-readable description of the performance and locking risk.
    pub message: String,
    /// What the Commander should do about it.
    pub remediation: String,
    /// When the Worker detected the mount, in Unix milliseconds.
    pub detected_at_ms: i64,
}

// ---------------------------------------------------------------------------
// Reconcile
// ---------------------------------------------------------------------------

/// What kind of session a Worker is actually running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    /// Managed Stage 2.1 or 2.3 exploration session, bound to `(brief_id, proposal_round)`.
    ManagedStage2,
    /// Managed Stage 3 `/pi-matt-implement-flow` orchestrator session, bound to `brief_id`.
    ManagedImplementFlow,
    /// Managed Stage 3 ticket session, bound to a `ticket_id`.
    ManagedTicket,
    /// Interactive terminal `pi` session the developer started manually.
    Unmanaged,
}

/// One session the Worker is running, as reported in a [`ReconcileSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActiveSessionReport {
    /// The `PANEL_SESSION_ID` of the running session.
    pub session_id: String,
    /// What the session is bound to.
    pub scope: SessionScope,
    /// The requirement it belongs to, when stage-scoped.
    pub brief_id: Option<String>,
    /// The Stage 2 round it belongs to, when stage-scoped.
    pub proposal_round: Option<u32>,
    /// The ticket it implements, when ticket-scoped.
    pub ticket_id: Option<String>,
    /// The session's run state.
    pub state: AgentRunState,
    /// When the session started, in Unix milliseconds.
    pub started_at_ms: i64,
}

/// The Worker's truth about live sessions, sent on startup and on every reconnect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReconcileSnapshot {
    /// The Worker reporting.
    pub worker_id: String,
    /// Highest `seq_id` the Worker has persisted locally, including not-yet-acknowledged events.
    pub reported_seq_id: u64,
    /// Highest `seq_id` the Hub had acknowledged at the last successful upload.
    pub last_ack_seq_id: u64,
    /// Every session the Worker is actually running right now.
    pub active_sessions: Vec<ActiveSessionReport>,
    /// Stage 3 briefs whose on-disk `/pi-matt-implement` ledger the Worker judges **sealed**
    /// (`state: complete` + every ticket row `done`) with no live orchestrator session. The
    /// Worker's restart reconcile auto-completes these — it re-emits `ImplementFlowCompleted`
    /// and the Stage 4 offer without respawning a session — so the Hub must not open the
    /// `Stage 3 需要故障恢复` recovery card for them. Workers older than this field simply omit
    /// it (serde default), which keeps the card path.
    #[serde(default)]
    pub implement_flow_sealed_briefs: Vec<String>,
    /// When the snapshot was taken, in Unix milliseconds.
    pub reported_at_ms: i64,
}

/// The Hub's answer to a [`ReconcileSnapshot`]: what to abort, what to keep waiting on, what to
/// re-queue. Every id here is derived from the snapshot plus the Hub outbox, never from timing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReconcileDirective {
    /// The Worker the directive is addressed to.
    pub worker_id: String,
    /// Sessions running on the Worker that the Hub no longer expects: abort them.
    pub abort_session_ids: Vec<String>,
    /// In-flight commands whose session is alive: keep waiting, do not re-dispatch.
    pub keep_waiting_cmd_ids: Vec<String>,
    /// Commands the Hub lost confidence in: re-queue them for the next poll.
    pub reenqueue_commands: Vec<HubCommandEnvelope>,
    /// The Hub's own `last_ack_seq_id` for this Worker, so the two sides can see a divergence.
    ///
    /// `None` only for a Worker the Hub has never registered. A Worker that reports a *higher*
    /// `reported_seq_id` than this still has events the Hub has not ingested, so it re-sends them;
    /// a Worker that reports a *lower* `last_ack_seq_id` has lost local state the Hub has already
    /// applied, and must not renumber below it.
    #[serde(default)]
    pub last_ack_seq_id: Option<u64>,
    /// Ingested events the Hub still owes a state-machine effect, in `seq_id` order.
    ///
    /// The Hub replays them itself before answering, so in a healthy reconcile this is empty; it is
    /// reported because it is the Hub's own measure of "acked but not yet applied" and the whole
    /// point of the applied-event ledger is that this number is observable.
    #[serde(default)]
    pub replayed_seq_ids: Vec<u64>,
    /// Per-project unarchived `brief_id` allowlist (`archived_at_ms IS NULL`) for bound projects.
    /// Keys present in the map authorize `panel-worker` to sweep any unretained managed `<brief_id>-*`
    /// worktrees under `<worktrees_dir>/<project_id>/`.
    #[serde(default)]
    pub retained_briefs_by_project: std::collections::BTreeMap<String, Vec<String>>,
    /// When the Hub made the decision, in Unix milliseconds.
    pub decided_at_ms: i64,
}

// ---------------------------------------------------------------------------
// `solution-mcp` tool schemas
// ---------------------------------------------------------------------------

/// MCP tool name of the blind external proposal request.
pub const SUBMIT_SOLUTION_TOOL: &str = "submit_solution";

/// MCP tool name of the async job status query.
pub const GET_SOLUTION_STATUS_TOOL: &str = "get_solution_status";

/// MCP tool name of the round-plus-one refinement request.
pub const REFINE_SOLUTION_TOOL: &str = "refine_solution";

/// Arguments of `submit_solution`.
///
/// This is the blind-proposal boundary: it carries the brief, the sanitized repository facts,
/// and sanitized `/grill-with-docs` `clarified_constraints`, and nothing else. There is
/// deliberately no field able to transport a `ProposalBody` — combined with
/// `deny_unknown_fields`, a client cannot smuggle a `worker_proposal` in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitSolutionArgs {
    /// The frozen Stage 1 output.
    pub brief: RequirementBrief,
    /// The Stage 2.1 facts extracted for this requirement.
    pub repo_facts: SanitizedRepoFacts,
    /// Sanitized `/grill-with-docs` Q&A conclusions and Commander notes (`ADR-0017`).
    #[serde(default)]
    pub clarified_constraints: Vec<String>,
}

/// Result of `submit_solution`: the job is queued, never awaited inline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubmitSolutionResult {
    /// Identifier of the queued job.
    pub task_id: String,
    /// The job's state at submission time, always `queued`.
    pub status: McpJobStatus,
}

/// Arguments of `get_solution_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetSolutionStatusArgs {
    /// The job being polled.
    pub task_id: String,
}

/// Result of `get_solution_status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GetSolutionStatusResult {
    /// The job being reported on.
    pub task_id: String,
    /// Its live state.
    pub status: McpJobStatus,
    /// The validated proposal, once the job succeeded.
    pub proposal: Option<ProposalBody>,
    /// The structured diagnostic, when the job failed.
    pub error: Option<String>,
}

/// Arguments of `refine_solution`: the same requirement, one round further, with human feedback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefineSolutionArgs {
    /// The job whose brief and facts are re-used for the new round.
    pub previous_task_id: String,
    /// What the Commander wants different this round.
    pub human_feedback: String,
    /// `<REPO_ROOT>/...` constraints the new proposal must respect, as established by Stage 2.3.
    pub conflict_constraints: Vec<String>,
}

/// Result of `refine_solution`: a fresh job id, exactly like [`SubmitSolutionResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RefineSolutionResult {
    /// Identifier of the queued refinement job.
    pub task_id: String,
    /// The job's state at submission time, always `queued`.
    pub status: McpJobStatus,
}

/// The lifecycle of one `solution-mcp` job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum McpJobStatus {
    /// Accepted and waiting for a backend slot.
    Queued,
    /// A backend is generating the proposal.
    Running,
    /// The proposal passed `ProposalBody` validation.
    Succeeded,
    /// The job failed or timed out; `error` explains it.
    Failed,
}

/// The three `solution-mcp` tool contracts, so `panel-hub` and the MCP server derive their
/// request/response shapes from one place.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolSchemas {
    /// JSON Schema of [`SubmitSolutionArgs`].
    pub submit_solution_args: Schema,
    /// JSON Schema of [`GetSolutionStatusArgs`].
    pub get_solution_status_args: Schema,
    /// JSON Schema of [`GetSolutionStatusResult`].
    pub get_solution_status_result: Schema,
    /// JSON Schema of [`RefineSolutionArgs`].
    pub refine_solution_args: Schema,
}

/// The JSON Schema of [`ProposalBody`], rendered as one compact JSON document.
///
/// `solution-mcp`'s `AgyCliBackend` passes this string straight to `agy --json-schema`
/// (`docs/adr/0012-…`), so the CLI's contract is the same Rust type the Worker and the Hub
/// validate against: no second schema, no extra crate dependency on `schemars`, no drift.
///
/// # Panics
///
/// Panics only if `schemars` renders a schema `serde_json` cannot serialise, which the
/// crate-wide `export_schemas` artifacts already prove cannot happen.
pub fn proposal_body_schema_json() -> String {
    serde_json::to_string(&schema_for!(ProposalBody))
        .expect("a rendered ProposalBody schema is serialisable JSON")
}

impl McpToolSchemas {
    /// MCP tool name of `submit_solution`.
    pub const SUBMIT_SOLUTION: &'static str = SUBMIT_SOLUTION_TOOL;
    /// MCP tool name of `get_solution_status`.
    pub const GET_SOLUTION_STATUS: &'static str = GET_SOLUTION_STATUS_TOOL;
    /// MCP tool name of `refine_solution`.
    pub const REFINE_SOLUTION: &'static str = REFINE_SOLUTION_TOOL;

    /// Builds the schemas from the derives, so they cannot drift from the Rust types.
    pub fn current() -> Self {
        Self {
            submit_solution_args: schema_for!(SubmitSolutionArgs),
            get_solution_status_args: schema_for!(GetSolutionStatusArgs),
            get_solution_status_result: schema_for!(GetSolutionStatusResult),
            refine_solution_args: schema_for!(RefineSolutionArgs),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        AcceptanceBundle, ComparisonReport, ContractChange, ContractDiffSummary, EstimatedScope,
        FileDiffSummary, ProposalBody, RepoBaselineFacts, RequirementBrief, SanitizedRepoFacts,
        ScopeComplexity, TicketDAGDraft, TicketDraftItem, VerifyCmdResult, VerifyPhase,
        VerifyReport, STAGE2_SCHEMA_VERSION,
    };
    use crate::state::{AgentRunState, Stage2SubState, TicketStatus};
    use crate::validation::REPO_ROOT_PREFIX;
    use serde::de::DeserializeOwned;
    use serde::Serialize;
    use std::fmt::Debug;

    /// The committed artifacts are the cross-language contract, so conformance is checked against
    /// the files themselves rather than against a freshly derived schema.
    const HUB_COMMAND_ENVELOPE_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/HubCommandEnvelope.schema.json"
    ));
    const HUB_COMMAND_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/HubCommand.schema.json"
    ));
    const WORKER_EVENT_ENVELOPE_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/WorkerEventEnvelope.schema.json"
    ));
    const WORKER_EVENT_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/WorkerEvent.schema.json"
    ));
    const WORKER_EVENT_BATCH_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/WorkerEventBatch.schema.json"
    ));
    const RECONCILE_SNAPSHOT_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/ReconcileSnapshot.schema.json"
    ));
    const RECONCILE_DIRECTIVE_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/ReconcileDirective.schema.json"
    ));
    const SUBMIT_SOLUTION_ARGS_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/SubmitSolutionArgs.schema.json"
    ));
    const GET_SOLUTION_STATUS_ARGS_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/GetSolutionStatusArgs.schema.json"
    ));
    const GET_SOLUTION_STATUS_RESULT_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/GetSolutionStatusResult.schema.json"
    ));
    const REFINE_SOLUTION_ARGS_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/RefineSolutionArgs.schema.json"
    ));

    /// Asserts an instance validates against a committed Draft 2020-12 schema.
    fn assert_conforms(schema: &str, instance: &serde_json::Value, what: &str) {
        let schema: serde_json::Value =
            serde_json::from_str(schema).expect("the committed schema is JSON");
        let validator = jsonschema::validator_for(&schema)
            .unwrap_or_else(|error| panic!("{what}: the committed schema compiles: {error}"));

        let failures: Vec<String> = validator
            .iter_errors(instance)
            .map(|error| format!("{error} (at {})", error.instance_path()))
            .collect();

        assert!(
            failures.is_empty(),
            "{what} does not conform to its committed JSON Schema: {failures:#?}\ninstance: {instance}"
        );
    }

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let json = serde_json::to_string(value).expect("serialize to JSON");
        let back: T = serde_json::from_str(&json).expect("deserialize from JSON");
        assert_eq!(&back, value, "round-trip must preserve equality");
        serde_json::to_value(value).expect("serialize to JSON value")
    }

    fn sample_brief() -> RequirementBrief {
        RequirementBrief {
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            title: "Panel protocol foundation".to_string(),
            goal: "ship the shared contract crate".to_string(),
            target_modules: vec!["<REPO_ROOT>/crates/panel-protocol".to_string()],
            constraints: vec!["zero async runtime".to_string()],
            fast_track: false,
            created_at_ms: 1_732_000_000_000,
        }
    }

    fn sample_repo_facts() -> SanitizedRepoFacts {
        SanitizedRepoFacts {
            brief_id: "brief-42".to_string(),
            head_commit_sha: "c41031e".to_string(),
            public_contracts: vec![],
            constraints_and_debt: vec!["no tokio, no reqwest, no sqlx".to_string()],
        }
    }

    fn sample_proposal() -> ProposalBody {
        ProposalBody {
            understanding: "Stage 2 must produce a validated ticket DAG.".to_string(),
            architecture_changes: vec!["split state guards out of the domain payloads".to_string()],
            interface_and_data_flow: "hub -> worker -> local_ipc".to_string(),
            ux_or_interaction_design: "Spec Studio shows steelman strengths first".to_string(),
            assumptions: vec![],
            risks_and_mitigations: vec![],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Small,
                modules_touched: vec!["<REPO_ROOT>/crates/panel-protocol".to_string()],
                estimated_ticket_count: 1,
            },
        }
    }

    fn sample_dag() -> TicketDAGDraft {
        TicketDAGDraft {
            brief_id: "brief-42".to_string(),
            tickets: vec![TicketDraftItem {
                ticket_id: "T1".to_string(),
                title: "wire envelopes".to_string(),
                objective: "own the Hub and Worker envelopes".to_string(),
                depends_on: vec![],
                owned_paths: vec!["crates/panel-protocol/src/wire.rs".to_string()],
                shared_readonly_paths: vec!["GLOSSARY.md".to_string()],
                verify_cmds: vec!["cargo test -p panel-protocol wire::".to_string()],
                acceptance_criteria: vec!["every directive is tagged".to_string()],
            }],
        }
    }

    fn sample_report() -> ComparisonReport {
        ComparisonReport {
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 1,
            parent_round: None,
            head_commit_sha: "c41031e".to_string(),
            fast_track: false,
            degraded_single_proposal: false,
            worker_proposal: sample_proposal(),
            mcp_proposal: Some(sample_proposal()),
            reality_checks: vec![],
            mcp_steelman_strengths: vec!["explicit schema versioning".to_string()],
            adopted_from_mcp: vec![],
            rejected_from_mcp: vec![],
            synthesized_proposal: sample_proposal(),
            execution_plan: sample_dag(),
            open_questions: vec![],
            domain_doc_draft: None,
        }
    }

    fn sample_verify_report(phase: VerifyPhase) -> VerifyReport {
        VerifyReport {
            ticket_id: Some("T1".to_string()),
            phase,
            results: vec![VerifyCmdResult {
                command: "cargo test -p panel-protocol".to_string(),
                exit_code: 0,
                duration_ms: 1_240,
                log_tail: "test result: ok".to_string(),
            }],
            passed: true,
            ran_at_ms: 1_732_000_000_000,
        }
    }

    fn sample_acceptance_bundle() -> AcceptanceBundle {
        AcceptanceBundle {
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            head_commit_sha: "c41031e".to_string(),
            integration_branch: "panel/brief-42/integration".to_string(),
            file_diffs: vec![FileDiffSummary {
                path: "crates/panel-protocol/src/wire.rs".to_string(),
                additions: 320,
                deletions: 0,
            }],
            contract_diffs: vec![ContractDiffSummary {
                path: "crates/panel-protocol/src/wire.rs".to_string(),
                item_path: "panel_protocol::wire::HubCommand".to_string(),
                change: ContractChange::Added,
                before_signature: None,
                after_signature: Some("pub enum HubCommand { .. }".to_string()),
            }],
            ticket_reports: vec![sample_verify_report(VerifyPhase::PhaseA)],
            global_verify_report: VerifyReport {
                ticket_id: None,
                ..sample_verify_report(VerifyPhase::GlobalAcceptance)
            },
            previous_head_commit_sha: None,
            head_change_files: Vec::new(),
            generated_at_ms: 1_732_000_000_000,
        }
    }

    fn sample_abort_session() -> AbortSessionCommand {
        AbortSessionCommand {
            session_id: "sess-9".to_string(),
            reason: "superseded by round 2".to_string(),
        }
    }

    fn sample_resolution() -> crate::domain::AttentionResolution {
        crate::domain::AttentionResolution {
            card_id: "card-9".to_string(),
            answer_to: None,
            tier2_approval: None,
            resolution_kind: crate::domain::AttentionResolutionKind::Resolved,
            chosen_option_id: Some("approve".to_string()),
            open_question_answers: vec![],
            note: "approved in Quick Batch".to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 1_732_000_100_000,
        }
    }

    fn sample_dispatch_implement_flow() -> DispatchImplementFlowCommand {
        DispatchImplementFlowCommand {
            brief_id: "brief-42".to_string(),
            spec_path: ".scratch/brief-42/spec.md".to_string(),
            integration_branch: "panel/brief-42/integration".to_string(),
            target_branch: "main".to_string(),
            resume: None,
        }
    }

    fn sample_ledger_snapshot() -> ImplementFlowLedgerSnapshot {
        ImplementFlowLedgerSnapshot {
            brief_id: "brief-42".to_string(),
            state: crate::domain::ImplementFlowRunState::Running,
            integration_branch: "panel/brief-42/integration".to_string(),
            final_review_status: Some("pending".to_string()),
            tickets: vec![],
            active_summary: "Running wave 1".to_string(),
            notes_excerpt: String::new(),
            acceptance_guide_excerpt: "## 模块：协议\n- [ ] 序列化往返正常\n".to_string(),
            acceptance_gate: None,
            updated_at_ms: 1_732_000_000_000,
        }
    }

    /// The `brief_id` a Stage 3 event carries, or `None` when it predates the field.
    fn event_brief_id(event: &WorkerEvent) -> Option<&str> {
        match event {
            WorkerEvent::TicketStatusChanged(event) => event.brief_id.as_deref(),
            WorkerEvent::TicketSucceeded(event) => event.brief_id.as_deref(),
            WorkerEvent::TicketFailed(event) => event.brief_id.as_deref(),
            WorkerEvent::HumanDecisionRequested(event) => event.brief_id.as_deref(),
            _ => None,
        }
    }

    /// Every `HubCommand` directive, paired with its wire tag.
    fn sample_commands() -> Vec<(&'static str, HubCommand)> {
        vec![
            (
                "scan_baseline",
                HubCommand::ScanBaseline(ScanBaselineCommand {
                    project_id: "project-7".to_string(),
                }),
            ),
            (
                "dispatch_explore",
                HubCommand::DispatchExplore(DispatchExploreCommand {
                    brief: sample_brief(),
                    proposal_round: 1,
                    head_commit_sha: "c41031e".to_string(),
                    grill_round: 1,
                    grill_ledger: None,
                }),
            ),
            (
                "dispatch_compare",
                HubCommand::DispatchCompare(DispatchCompareCommand {
                    brief: sample_brief(),
                    proposal_round: 1,
                    head_commit_sha: "c41031e".to_string(),
                    worker_proposal: sample_proposal(),
                    mcp_proposal: Some(sample_proposal()),
                    grill_ledger: None,
                    domain_doc_draft: None,
                }),
            ),
            (
                "run_spec_query",
                HubCommand::RunSpecQuery(RunSpecQueryCommand {
                    project_id: "project-7".to_string(),
                    query_id: "q-1".to_string(),
                    request: crate::domain::SpecQueryRequest {
                        brief_id: "brief-42".to_string(),
                        proposal_round: Some(1),
                        question: "Summarize the plan".to_string(),
                    },
                }),
            ),
            (
                "prepare_implement_flow_branch",
                HubCommand::PrepareImplementFlowBranch(PrepareImplementFlowBranchCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    target_branch: "main".to_string(),
                    execution_plan: sample_dag(),
                    resolution: None,
                    domain_doc_draft: None,
                    base_commit_sha: None,
                }),
            ),
            (
                "dispatch_implement_flow",
                HubCommand::DispatchImplementFlow(DispatchImplementFlowCommand {
                    resume: Some(sample_resolution()),
                    ..sample_dispatch_implement_flow()
                }),
            ),
            (
                "rework_stage4",
                HubCommand::ReworkStage4(ReworkStage4Command {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    spec_path: ".scratch/brief-42/spec.md".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    target_branch: "main".to_string(),
                    feedback: "Fix edge case".to_string(),
                }),
            ),
            (
                "reconcile_integration",
                HubCommand::ReconcileIntegration(ReconcileIntegrationCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    target_branch: "main".to_string(),
                    global_acceptance_cmds: vec!["cargo test".to_string()],
                    expected_previous_head: None,
                }),
            ),
            (
                "resolve_conflict_with_agent",
                HubCommand::ResolveConflictWithAgent(ResolveConflictWithAgentCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    target_branch: "main".to_string(),
                    global_acceptance_cmds: vec!["cargo test".to_string()],
                }),
            ),
            (
                "decision_reply",
                HubCommand::DecisionReply(DecisionReplyCommand {
                    resolutions: vec![sample_resolution()],
                }),
            ),
            (
                "abort_session",
                HubCommand::AbortSession(sample_abort_session()),
            ),
            (
                "inject_feedback",
                HubCommand::InjectFeedback(InjectFeedbackCommand {
                    session_id: "sess-9".to_string(),
                    message: "keep the schema_version field".to_string(),
                }),
            ),
            (
                "finalize_acceptance",
                HubCommand::FinalizeAcceptance(FinalizeAcceptanceCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    integration_commit_sha: "c41031e".to_string(),
                    target_branch: "main".to_string(),
                    mode: FinalizeAcceptanceMode::LocalMerge,
                }),
            ),
            (
                "cancel_brief",
                HubCommand::CancelBrief(CancelBriefCommand {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                }),
            ),
        ]
    }

    /// Every `WorkerEvent`, paired with its wire tag.
    fn sample_events() -> Vec<(&'static str, WorkerEvent)> {
        vec![
            (
                "baseline_scanned",
                WorkerEvent::BaselineScanned(BaselineScannedEvent {
                    facts: RepoBaselineFacts {
                        project_id: "project-7".to_string(),
                        head_commit_sha: "c41031e".to_string(),
                        tech_stack: vec!["rust".to_string()],
                        module_topology: vec![],
                        build_and_test_cmds: vec!["cargo test --workspace".to_string()],
                        health_findings: Vec::new(),
                        scanned_at_ms: 1_732_000_000_000,
                    },
                }),
            ),
            (
                "stage2_explore_completed",
                WorkerEvent::Stage2ExploreCompleted(Stage2ExploreCompletedEvent {
                    brief_id: "brief-42".to_string(),
                    proposal_round: 1,
                    repo_facts: sample_repo_facts(),
                    worker_proposal: sample_proposal(),
                    grill_questions: vec![],
                    exposed_files: vec![],
                    domain_doc_draft: None,
                }),
            ),
            (
                "stage2_compare_completed",
                WorkerEvent::Stage2CompareCompleted(Stage2CompareCompletedEvent {
                    brief_id: "brief-42".to_string(),
                    proposal_round: 1,
                    report: sample_report(),
                }),
            ),
            (
                "stage2_failed",
                WorkerEvent::Stage2Failed(Stage2FailedEvent {
                    brief_id: "brief-42".to_string(),
                    proposal_round: 1,
                    substate: Stage2SubState::FailedDegraded,
                    error: "solution-mcp exhausted its retry budget".to_string(),
                }),
            ),
            (
                "ticket_status_changed",
                WorkerEvent::TicketStatusChanged(TicketStatusChangedEvent {
                    brief_id: Some("brief-42".to_string()),
                    ticket_id: "T1".to_string(),
                    from: TicketStatus::Running,
                    to: TicketStatus::VerifyingTicket,
                    verify_report: None,
                    repair_count: None,
                }),
            ),
            (
                "ticket_succeeded",
                WorkerEvent::TicketSucceeded(TicketSucceededEvent {
                    brief_id: Some("brief-42".to_string()),
                    ticket_id: "T1".to_string(),
                    integration_commit_sha: "c41031e".to_string(),
                    verify_report: sample_verify_report(VerifyPhase::PhaseB),
                }),
            ),
            (
                "ticket_failed",
                WorkerEvent::TicketFailed(TicketFailedEvent {
                    brief_id: Some("brief-42".to_string()),
                    ticket_id: "T1".to_string(),
                    reason: "Phase B exhausted max_verify_retries".to_string(),
                }),
            ),
            (
                "pre_flight_dirty_tree",
                WorkerEvent::PreFlightDirtyTree(PreFlightDirtyTreeEvent {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    target_branch: "main".to_string(),
                    dirty_paths: vec!["<REPO_ROOT>/README.md".to_string()],
                    summary: "1 modified file".to_string(),
                }),
            ),
            (
                "spec_query_answered",
                WorkerEvent::SpecQueryAnswered(SpecQueryAnsweredEvent {
                    project_id: "project-7".to_string(),
                    result: crate::domain::SpecQueryResult {
                        query_id: "q-1".to_string(),
                        brief_id: "brief-42".to_string(),
                        question: "Summarize".to_string(),
                        answer: "Summary".to_string(),
                        cited_files: vec![],
                        answered_at_ms: 1_732_000_000_000,
                        error: None,
                    },
                }),
            ),
            (
                "implement_flow_ledger_updated",
                WorkerEvent::ImplementFlowLedgerUpdated(ImplementFlowLedgerUpdatedEvent {
                    project_id: "project-7".to_string(),
                    snapshot: sample_ledger_snapshot(),
                }),
            ),
            (
                "implement_flow_completed",
                WorkerEvent::ImplementFlowCompleted(ImplementFlowCompletedEvent {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    head_commit_sha: "c41031e".to_string(),
                    snapshot: sample_ledger_snapshot(),
                }),
            ),
            (
                "implement_flow_failed",
                WorkerEvent::ImplementFlowFailed(ImplementFlowFailedEvent {
                    project_id: "project-7".to_string(),
                    brief_id: "brief-42".to_string(),
                    integration_branch: "panel/brief-42/integration".to_string(),
                    error: "orchestrator exited unexpectedly with status 1".to_string(),
                }),
            ),
            (
                "human_decision_requested",
                WorkerEvent::HumanDecisionRequested(HumanDecisionRequestedEvent {
                    session_id: "sess-9".to_string(),
                    ask_id: "ask-000001".to_string(),
                    project_id: None,
                    brief_id: Some("brief-42".to_string()),
                    ticket_id: "T1".to_string(),
                    agent_kind: None,
                    session_cwd: None,
                    session_label: None,
                    question: "Should T2 reuse the existing glob helper?".to_string(),
                    options: vec!["reuse".to_string(), "extract".to_string()],
                    recommended_option: "reuse".to_string(),
                    context: "the helper already normalises both patterns".to_string(),
                }),
            ),
            (
                "acceptance_bundle_ready",
                WorkerEvent::AcceptanceBundleReady(AcceptanceBundleReadyEvent {
                    bundle: sample_acceptance_bundle(),
                }),
            ),
            (
                "agent_heartbeat",
                WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                    session_id: "sess-9".to_string(),
                    managed: true,
                    agent_kind: None,
                    state: AgentRunState::Running,
                    active_tool: Some("edit".to_string()),
                    tool_started_at_ms: None,
                    cwd: Some("<REPO_ROOT>".to_string()),
                    session_label: None,
                    reported_at_ms: 1_732_000_000_000,
                }),
            ),
            (
                "session_ended",
                WorkerEvent::SessionEnded(SessionEndedEvent {
                    session_id: "sess-9".to_string(),
                    managed: false,
                    final_state: AgentRunState::Completed,
                }),
            ),
            (
                "project_sync",
                WorkerEvent::ProjectSync(ProjectSyncEvent {
                    projects: vec![WorkerProjectDescriptor {
                        project_id: "project-7".to_string(),
                        name: "ADeck".to_string(),
                        default_target_branch: "main".to_string(),
                        is_anonymous: false,
                    }],
                }),
            ),
            (
                "acceptance_finalize_failed",
                WorkerEvent::AcceptanceFinalizeFailed(AcceptanceFinalizeFailedEvent {
                    brief_id: "brief-42".to_string(),
                    target_branch: "main".to_string(),
                    head_commit_sha: "c41031e".to_string(),
                    reason: "merge conflict in <REPO_ROOT>/crates/panel-protocol/src/wire.rs"
                        .to_string(),
                    conflict_files: vec!["crates/panel-protocol/src/wire.rs".to_string()],
                }),
            ),
            (
                "wsl_mount_warning",
                WorkerEvent::WslMountWarning(WslMountWarningEvent {
                    code: "wsl_mnt_9p_path".to_string(),
                    repo_path: "<REPO_ROOT>".to_string(),
                    mount_root: "/mnt/c".to_string(),
                    drive_letter: "c".to_string(),
                    wsl_kernel: true,
                    message: "a 9p mount cannot lock files reliably".to_string(),
                    remediation: "clone the repository inside the Linux filesystem".to_string(),
                    detected_at_ms: 1_732_000_000_000,
                }),
            ),
        ]
    }

    fn envelope(seq_id: u64, command: HubCommand) -> HubCommandEnvelope {
        HubCommandEnvelope {
            cmd_id: format!("cmd-{seq_id}"),
            worker_id: "work-wsl-01".to_string(),
            seq_id,
            issued_at_ms: 1_732_000_000_000 + seq_id as i64,
            command,
        }
    }

    fn event_envelope(seq_id: u64, event: WorkerEvent) -> WorkerEventEnvelope {
        WorkerEventEnvelope {
            seq_id,
            worker_id: "work-wsl-01".to_string(),
            emitted_at_ms: 1_732_000_000_000 + seq_id as i64,
            event,
        }
    }

    #[test]
    fn hub_command_envelope_tags_every_directive() {
        let commands = sample_commands();
        assert_eq!(
            commands.len(),
            14,
            "the control plane has fourteen directives"
        );

        let mut seen = Vec::new();
        for (expected_tag, command) in commands {
            assert_eq!(command.wire_kind(), expected_tag);
            let json = round_trip(&envelope(1, command));
            let tagged = &json["command"];

            assert_eq!(
                tagged["type"], expected_tag,
                "directive must carry its snake_case tag under `type`"
            );
            assert!(
                tagged["data"].is_object(),
                "directive payload must live under `data`"
            );
            assert_eq!(json["seq_id"], 1);
            assert_eq!(json["cmd_id"], "cmd-1");

            seen.push(
                tagged["type"]
                    .as_str()
                    .expect("tag is a string")
                    .to_string(),
            );
        }

        seen.sort();
        let mut expected: Vec<String> = vec![
            "scan_baseline",
            "dispatch_explore",
            "dispatch_compare",
            "run_spec_query",
            "prepare_implement_flow_branch",
            "dispatch_implement_flow",
            "rework_stage4",
            "reconcile_integration",
            "resolve_conflict_with_agent",
            "decision_reply",
            "abort_session",
            "finalize_acceptance",
            "inject_feedback",
            "cancel_brief",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        expected.sort();
        assert_eq!(seen, expected, "every directive appears exactly once");
    }

    #[test]
    fn abort_session_command_round_trips_its_reason() {
        let json = round_trip(&envelope(
            7,
            HubCommand::AbortSession(sample_abort_session()),
        ));
        assert_eq!(json["command"]["type"], "abort_session");
        assert_eq!(
            json["command"]["data"]["session_id"], "sess-9",
            "reconcile aborts target a session id"
        );
        assert_eq!(json["command"]["data"]["reason"], "superseded by round 2");
    }

    #[test]
    fn dispatch_compare_carries_both_proposals_and_omits_the_blind_one_in_fast_track() {
        let standard = HubCommand::DispatchCompare(DispatchCompareCommand {
            brief: sample_brief(),
            proposal_round: 2,
            head_commit_sha: "c41031e".to_string(),
            worker_proposal: sample_proposal(),
            mcp_proposal: Some(sample_proposal()),
            grill_ledger: None,
            domain_doc_draft: None,
        });
        let json = round_trip(&envelope(2, standard));
        assert!(json["command"]["data"]["mcp_proposal"].is_object());
        assert_eq!(json["command"]["data"]["proposal_round"], 2);

        let fast_track = HubCommand::DispatchCompare(DispatchCompareCommand {
            brief: sample_brief(),
            proposal_round: 3,
            head_commit_sha: "c41031e".to_string(),
            worker_proposal: sample_proposal(),
            mcp_proposal: None,
            grill_ledger: None,
            domain_doc_draft: None,
        });
        let json = round_trip(&envelope(3, fast_track));
        assert!(json["command"]["data"]["mcp_proposal"].is_null());
    }

    #[test]
    fn a_dispatch_implement_flow_carries_the_commanders_answer_only_on_a_resume() {
        let resume = HubCommand::DispatchImplementFlow(DispatchImplementFlowCommand {
            resume: Some(sample_resolution()),
            ..sample_dispatch_implement_flow()
        });
        let json = round_trip(&envelope(5, resume));
        assert_eq!(json["command"]["type"], "dispatch_implement_flow");
        assert_eq!(
            json["command"]["data"]["resume"]["chosen_option_id"], "approve",
            "the chosen option reaches the Worker: {json}"
        );
        assert_eq!(
            json["command"]["data"]["resume"]["note"], "approved in Quick Batch",
            "the Commander's note travels with the option: {json}"
        );

        let first = HubCommand::DispatchImplementFlow(sample_dispatch_implement_flow());
        let json = round_trip(&envelope(6, first));
        assert!(
            json["command"]["data"]["resume"].is_null(),
            "a first dispatch carries no answer: {json}"
        );
    }

    #[test]
    fn a_dispatch_implement_flow_without_a_resume_still_deserialises() {
        let json = serde_json::json!({
            "type": "dispatch_implement_flow",
            "data": {
                "brief_id": "brief-42",
                "spec_path": ".scratch/brief-42/spec.md",
                "integration_branch": "panel/brief-42/integration",
                "target_branch": "main"
            }
        });

        let command: HubCommand = serde_json::from_value(json).expect("a pre-upgrade directive");

        let HubCommand::DispatchImplementFlow(command) = command else {
            panic!("the tag selects the variant");
        };
        assert_eq!(
            command.resume, None,
            "a missing answer is a first dispatch, not a deserialisation failure"
        );
    }

    /// A Worker built before `ask_id` existed still uploads a batch
    /// that deserialises. The missing key becomes an empty id, which the Hub reads as the
    /// session-only identity a Tier 2 gate carries.
    #[test]
    fn a_human_decision_request_without_an_ask_id_still_deserialises() {
        let json = serde_json::json!({
            "type": "human_decision_requested",
            "data": {
                "session_id": "sess-9",
                "ticket_id": "T1",
                "question": "Should T2 reuse the existing glob helper?",
                "options": ["reuse", "extract"],
                "recommended_option": "reuse",
                "context": "the helper already normalises both patterns"
            }
        });

        let event: WorkerEvent = serde_json::from_value(json).expect("a pre-upgrade event");

        let WorkerEvent::HumanDecisionRequested(decision) = event else {
            panic!("the tag selects the variant");
        };
        assert!(
            decision.ask_id.is_empty(),
            "an absent ask id is the empty id, not a deserialisation failure"
        );
    }

    #[test]
    fn worker_event_envelope_tags_every_event() {
        let events = sample_events();
        assert_eq!(events.len(), 19, "every worker event is covered");

        for (expected_tag, event) in events {
            assert_eq!(event.event_kind(), expected_tag);
            let json = round_trip(&event_envelope(4, event));
            let tagged = &json["event"];

            assert_eq!(tagged["type"], expected_tag);
            assert!(tagged["data"].is_object());
            assert_eq!(json["worker_id"], "work-wsl-01");
            assert_eq!(json["seq_id"], 4);
        }
    }

    /// Live Fleet Monitor steering: the Commander's message reaches one running managed session.
    #[test]
    fn inject_feedback_carries_the_commanders_message_to_one_session() {
        let json = round_trip(&envelope(
            9,
            HubCommand::InjectFeedback(InjectFeedbackCommand {
                session_id: "sess-9".to_string(),
                message: "keep the schema_version field".to_string(),
            }),
        ));

        assert_eq!(json["command"]["type"], "inject_feedback");
        assert_eq!(json["command"]["data"]["session_id"], "sess-9");
        assert_eq!(
            json["command"]["data"]["message"], "keep the schema_version field",
            "the feedback text is the whole point of the directive: {json}"
        );
        assert_eq!(
            json["command"]["data"]
                .as_object()
                .expect("the payload is an object")
                .len(),
            2,
            "a feedback directive addresses a session and carries its message, nothing else"
        );
    }

    /// A multi-project Worker declares the projects it runs, and the declaration is sanitized by
    /// construction: there is no field able to carry a local filesystem path.
    #[test]
    fn project_sync_declares_projects_with_no_local_paths() {
        let json = round_trip(&event_envelope(
            3,
            WorkerEvent::ProjectSync(ProjectSyncEvent {
                projects: vec![
                    WorkerProjectDescriptor {
                        project_id: "project-7".to_string(),
                        name: "ADeck".to_string(),
                        default_target_branch: "main".to_string(),
                        is_anonymous: false,
                    },
                    WorkerProjectDescriptor {
                        project_id: "project-8".to_string(),
                        name: "panel".to_string(),
                        default_target_branch: "trunk".to_string(),
                        is_anonymous: false,
                    },
                ],
            }),
        ));

        let tagged = &json["event"];
        assert_eq!(tagged["type"], "project_sync");
        assert_eq!(tagged["data"]["projects"][0]["project_id"], "project-7");
        assert_eq!(tagged["data"]["projects"][1]["name"], "panel");
        assert_eq!(
            tagged["data"]["projects"][1]["default_target_branch"],
            "trunk"
        );

        for project in tagged["data"]["projects"]
            .as_array()
            .expect("projects is an array")
        {
            let descriptor = project.as_object().expect("a descriptor is an object");
            let mut keys: Vec<&String> = descriptor.keys().collect();
            keys.sort();
            assert_eq!(
                keys,
                vec!["default_target_branch", "is_anonymous", "name", "project_id"],
                "a descriptor carries identity, anonymity flag, and a branch, never a local path: {project}"
            );
            assert!(
                descriptor.values().all(|value| {
                    value.is_boolean()
                        || value
                            .as_str()
                            .is_some_and(|text| !text.contains('/') && !text.contains('\\'))
                }),
                "a descriptor value is never a filesystem path: {project}"
            );
        }
    }

    /// A Stage 4 `main` merge that would have to rewrite an already-signed-off branch fails
    /// closed and reports the diagnostic instead (`docs/adr/0011-…`).
    #[test]
    fn acceptance_finalize_failed_carries_the_conflict_diagnostic() {
        let json = round_trip(&event_envelope(
            4,
            WorkerEvent::AcceptanceFinalizeFailed(AcceptanceFinalizeFailedEvent {
                brief_id: "brief-42".to_string(),
                target_branch: "main".to_string(),
                head_commit_sha: "c41031e".to_string(),
                reason: "merge conflict in <REPO_ROOT>/crates/panel-protocol/src/wire.rs"
                    .to_string(),
                conflict_files: vec!["crates/panel-protocol/src/wire.rs".to_string()],
            }),
        ));

        let tagged = &json["event"];
        assert_eq!(tagged["type"], "acceptance_finalize_failed");
        assert_eq!(tagged["data"]["brief_id"], "brief-42");
        assert_eq!(tagged["data"]["target_branch"], "main");
        assert_eq!(
            tagged["data"]["head_commit_sha"], "c41031e",
            "the recovery card needs the integration commit that could not land"
        );
        assert!(tagged["data"]["reason"]
            .as_str()
            .expect("a reason")
            .contains("merge conflict"));
        assert_eq!(
            tagged["data"]["conflict_files"],
            serde_json::json!(["crates/panel-protocol/src/wire.rs"]),
            "the conflict card shows the conflicted file list without parsing prose"
        );
    }

    /// A Worker built before ticket 03 omits `conflict_files`; the missing field must
    /// deserialise as empty instead of poisoning the whole event batch.
    #[test]
    fn acceptance_finalize_failed_without_conflict_files_is_backward_compatible() {
        let legacy = r#"{
            "brief_id": "brief-42",
            "target_branch": "main",
            "head_commit_sha": "c41031e",
            "reason": "merge conflict in <REPO_ROOT>/GLOSSARY.md"
        }"#;
        let event: AcceptanceFinalizeFailedEvent =
            serde_json::from_str(legacy).expect("a legacy event deserialises");
        assert!(event.conflict_files.is_empty());
    }

    /// The console's WSL banner has a producer once this frame exists (`docs/adr/0008` §3).
    #[test]
    fn wsl_mount_warning_carries_every_banner_field() {
        let json = round_trip(&event_envelope(
            5,
            WorkerEvent::WslMountWarning(WslMountWarningEvent {
                code: "wsl_mnt_9p_path".to_string(),
                repo_path: "<REPO_ROOT>".to_string(),
                mount_root: "/mnt/c".to_string(),
                drive_letter: "c".to_string(),
                wsl_kernel: true,
                message: "a 9p mount cannot lock files reliably".to_string(),
                remediation: "clone the repository inside the Linux filesystem".to_string(),
                detected_at_ms: 1_732_000_000_000,
            }),
        ));

        let data = &json["event"]["data"];
        assert_eq!(json["event"]["type"], "wsl_mount_warning");
        assert_eq!(data["code"], "wsl_mnt_9p_path");
        assert_eq!(data["repo_path"], "<REPO_ROOT>");
        assert_eq!(data["mount_root"], "/mnt/c");
        assert_eq!(data["drive_letter"], "c");
        assert_eq!(data["wsl_kernel"], true);
        assert!(data["message"].as_str().expect("a message").contains("9p"));
        assert!(data["remediation"]
            .as_str()
            .expect("a remediation")
            .contains("Linux filesystem"));
        assert_eq!(data["detected_at_ms"], 1_732_000_000_000i64);
    }

    /// Two concurrent briefs may both declare `T1`, so every Stage 3 event that names a ticket is
    /// scoped by its brief (`docs/adr/0011-…`).
    #[test]
    fn stage_3_events_are_scoped_by_the_brief_that_owns_the_ticket() {
        let scoped: Vec<WorkerEvent> = sample_events()
            .into_iter()
            .map(|(_, event)| event)
            .filter(|event| {
                matches!(
                    event,
                    WorkerEvent::TicketStatusChanged(_)
                        | WorkerEvent::TicketSucceeded(_)
                        | WorkerEvent::TicketFailed(_)
                        | WorkerEvent::HumanDecisionRequested(_)
                )
            })
            .collect();
        assert_eq!(
            scoped.len(),
            4,
            "four Stage 3 events carry an optional brief_id"
        );

        for event in scoped {
            let json = serde_json::to_value(&event).expect("serialise the event");
            assert_eq!(
                json["data"]["brief_id"],
                "brief-42",
                "{} must scope its ticket by brief: {json}",
                event.event_kind()
            );

            let mut pre_upgrade = json.clone();
            pre_upgrade["data"]
                .as_object_mut()
                .expect("the payload is an object")
                .remove("brief_id");
            let event: WorkerEvent =
                serde_json::from_value(pre_upgrade).expect("a pre-upgrade event deserialises");
            assert_eq!(
                event_brief_id(&event),
                None,
                "an absent brief_id is None, not a deserialisation failure"
            );
        }
    }

    /// `Unmanaged · Terminal <cwd>` needs the working directory on the fleet heartbeat
    /// (`docs/adr/0008` §5).
    #[test]
    fn a_heartbeat_carries_the_cwd_only_when_it_is_known() {
        let known = WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
            session_id: "sess-term".to_string(),
            managed: false,
            agent_kind: Some(AgentRuntimeKind::Pi),
            state: AgentRunState::Running,
            active_tool: None,
            tool_started_at_ms: None,
            cwd: Some("<REPO_ROOT>".to_string()),
            session_label: None,
            reported_at_ms: 1_732_000_000_000,
        });
        let json = serde_json::to_value(&known).expect("serialise the event");
        assert_eq!(json["data"]["cwd"], "<REPO_ROOT>");

        let unknown = WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
            session_id: "sess-9".to_string(),
            managed: true,
            agent_kind: None,
            state: AgentRunState::Running,
            active_tool: Some("edit".to_string()),
            tool_started_at_ms: None,
            cwd: None,
            session_label: None,
            reported_at_ms: 1_732_000_000_000,
        });
        let json = serde_json::to_value(&unknown).expect("serialise the event");
        assert!(
            json["data"].get("cwd").is_none(),
            "an unknown cwd is omitted rather than serialised as null: {json}"
        );

        let mut pre_upgrade =
            serde_json::to_value(&known).expect("serialise the pre-upgrade heartbeat");
        pre_upgrade["data"]
            .as_object_mut()
            .expect("the payload is an object")
            .remove("cwd");
        let event: WorkerEvent =
            serde_json::from_value(pre_upgrade).expect("a pre-upgrade event deserialises");
        let WorkerEvent::AgentHeartbeat(heartbeat) = event else {
            panic!("the tag selects the variant");
        };
        assert_eq!(heartbeat.cwd, None);
    }

    /// `solution-mcp`'s `AgyCliBackend` passes this string straight to `agy --json-schema`
    /// (`docs/adr/0012-…`), so it must be the schema of `ProposalBody` and nothing else.
    #[test]
    fn proposal_body_schema_json_is_the_proposal_body_schema() {
        let rendered = proposal_body_schema_json();
        let schema: serde_json::Value =
            serde_json::from_str(&rendered).expect("the helper returns JSON");
        assert_eq!(schema["title"], "ProposalBody");

        let mut properties: Vec<&String> = schema["properties"]
            .as_object()
            .expect("ProposalBody is an object schema")
            .keys()
            .collect();
        properties.sort();
        assert_eq!(
            properties,
            vec![
                "architecture_changes",
                "assumptions",
                "estimated_scope",
                "interface_and_data_flow",
                "risks_and_mitigations",
                "understanding",
                "ux_or_interaction_design",
            ],
            "the CLI backend constrains the agent to the proposal's own fields"
        );
        assert_eq!(
            rendered,
            proposal_body_schema_json(),
            "two calls must render byte-identical schemas"
        );
    }

    #[test]
    fn worker_event_batch_carries_ack_cmd_ids_and_the_highest_seq_id() {
        let batch = WorkerEventBatch {
            worker_id: "work-wsl-01".to_string(),
            ack_cmd_ids: vec!["cmd-1".to_string(), "cmd-2".to_string()],
            events: vec![
                event_envelope(
                    1,
                    WorkerEvent::TicketFailed(TicketFailedEvent {
                        brief_id: Some("brief-42".to_string()),
                        ticket_id: "T0".to_string(),
                        reason: "owned_paths boundary violated".to_string(),
                    }),
                ),
                event_envelope(
                    2,
                    WorkerEvent::TicketFailed(TicketFailedEvent {
                        brief_id: Some("brief-42".to_string()),
                        ticket_id: "T1".to_string(),
                        reason: "Phase A exhausted max_verify_retries".to_string(),
                    }),
                ),
                event_envelope(
                    3,
                    WorkerEvent::SessionEnded(SessionEndedEvent {
                        session_id: "sess-9".to_string(),
                        managed: true,
                        final_state: AgentRunState::Aborted,
                    }),
                ),
            ],
        };

        assert_eq!(batch.highest_seq_id(), Some(3));
        let json = round_trip(&batch);
        assert_eq!(
            json["ack_cmd_ids"],
            serde_json::json!(["cmd-1", "cmd-2"]),
            "a batch retires the commands it acknowledges"
        );
        assert_eq!(json["events"][2]["seq_id"], 3);

        let empty = WorkerEventBatch {
            worker_id: "work-wsl-01".to_string(),
            ack_cmd_ids: vec![],
            events: vec![],
        };
        assert_eq!(empty.highest_seq_id(), None);
    }

    #[test]
    fn reconcile_snapshot_reports_active_sessions_and_sequence_numbers() {
        let snapshot = ReconcileSnapshot {
            worker_id: "work-wsl-01".to_string(),
            reported_seq_id: 12,
            last_ack_seq_id: 9,
            active_sessions: vec![
                ActiveSessionReport {
                    session_id: "sess-9".to_string(),
                    scope: SessionScope::ManagedTicket,
                    brief_id: Some("brief-42".to_string()),
                    proposal_round: None,
                    ticket_id: Some("T1".to_string()),
                    state: AgentRunState::Running,
                    started_at_ms: 1_732_000_000_000,
                },
                ActiveSessionReport {
                    session_id: "sess-term".to_string(),
                    scope: SessionScope::Unmanaged,
                    brief_id: None,
                    proposal_round: None,
                    ticket_id: None,
                    state: AgentRunState::Running,
                    started_at_ms: 1_732_000_000_000,
                },
            ],
            implement_flow_sealed_briefs: vec!["brief-42".to_string()],
            reported_at_ms: 1_732_000_500_000,
        };

        let json = round_trip(&snapshot);
        assert_eq!(json["reported_seq_id"], 12);
        assert_eq!(json["last_ack_seq_id"], 9);
        assert_eq!(json["active_sessions"][0]["scope"], "managed_ticket");
        assert_eq!(json["active_sessions"][1]["scope"], "unmanaged");
        assert_eq!(
            json["implement_flow_sealed_briefs"],
            serde_json::json!(["brief-42"])
        );
        assert_eq!(snapshot.active_sessions.len(), 2);
    }

    #[test]
    fn reconcile_snapshot_tolerates_workers_that_omit_sealed_briefs() {
        let json = serde_json::json!({
            "worker_id": "work-old",
            "reported_seq_id": 1,
            "last_ack_seq_id": 0,
            "active_sessions": [],
            "reported_at_ms": 1_732_000_500_000_i64
        });
        let snapshot: ReconcileSnapshot = serde_json::from_value(json).expect("legacy snapshot");
        assert!(snapshot.implement_flow_sealed_briefs.is_empty());
    }

    #[test]
    fn reconcile_directive_aborts_orphans_and_requeues_commands() {
        let directive = ReconcileDirective {
            worker_id: "work-wsl-01".to_string(),
            abort_session_ids: vec!["sess-orphan".to_string()],
            keep_waiting_cmd_ids: vec!["cmd-3".to_string()],
            last_ack_seq_id: Some(3),
            replayed_seq_ids: vec![4],
            retained_briefs_by_project: std::collections::BTreeMap::new(),
            reenqueue_commands: vec![
                envelope(4, HubCommand::AbortSession(sample_abort_session())),
                envelope(
                    5,
                    HubCommand::ScanBaseline(ScanBaselineCommand {
                        project_id: "project-7".to_string(),
                    }),
                ),
            ],
            decided_at_ms: 1_732_000_600_000,
        };

        let json = round_trip(&directive);
        assert_eq!(
            json["abort_session_ids"],
            serde_json::json!(["sess-orphan"])
        );
        assert_eq!(json["keep_waiting_cmd_ids"], serde_json::json!(["cmd-3"]));
        assert_eq!(
            json["reenqueue_commands"][1]["command"]["type"],
            "scan_baseline"
        );
    }

    #[test]
    fn submit_solution_args_cannot_carry_a_worker_proposal() {
        let schema = serde_json::to_value(schemars::schema_for!(SubmitSolutionArgs))
            .expect("schema serialises to JSON");
        let properties: Vec<&String> = schema["properties"]
            .as_object()
            .expect("SubmitSolutionArgs is an object schema")
            .keys()
            .collect();

        assert_eq!(
            properties,
            vec!["brief", "clarified_constraints", "repo_facts"],
            "submit_solution accepts only the brief, clarified constraints, and sanitized facts"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "unknown fields are rejected so a worker_proposal key cannot ride along"
        );

        let smuggled = serde_json::json!({
            "brief": sample_brief(),
            "repo_facts": sample_repo_facts(),
            "worker_proposal": sample_proposal(),
        });
        let error = serde_json::from_value::<SubmitSolutionArgs>(smuggled)
            .expect_err("a worker_proposal field must be rejected");
        assert!(
            error.to_string().contains("worker_proposal"),
            "the rejection names the smuggled field: {error}"
        );

        let accepted = serde_json::json!({
            "brief": sample_brief(),
            "repo_facts": sample_repo_facts(),
            "clarified_constraints": ["Keep WorkflowStage::Cancelled terminal"],
        });
        let args: SubmitSolutionArgs =
            serde_json::from_value(accepted).expect("the blind payload is accepted");
        assert_eq!(args.brief.brief_id, "brief-42");
        assert_eq!(args.repo_facts.brief_id, "brief-42");
        assert_eq!(
            args.clarified_constraints,
            vec!["Keep WorkflowStage::Cancelled terminal"]
        );

        let omitted_constraints = serde_json::json!({
            "brief": sample_brief(),
            "repo_facts": sample_repo_facts(),
        });
        let legacy_args: SubmitSolutionArgs = serde_json::from_value(omitted_constraints)
            .expect("omitting clarified_constraints defaults to empty");
        assert!(legacy_args.clarified_constraints.is_empty());
    }

    #[test]
    fn mcp_solution_job_contract_round_trips() {
        let submitted = SubmitSolutionResult {
            task_id: "task-1".to_string(),
            status: McpJobStatus::Queued,
        };
        let json = round_trip(&submitted);
        assert_eq!(json["status"], "queued");

        for (status, wire) in [
            (McpJobStatus::Queued, "queued"),
            (McpJobStatus::Running, "running"),
            (McpJobStatus::Succeeded, "succeeded"),
            (McpJobStatus::Failed, "failed"),
        ] {
            let result = GetSolutionStatusResult {
                task_id: "task-1".to_string(),
                status,
                proposal: if matches!(status, McpJobStatus::Succeeded) {
                    Some(sample_proposal())
                } else {
                    None
                },
                error: if matches!(status, McpJobStatus::Failed) {
                    Some("backend timed out".to_string())
                } else {
                    None
                },
            };
            assert_eq!(round_trip(&result)["status"], wire);
        }

        let refine = RefineSolutionArgs {
            previous_task_id: "task-1".to_string(),
            human_feedback: "keep the schema_version field".to_string(),
            conflict_constraints: vec![format!(
                "{REPO_ROOT_PREFIX}crates/panel-protocol/src/domain.rs:1 requires zero I/O"
            )],
        };
        let json = round_trip(&refine);
        assert_eq!(json["previous_task_id"], "task-1");
        assert_eq!(
            json["conflict_constraints"][0],
            "<REPO_ROOT>/crates/panel-protocol/src/domain.rs:1 requires zero I/O"
        );

        let status_args = GetSolutionStatusArgs {
            task_id: "task-1".to_string(),
        };
        round_trip(&status_args);
        assert!(
            serde_json::from_value::<GetSolutionStatusArgs>(
                serde_json::json!({"task_id": "task-1", "worker_proposal": {}})
            )
            .is_err(),
            "get_solution_status denies unknown fields too"
        );
        assert!(
            serde_json::from_value::<RefineSolutionArgs>(serde_json::json!({
                "previous_task_id": "task-1",
                "human_feedback": "keep it",
                "conflict_constraints": [],
                "worker_proposal": {},
            }))
            .is_err(),
            "refine_solution denies unknown fields too"
        );
    }

    #[test]
    fn mcp_tool_schemas_cover_the_three_solution_tools() {
        let schemas = McpToolSchemas::current();

        let submit = serde_json::to_value(&schemas.submit_solution_args).expect("schema json");
        assert_eq!(submit["title"], "SubmitSolutionArgs");
        let status = serde_json::to_value(&schemas.get_solution_status_args).expect("schema json");
        assert_eq!(status["title"], "GetSolutionStatusArgs");
        let status_result =
            serde_json::to_value(&schemas.get_solution_status_result).expect("schema json");
        assert_eq!(status_result["title"], "GetSolutionStatusResult");
        let refine = serde_json::to_value(&schemas.refine_solution_args).expect("schema json");
        assert_eq!(refine["title"], "RefineSolutionArgs");
    }

    #[test]
    fn every_hub_command_envelope_conforms_to_the_committed_schema() {
        for (tag, command) in sample_commands() {
            let envelope = envelope(11, command.clone());
            let instance = serde_json::to_value(&envelope).expect("serialise the envelope");
            assert_conforms(
                HUB_COMMAND_ENVELOPE_SCHEMA,
                &instance,
                &format!("HubCommandEnvelope {tag}"),
            );
            assert_conforms(
                HUB_COMMAND_SCHEMA,
                &serde_json::to_value(&command).expect("serialise the directive"),
                &format!("HubCommand {tag}"),
            );
        }
    }

    #[test]
    fn every_worker_event_envelope_conforms_to_the_committed_schema() {
        for (tag, event) in sample_events() {
            let envelope = event_envelope(12, event.clone());
            let instance = serde_json::to_value(&envelope).expect("serialise the envelope");
            assert_conforms(
                WORKER_EVENT_ENVELOPE_SCHEMA,
                &instance,
                &format!("WorkerEventEnvelope {tag}"),
            );
            assert_conforms(
                WORKER_EVENT_SCHEMA,
                &serde_json::to_value(&event).expect("serialise the event"),
                &format!("WorkerEvent {tag}"),
            );
        }
    }

    #[test]
    fn batch_and_reconcile_frames_conform_to_the_committed_schemas() {
        let batch = WorkerEventBatch {
            worker_id: "work-wsl-01".to_string(),
            ack_cmd_ids: vec!["cmd-1".to_string()],
            events: vec![event_envelope(
                12,
                WorkerEvent::AgentHeartbeat(AgentHeartbeatEvent {
                    session_id: "sess-9".to_string(),
                    managed: true,
                    agent_kind: None,
                    state: AgentRunState::Running,
                    active_tool: None,
                    tool_started_at_ms: None,
                    cwd: None,
                    session_label: None,
                    reported_at_ms: 1_732_000_000_000,
                }),
            )],
        };
        assert_conforms(
            WORKER_EVENT_BATCH_SCHEMA,
            &serde_json::to_value(&batch).expect("serialise the batch"),
            "WorkerEventBatch",
        );

        let snapshot = ReconcileSnapshot {
            worker_id: "work-wsl-01".to_string(),
            reported_seq_id: 12,
            last_ack_seq_id: 11,
            active_sessions: vec![ActiveSessionReport {
                session_id: "sess-9".to_string(),
                scope: SessionScope::ManagedStage2,
                brief_id: Some("brief-42".to_string()),
                proposal_round: Some(1),
                ticket_id: None,
                state: AgentRunState::Running,
                started_at_ms: 1_732_000_000_000,
            }],
            implement_flow_sealed_briefs: vec!["brief-42".to_string()],
            reported_at_ms: 1_732_000_500_000,
        };
        assert_conforms(
            RECONCILE_SNAPSHOT_SCHEMA,
            &serde_json::to_value(&snapshot).expect("serialise the snapshot"),
            "ReconcileSnapshot",
        );

        let directive = ReconcileDirective {
            worker_id: "work-wsl-01".to_string(),
            abort_session_ids: vec!["sess-orphan".to_string()],
            keep_waiting_cmd_ids: vec![],
            reenqueue_commands: vec![envelope(
                13,
                HubCommand::AbortSession(sample_abort_session()),
            )],
            last_ack_seq_id: Some(12),
            replayed_seq_ids: vec![],
            retained_briefs_by_project: std::collections::BTreeMap::from([(
                "project-7".to_string(),
                vec!["brief-42".to_string()],
            )]),
            decided_at_ms: 1_732_000_600_000,
        };
        assert_conforms(
            RECONCILE_DIRECTIVE_SCHEMA,
            &serde_json::to_value(&directive).expect("serialise the directive"),
            "ReconcileDirective",
        );
    }

    #[test]
    fn archive_reclamation_contracts_round_trip_and_default_allowlist() {
        // Backward compatibility: older JSON without `retained_briefs_by_project` defaults to empty map.
        let legacy = serde_json::json!({
            "worker_id": "work-wsl-01",
            "abort_session_ids": [],
            "keep_waiting_cmd_ids": [],
            "reenqueue_commands": [],
            "decided_at_ms": 1_732_000_600_000i64
        });
        let decoded: ReconcileDirective =
            serde_json::from_value(legacy).expect("legacy ReconcileDirective should deserialize");
        assert!(decoded.retained_briefs_by_project.is_empty());

        let finalized = WorkerEvent::AcceptanceFinalized(AcceptanceFinalizedEvent {
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            mode: FinalizeAcceptanceMode::TagArchive,
            commit_sha: "abc1234".to_string(),
            target_branch: None,
            tag: Some("refs/tags/panel/brief-42/accepted".to_string()),
        });
        assert_eq!(finalized.event_kind(), "acceptance_finalized");
        assert_conforms(
            WORKER_EVENT_ENVELOPE_SCHEMA,
            &serde_json::to_value(event_envelope(1, finalized)).unwrap(),
            "WorkerEventEnvelope(AcceptanceFinalized)",
        );

        let cleanup_failed = WorkerEvent::WorktreeCleanupFailed(WorktreeCleanupFailedEvent {
            project_id: "project-7".to_string(),
            brief_id: Some("brief-42".to_string()),
            failed_paths: vec!["<WORKTREES_DIR>/project-7/brief-42-integration.stale-1".to_string()],
            failed_branches: vec!["panel/brief-42/integration".to_string()],
            reason: "permission denied".to_string(),
        });
        assert_eq!(cleanup_failed.event_kind(), "worktree_cleanup_failed");
        assert_conforms(
            WORKER_EVENT_ENVELOPE_SCHEMA,
            &serde_json::to_value(event_envelope(2, cleanup_failed)).unwrap(),
            "WorkerEventEnvelope(WorktreeCleanupFailed)",
        );

        let archive_cmd = HubCommand::ArchiveBrief(ArchiveBriefCommand {
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            already_accepted: false,
        });
        assert_eq!(archive_cmd.wire_kind(), "archive_brief");
        assert_conforms(
            HUB_COMMAND_ENVELOPE_SCHEMA,
            &serde_json::to_value(envelope(1, archive_cmd)).unwrap(),
            "HubCommandEnvelope(ArchiveBrief)",
        );

        let retry_cmd = HubCommand::RetryWorktreeCleanup(RetryWorktreeCleanupCommand {
            project_id: "project-7".to_string(),
            brief_id: Some("brief-42".to_string()),
            target_paths: vec!["<WORKTREES_DIR>/project-7/brief-42-integration.stale-1".to_string()],
            target_branches: vec!["panel/brief-42/integration".to_string()],
        });
        assert_eq!(retry_cmd.wire_kind(), "retry_worktree_cleanup");
        assert_conforms(
            HUB_COMMAND_ENVELOPE_SCHEMA,
            &serde_json::to_value(envelope(2, retry_cmd)).unwrap(),
            "HubCommandEnvelope(RetryWorktreeCleanup)",
        );
    }

    #[test]
    fn mcp_tool_payloads_conform_to_the_committed_schemas() {
        let submit = SubmitSolutionArgs {
            brief: sample_brief(),
            repo_facts: sample_repo_facts(),
            clarified_constraints: vec!["constraint".to_string()],
        };
        assert_conforms(
            SUBMIT_SOLUTION_ARGS_SCHEMA,
            &serde_json::to_value(&submit).expect("serialise the args"),
            "SubmitSolutionArgs",
        );

        let status_args = GetSolutionStatusArgs {
            task_id: "task-1".to_string(),
        };
        assert_conforms(
            GET_SOLUTION_STATUS_ARGS_SCHEMA,
            &serde_json::to_value(&status_args).expect("serialise the args"),
            "GetSolutionStatusArgs",
        );

        let status_result = GetSolutionStatusResult {
            task_id: "task-1".to_string(),
            status: McpJobStatus::Succeeded,
            proposal: Some(sample_proposal()),
            error: None,
        };
        assert_conforms(
            GET_SOLUTION_STATUS_RESULT_SCHEMA,
            &serde_json::to_value(&status_result).expect("serialise the result"),
            "GetSolutionStatusResult",
        );

        let refine = RefineSolutionArgs {
            previous_task_id: "task-1".to_string(),
            human_feedback: "keep the schema_version field".to_string(),
            conflict_constraints: vec![],
        };
        assert_conforms(
            REFINE_SOLUTION_ARGS_SCHEMA,
            &serde_json::to_value(&refine).expect("serialise the args"),
            "RefineSolutionArgs",
        );
    }

    #[test]
    fn schema_conformance_rejects_malformed_envelopes() {
        let mut instance = serde_json::to_value(envelope(
            11,
            HubCommand::AbortSession(sample_abort_session()),
        ))
        .expect("serialise the envelope");
        instance
            .as_object_mut()
            .expect("the envelope is an object")
            .remove("seq_id");
        let schema: serde_json::Value =
            serde_json::from_str::<serde_json::Value>(HUB_COMMAND_ENVELOPE_SCHEMA)
                .expect("the committed schema is JSON");
        let validator = jsonschema::validator_for(&schema).expect("the committed schema compiles");
        assert!(
            !validator.is_valid(&instance),
            "an envelope without seq_id cannot deduplicate retries, so the schema must reject it"
        );

        let unknown = serde_json::json!({
            "cmd_id": "cmd-1",
            "worker_id": "work-wsl-01",
            "seq_id": 1,
            "issued_at_ms": 1_732_000_000_000i64,
            "command": {"type": "not_a_directive", "data": {}},
        });
        assert!(
            !validator.is_valid(&unknown),
            "the union is closed: an unknown directive tag is rejected"
        );
    }

    #[test]
    fn stage2_grill_command_and_events_round_trip() {
        let cmd = HubCommand::DispatchStage2Grill(DispatchStage2GrillCommand {
            brief: sample_brief(),
            proposal_round: 1,
            target_branch: "main".to_string(),
            mode: Stage2GrillDispatchMode::CommanderReply {
                message: "请补充错误处理细节".to_string(),
            },
            chat_history: vec![Stage2ChatTurn {
                turn_index: 1,
                role: crate::domain::Stage2ChatRole::Assistant,
                content: "需要确认重试策略".to_string(),
                created_at_ms: 1_732_000_000_000,
                rolled_back_paths: vec![],
            }],
        });
        assert_eq!(cmd.wire_kind(), "dispatch_stage2_grill");
        let cmd_json = serde_json::to_string(&cmd).expect("serialize");
        let cmd_back: HubCommand = serde_json::from_str(&cmd_json).expect("deserialize");
        assert_eq!(cmd, cmd_back);

        let turn_ev = WorkerEvent::Stage2GrillTurnCompleted(Stage2GrillTurnCompletedEvent {
            brief_id: "brief-1".to_string(),
            proposal_round: 1,
            turn_index: 1,
            assistant_message: "请确认以下问题".to_string(),
            rolled_back_paths: vec!["src/main.rs".to_string()],
        });
        assert_eq!(turn_ev.event_kind(), "stage2_grill_turn_completed");
        let turn_json = serde_json::to_string(&turn_ev).expect("serialize");
        let turn_back: WorkerEvent = serde_json::from_str(&turn_json).expect("deserialize");
        assert_eq!(turn_ev, turn_back);

        let wrap_ev = WorkerEvent::Stage2WrapUpCompleted(Stage2WrapUpCompletedEvent {
            brief_id: "brief-1".to_string(),
            proposal_round: 1,
            snapshot: crate::domain::Stage2SpecSnapshot {
                brief_id: "brief-1".to_string(),
                proposal_round: 1,
                integration_branch: "panel/brief-1/integration".to_string(),
                head_commit_sha: "abc1234".to_string(),
                spec_path: ".scratch/brief-1/spec.md".to_string(),
                spec_markdown: "# Spec".to_string(),
                tickets: vec![],
                domain_doc_commit_sha: None,
                domain_doc_diff: String::new(),
            },
        });
        assert_eq!(wrap_ev.event_kind(), "stage2_wrap_up_completed");
        let wrap_json = serde_json::to_string(&wrap_ev).expect("serialize");
        let wrap_back: WorkerEvent = serde_json::from_str(&wrap_json).expect("deserialize");
        assert_eq!(wrap_ev, wrap_back);
    }
}
