//! Workflow state machines and their deterministic transition guards.
//!
//! Every state machine in the control plane lives here as a plain `enum` plus a pure
//! `can_transition_to` guard. `panel-hub`, `panel-worker`, and `panel-web` all call these
//! same guards, so an illegal jump is rejected identically on the server, the daemon, and the
//! browser — see `GLOSSARY.md` §2.
//!
//! Idempotent replay rule: a state is always allowed to transition to itself. Command polling
//! and event ingestion retry, so re-applying the state a brief or ticket already holds must
//! never fail.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The single protocol-level error type for contract violations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProtocolError {
    /// The requested transition is not part of the state machine's legal matrix.
    #[error("invalid state transition: {from} -> {to}")]
    InvalidStateTransition {
        /// Wire name of the state being left.
        from: &'static str,
        /// Wire name of the requested state.
        to: &'static str,
    },
}

impl ProtocolError {
    fn invalid(from: &'static str, to: &'static str) -> Self {
        ProtocolError::InvalidStateTransition { from, to }
    }
}

/// The four macro phases of a requirement lifecycle.
///
/// `Discuss` (Stage 1) → `Specify` (Stage 2) → `Implement` (Stage 3) → `Accept` (Stage 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename_all = "snake_case")]
pub enum WorkflowStage {
    /// Stage 1: requirement alignment.
    Discuss,
    /// Stage 2: architecture, blind dual proposal, and ticket DAG.
    Specify,
    /// Stage 3: concurrent ticket execution with two-phase verification.
    Implement,
    /// Stage 4: sanitized acceptance sign-off.
    Accept,
}

impl WorkflowStage {
    /// Canonical snake_case wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            WorkflowStage::Discuss => "discuss",
            WorkflowStage::Specify => "specify",
            WorkflowStage::Implement => "implement",
            WorkflowStage::Accept => "accept",
        }
    }

    /// Stages may only advance one step forward (`Accept` is terminal), or replay themselves.
    pub fn can_transition_to(self, next: WorkflowStage) -> Result<(), ProtocolError> {
        let allowed = self == next
            || matches!(
                (self, next),
                (WorkflowStage::Discuss, WorkflowStage::Specify)
                    | (WorkflowStage::Specify, WorkflowStage::Implement)
                    | (WorkflowStage::Implement, WorkflowStage::Accept)
            );

        if allowed {
            Ok(())
        } else {
            Err(ProtocolError::invalid(self.as_str(), next.as_str()))
        }
    }
}

/// The state machine inside Stage 2 (`Specify`), tracked per `(brief_id, proposal_round)`.
///
/// Standard mode walks `WorkerExploring` → `McpSolving` → `WorkerComparing` → `WaitDecision` →
/// `SpecFrozen`; fast-track mode skips the blind external proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename_all = "snake_case")]
pub enum Stage2SubState {
    /// Stage 2.1: read-only exploration and `WorkerProposal` authoring.
    WorkerExploring,
    /// Stage 2.2: blind external `McpProposal` generation (skipped when `fast_track`).
    McpSolving,
    /// Stage 2.3: evidence-based reality checks and synthesis.
    WorkerComparing,
    /// The `Stage2SpecGate` decision package waits for the Commander.
    WaitDecision,
    /// The approved spec and ticket DAG are frozen; Stage 3 may dispatch.
    SpecFrozen,
    /// The external `solution-mcp` failed; the Commander chooses retry or degrade.
    FailedDegraded,
}

impl Stage2SubState {
    /// Canonical snake_case wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Stage2SubState::WorkerExploring => "worker_exploring",
            Stage2SubState::McpSolving => "mcp_solving",
            Stage2SubState::WorkerComparing => "worker_comparing",
            Stage2SubState::WaitDecision => "wait_decision",
            Stage2SubState::SpecFrozen => "spec_frozen",
            Stage2SubState::FailedDegraded => "failed_degraded",
        }
    }

    /// Guard for Stage 2 sub-state transitions.
    ///
    /// `fast_track` only affects the two transitions that leave `WorkerExploring`: standard
    /// requirements must pass through the blind external proposal, fast-track ones must not.
    pub fn can_transition_to(
        self,
        next: Stage2SubState,
        fast_track: bool,
    ) -> Result<(), ProtocolError> {
        let allowed = if self == next {
            true
        } else {
            match (self, next) {
                (Stage2SubState::WorkerExploring, Stage2SubState::McpSolving) => !fast_track,
                (Stage2SubState::WorkerExploring, Stage2SubState::WaitDecision) => fast_track,
                (Stage2SubState::McpSolving, Stage2SubState::WorkerComparing) => true,
                (Stage2SubState::McpSolving, Stage2SubState::FailedDegraded) => true,
                (Stage2SubState::WorkerComparing, Stage2SubState::WaitDecision) => true,
                (Stage2SubState::WaitDecision, Stage2SubState::SpecFrozen) => true,
                (Stage2SubState::WaitDecision, Stage2SubState::WorkerExploring) => true,
                (Stage2SubState::WaitDecision, Stage2SubState::McpSolving) => true,
                (Stage2SubState::FailedDegraded, Stage2SubState::McpSolving) => true,
                (Stage2SubState::FailedDegraded, Stage2SubState::WorkerComparing) => true,
                _ => false,
            }
        };

        if allowed {
            Ok(())
        } else {
            Err(ProtocolError::invalid(self.as_str(), next.as_str()))
        }
    }
}

/// The lifecycle state of a Stage 3 ticket.
///
/// `Succeeded` is only reachable through both verification phases: `VerifyingTicket`
/// (Phase A, ticket worktree) and `MergingIntegration` (Phase B, integration branch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename_all = "snake_case")]
pub enum TicketStatus {
    /// Waiting for an upstream `depends_on` ticket.
    Pending,
    /// All dependencies reached `Succeeded`; dispatchable to a worker worktree.
    Ready,
    /// A managed agent session is implementing the ticket.
    Running,
    /// Phase A: `owned_paths` diff check plus `verify_cmds` in the ticket worktree.
    VerifyingTicket,
    /// Phase B: merge into `panel/<brief_id>/integration` under `IntegrationMergeLock`.
    MergingIntegration,
    /// Phase A and Phase B are both green and the integration pointer advanced.
    Succeeded,
    /// A blocking `AttentionCard` (Tier 2 gate or `ask_human_decision`) is open.
    Blocked,
    /// Unrecoverable failure, or the retry budget is exhausted.
    Failed,
}

impl TicketStatus {
    /// Canonical snake_case wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            TicketStatus::Pending => "pending",
            TicketStatus::Ready => "ready",
            TicketStatus::Running => "running",
            TicketStatus::VerifyingTicket => "verifying_ticket",
            TicketStatus::MergingIntegration => "merging_integration",
            TicketStatus::Succeeded => "succeeded",
            TicketStatus::Blocked => "blocked",
            TicketStatus::Failed => "failed",
        }
    }

    /// Guard for the Stage 3 ticket state machine.
    ///
    /// `Running → Succeeded`, `VerifyingTicket → Succeeded`, and `Pending → Running` are the
    /// forbidden shortcuts: no ticket is done without passing Phase A and Phase B.
    pub fn can_transition_to(self, next: TicketStatus) -> Result<(), ProtocolError> {
        let allowed = if self == next {
            true
        } else {
            match (self, next) {
                (TicketStatus::Pending, TicketStatus::Ready) => true,
                (TicketStatus::Ready, TicketStatus::Running) => true,
                (TicketStatus::Running, TicketStatus::VerifyingTicket) => true,
                (TicketStatus::Running, TicketStatus::Blocked) => true,
                (TicketStatus::Running, TicketStatus::Failed) => true,
                (TicketStatus::Blocked, TicketStatus::Running) => true,
                (TicketStatus::Blocked, TicketStatus::Failed) => true,
                // Phase A feedback loop and budget exhaustion.
                (TicketStatus::VerifyingTicket, TicketStatus::Running) => true,
                (TicketStatus::VerifyingTicket, TicketStatus::Failed) => true,
                // Phase A all green: acquire the integration merge lock.
                (TicketStatus::VerifyingTicket, TicketStatus::MergingIntegration) => true,
                // Phase B feedback loop and budget exhaustion.
                (TicketStatus::MergingIntegration, TicketStatus::Running) => true,
                (TicketStatus::MergingIntegration, TicketStatus::Failed) => true,
                (TicketStatus::MergingIntegration, TicketStatus::Succeeded) => true,
                _ => false,
            }
        };

        if allowed {
            Ok(())
        } else {
            Err(ProtocolError::invalid(self.as_str(), next.as_str()))
        }
    }
}

/// The lifecycle of one agent run (managed session, or observed unmanaged session).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename_all = "snake_case")]
pub enum AgentRunState {
    /// The process is being spawned and its profile injected.
    Starting,
    /// The agent is actively working on its turn.
    Running,
    /// A human decision (`AttentionCard`) is required before the run may continue.
    AwaitingHuman,
    /// The run finished successfully.
    Completed,
    /// The run ended with an unrecoverable error.
    Failed,
    /// The run was aborted (orphan reconcile, superseded round, or explicit abort).
    Aborted,
}

impl AgentRunState {
    /// Canonical snake_case wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            AgentRunState::Starting => "starting",
            AgentRunState::Running => "running",
            AgentRunState::AwaitingHuman => "awaiting_human",
            AgentRunState::Completed => "completed",
            AgentRunState::Failed => "failed",
            AgentRunState::Aborted => "aborted",
        }
    }

    /// Guard for the agent run state machine. `Completed`, `Failed`, and `Aborted` are terminal.
    pub fn can_transition_to(self, next: AgentRunState) -> Result<(), ProtocolError> {
        let allowed = self == next
            || matches!(
                (self, next),
                (AgentRunState::Starting, AgentRunState::Running)
                    | (AgentRunState::Starting, AgentRunState::Failed)
                    | (AgentRunState::Starting, AgentRunState::Aborted)
                    | (AgentRunState::Running, AgentRunState::AwaitingHuman)
                    | (AgentRunState::Running, AgentRunState::Completed)
                    | (AgentRunState::Running, AgentRunState::Failed)
                    | (AgentRunState::Running, AgentRunState::Aborted)
                    | (AgentRunState::AwaitingHuman, AgentRunState::Running)
                    | (AgentRunState::AwaitingHuman, AgentRunState::Failed)
                    | (AgentRunState::AwaitingHuman, AgentRunState::Aborted)
            );

        if allowed {
            Ok(())
        } else {
            Err(ProtocolError::invalid(self.as_str(), next.as_str()))
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests live at the public crate boundary: `panel_protocol::state::*` guards only.

    use crate::state::*;

    fn allowed(result: Result<(), ProtocolError>) {
        assert_eq!(result, Ok(()));
    }

    fn rejected(result: Result<(), ProtocolError>) {
        assert!(
            matches!(result, Err(ProtocolError::InvalidStateTransition { .. })),
            "expected ProtocolError::InvalidStateTransition, got {result:?}"
        );
    }

    #[test]
    fn stage2_fast_track_controls_worker_exploring_to_wait_decision() {
        rejected(
            Stage2SubState::WorkerExploring.can_transition_to(Stage2SubState::WaitDecision, false),
        );
        allowed(
            Stage2SubState::WorkerExploring.can_transition_to(Stage2SubState::WaitDecision, true),
        );
    }

    #[test]
    fn stage2_standard_mode_requires_blind_mcp_solving() {
        allowed(
            Stage2SubState::WorkerExploring.can_transition_to(Stage2SubState::McpSolving, false),
        );
        rejected(
            Stage2SubState::WorkerExploring.can_transition_to(Stage2SubState::McpSolving, true),
        );
    }

    #[test]
    fn stage2_permits_legal_recovery_transitions() {
        allowed(
            Stage2SubState::McpSolving.can_transition_to(Stage2SubState::FailedDegraded, false),
        );
        allowed(
            Stage2SubState::FailedDegraded.can_transition_to(Stage2SubState::McpSolving, false),
        );
        allowed(
            Stage2SubState::FailedDegraded
                .can_transition_to(Stage2SubState::WorkerComparing, false),
        );
        allowed(
            Stage2SubState::WaitDecision.can_transition_to(Stage2SubState::WorkerExploring, false),
        );
        allowed(Stage2SubState::WaitDecision.can_transition_to(Stage2SubState::McpSolving, false));
    }

    #[test]
    fn stage2_rejects_backward_and_terminal_transitions_out_of_spec_frozen() {
        for next in [
            Stage2SubState::WorkerExploring,
            Stage2SubState::McpSolving,
            Stage2SubState::WorkerComparing,
            Stage2SubState::WaitDecision,
            Stage2SubState::FailedDegraded,
        ] {
            rejected(Stage2SubState::SpecFrozen.can_transition_to(next, false));
            rejected(Stage2SubState::SpecFrozen.can_transition_to(next, true));
        }

        // Backward: once blind comparison started, the proposal stages cannot be re-entered.
        rejected(
            Stage2SubState::WorkerComparing.can_transition_to(Stage2SubState::McpSolving, false),
        );
        rejected(
            Stage2SubState::McpSolving.can_transition_to(Stage2SubState::WorkerExploring, false),
        );
    }

    #[test]
    fn stage2_transition_matrix_is_deterministic_for_every_pair() {
        use Stage2SubState::*;

        let states = [
            WorkerExploring,
            McpSolving,
            WorkerComparing,
            WaitDecision,
            SpecFrozen,
            FailedDegraded,
        ];

        for from in states {
            for to in states {
                for fast_track in [false, true] {
                    let expected = match (from, to) {
                        _ if from == to => true,
                        (WorkerExploring, McpSolving) => !fast_track,
                        (WorkerExploring, WaitDecision) => fast_track,
                        (McpSolving, WorkerComparing) => true,
                        (McpSolving, FailedDegraded) => true,
                        (WorkerComparing, WaitDecision) => true,
                        (WaitDecision, SpecFrozen) => true,
                        (WaitDecision, WorkerExploring) => true,
                        (WaitDecision, McpSolving) => true,
                        (FailedDegraded, McpSolving) => true,
                        (FailedDegraded, WorkerComparing) => true,
                        _ => false,
                    };

                    assert_eq!(
                        from.can_transition_to(to, fast_track).is_ok(),
                        expected,
                        "unexpected verdict for {from:?} -> {to:?} (fast_track = {fast_track})"
                    );
                }
            }
        }
    }

    #[test]
    fn ticket_status_enforces_two_phase_verification_pipeline() {
        use TicketStatus::*;

        let pipeline = [
            Pending,
            Ready,
            Running,
            VerifyingTicket,
            MergingIntegration,
            Succeeded,
        ];
        for pair in pipeline.windows(2) {
            allowed(pair[0].can_transition_to(pair[1]));
        }

        rejected(MergingIntegration.can_transition_to(VerifyingTicket));
        rejected(VerifyingTicket.can_transition_to(Ready));
    }

    #[test]
    fn ticket_status_permits_verification_retry_loops() {
        use TicketStatus::*;

        allowed(VerifyingTicket.can_transition_to(Running));
        allowed(MergingIntegration.can_transition_to(Running));

        // Phase B failure re-enters Phase A; the second pass then succeeds.
        let retry_loop = [
            Running,
            VerifyingTicket,
            MergingIntegration,
            Running,
            VerifyingTicket,
            MergingIntegration,
            Succeeded,
        ];
        for pair in retry_loop.windows(2) {
            allowed(pair[0].can_transition_to(pair[1]));
        }
    }

    #[test]
    fn ticket_status_rejects_verification_shortcuts() {
        use TicketStatus::*;

        rejected(Running.can_transition_to(Succeeded));
        rejected(VerifyingTicket.can_transition_to(Succeeded));
        rejected(Pending.can_transition_to(Running));
        rejected(Pending.can_transition_to(Succeeded));
        rejected(Ready.can_transition_to(Succeeded));
    }

    #[test]
    fn ticket_status_transition_matrix_is_deterministic_for_every_pair() {
        use TicketStatus::*;

        let legal_pairs = [
            (Pending, Ready),
            (Ready, Running),
            (Running, VerifyingTicket),
            (Running, Blocked),
            (Running, Failed),
            (Blocked, Running),
            (Blocked, Failed),
            (VerifyingTicket, Running),
            (VerifyingTicket, Failed),
            (VerifyingTicket, MergingIntegration),
            (MergingIntegration, Running),
            (MergingIntegration, Failed),
            (MergingIntegration, Succeeded),
        ];

        let states = [
            Pending,
            Ready,
            Running,
            VerifyingTicket,
            MergingIntegration,
            Succeeded,
            Blocked,
            Failed,
        ];

        for from in states {
            for to in states {
                let expected = from == to || legal_pairs.contains(&(from, to));
                assert_eq!(
                    from.can_transition_to(to).is_ok(),
                    expected,
                    "unexpected verdict for {from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn ticket_status_terminal_states_are_final() {
        use TicketStatus::*;

        for terminal in [Succeeded, Failed] {
            for next in [
                Pending,
                Ready,
                Running,
                VerifyingTicket,
                MergingIntegration,
                Succeeded,
                Blocked,
                Failed,
            ] {
                if next == terminal {
                    allowed(terminal.can_transition_to(next));
                } else {
                    rejected(terminal.can_transition_to(next));
                }
            }
        }
    }

    #[test]
    fn workflow_stage_advances_only_one_stage_forward() {
        use WorkflowStage::*;

        allowed(Discuss.can_transition_to(Specify));
        allowed(Specify.can_transition_to(Implement));
        allowed(Implement.can_transition_to(Accept));

        rejected(Discuss.can_transition_to(Implement));
        rejected(Discuss.can_transition_to(Accept));
        rejected(Implement.can_transition_to(Specify));
    }

    #[test]
    fn workflow_stage_accept_is_terminal() {
        use WorkflowStage::*;

        for next in [Discuss, Specify, Implement] {
            rejected(Accept.can_transition_to(next));
        }
    }

    #[test]
    fn agent_run_state_allows_bounded_lifecycle_with_human_wait() {
        use AgentRunState::*;

        allowed(Starting.can_transition_to(Running));
        allowed(Running.can_transition_to(AwaitingHuman));
        allowed(AwaitingHuman.can_transition_to(Running));
        allowed(Running.can_transition_to(Completed));

        rejected(Starting.can_transition_to(Completed));
        rejected(Starting.can_transition_to(AwaitingHuman));
        rejected(AwaitingHuman.can_transition_to(Completed));
    }

    #[test]
    fn agent_run_state_terminal_states_only_admit_idempotent_replay() {
        use AgentRunState::*;

        for terminal in [Completed, Failed, Aborted] {
            allowed(terminal.can_transition_to(terminal));
            for next in [Starting, Running, AwaitingHuman] {
                rejected(terminal.can_transition_to(next));
            }
        }
    }
}
