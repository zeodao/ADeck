//! Workflow state machines and their deterministic transition guards.
//!
//! Every state machine in the control plane lives here as a plain `enum` plus a pure
//! `can_transition_to` guard. `panel-hub`, `panel-worker`, and `panel-web` all call these
//! same guards, so an illegal jump is rejected identically on the server, the daemon, and the
//! browser — see `GLOSSARY.md` §2.
//!
//! Idempotent replay is handled upstream by `(worker_id, seq_id)` event deduplication, not by
//! the guards: a guard only admits the transitions its machine enumerates.
//!
//! # Decision D1 (`WorkflowStage`, `AgentRunState`)
//!
//! The matrices for these two machines are the decision D1 tables of the M1 spec, §2 "State
//! Machine Transition Matrix Decisions", so they are contract, not implementation detail:
//!
//! * `WorkflowStage`: strictly one step forward — `Discuss → Specify → Implement → Accept`.
//!   `Accept` is terminal.
//! * `AgentRunState`: `Starting → {Running, Failed, Aborted}`; `Running → {AwaitingHuman,
//!   Completed, Failed, Aborted}`; `AwaitingHuman → {Running, Failed, Aborted}`; `Completed`,
//!   `Failed`, and `Aborted` are terminal.
//!
//! Neither machine admits a self-transition. A change to either matrix is a spec change, so
//! update the §2 bullets and this module together.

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

/// Declares a state-machine enum whose wire spelling has exactly one source of truth.
///
/// Each variant is declared as `Variant => "wire_name"`; that literal feeds the serde tag, the
/// JSON Schema, and [`Self::as_str`] alike, so the JSON contract and the error text rendered by
/// [`ProtocolError::InvalidStateTransition`] cannot drift apart.
macro_rules! wire_state_enum {
    (
        $(#[$enum_meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident => $wire:literal,
            )*
        }
    ) => {
        $(#[$enum_meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        pub enum $name {
            $(
                $(#[$variant_meta])*
                #[serde(rename = $wire)]
                $variant,
            )*
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// Canonical wire name: the same literal serde and JSON Schema use.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)*
                }
            }
        }
    };
}

/// Turns a transition verdict and its endpoints into the guard's result type.
fn transition(allowed: bool, from: &'static str, to: &'static str) -> Result<(), ProtocolError> {
    if allowed {
        Ok(())
    } else {
        Err(ProtocolError::InvalidStateTransition { from, to })
    }
}

wire_state_enum! {
    /// The four macro phases of a requirement lifecycle, plus terminal cancellation.
    ///
    /// `Discuss` (Stage 1) → `Specify` (Stage 2) → `Implement` (Stage 3) → `Accept` (Stage 4),
    /// with any active stage able to transition to terminal `Cancelled`.
    pub enum WorkflowStage {
        /// Stage 1: requirement alignment.
        Discuss => "discuss",
        /// Stage 2: architecture, blind dual proposal, and ticket DAG.
        Specify => "specify",
        /// Stage 3: concurrent ticket execution with two-phase verification.
        Implement => "implement",
        /// Stage 4: sanitized acceptance sign-off.
        Accept => "accept",
        /// Explicit abandonment (`CancelBrief`); terminal.
        Cancelled => "cancelled",
    }
}

impl WorkflowStage {
    /// The workflow advances one stage at a time, plus `Accept → Implement` for Stage 4 rework
    /// (`Stage4Rework`), and any active stage may transition to terminal `Cancelled`.
    pub fn can_transition_to(self, next: WorkflowStage) -> Result<(), ProtocolError> {
        let allowed = matches!(
            (self, next),
            (WorkflowStage::Discuss, WorkflowStage::Specify)
                | (WorkflowStage::Specify, WorkflowStage::Implement)
                | (WorkflowStage::Implement, WorkflowStage::Accept)
                | (WorkflowStage::Accept, WorkflowStage::Implement)
                | (WorkflowStage::Discuss, WorkflowStage::Cancelled)
                | (WorkflowStage::Specify, WorkflowStage::Cancelled)
                | (WorkflowStage::Implement, WorkflowStage::Cancelled)
                | (WorkflowStage::Accept, WorkflowStage::Cancelled)
        );

        transition(allowed, self.as_str(), next.as_str())
    }
}

wire_state_enum! {
    /// The state machine inside Stage 2 (`Specify`), tracked per `(brief_id, proposal_round)`.
    ///
    /// Standard mode walks `WorkerExploring` → `McpSolving` → `WorkerComparing` → `WaitDecision`
    /// → `SpecFrozen`; fast-track mode skips the blind external proposal.
    pub enum Stage2SubState {
        /// Stage 2.1: read-only exploration and `WorkerProposal` authoring.
        WorkerExploring => "worker_exploring",
        /// Stage 2.1b: multi-round `/grill-with-docs` Q&A waiting for the Commander's answers.
        WaitGrillAnswer => "wait_grill_answer",
        /// Stage 2.1c: same persistent session finalizing `spec.md`, `issues/*.md`, and domain docs.
        WrappingUp => "wrapping_up",
        /// Stage 2.2: blind external `McpProposal` generation (skipped when `fast_track`).
        McpSolving => "mcp_solving",
        /// Stage 2.3: evidence-based reality checks and synthesis.
        WorkerComparing => "worker_comparing",
        /// The `Stage2SpecGate` decision package waits for the Commander.
        WaitDecision => "wait_decision",
        /// The approved spec and ticket DAG are frozen; Stage 3 may dispatch.
        SpecFrozen => "spec_frozen",
        /// The external `solution-mcp` failed; the Commander chooses retry or degrade.
        FailedDegraded => "failed_degraded",
    }
}

impl Stage2SubState {
    /// Guard for Stage 2 sub-state transitions.
    ///
    /// `fast_track` only affects the two transitions that leave `WorkerExploring`: standard
    /// requirements must pass through the blind external proposal, fast-track ones must not.
    /// `WorkerExploring → WorkerExploring` is the machine's only legal self-transition
    /// (idempotent retry or reconcile continuation); every other state rejects replay.
    pub fn can_transition_to(
        self,
        next: Stage2SubState,
        fast_track: bool,
    ) -> Result<(), ProtocolError> {
        let allowed = match (self, next) {
            (Stage2SubState::WorkerExploring, Stage2SubState::WorkerExploring) => true,
            (Stage2SubState::WorkerExploring, Stage2SubState::WaitGrillAnswer) => true,
            (Stage2SubState::WorkerExploring, Stage2SubState::FailedDegraded) => true,
            (Stage2SubState::WorkerExploring, Stage2SubState::McpSolving) => !fast_track,
            (Stage2SubState::WorkerExploring, Stage2SubState::WaitDecision) => fast_track,
            (Stage2SubState::WaitGrillAnswer, Stage2SubState::WorkerExploring) => true,
            (Stage2SubState::WaitGrillAnswer, Stage2SubState::WrappingUp) => true,
            (Stage2SubState::WaitGrillAnswer, Stage2SubState::McpSolving) => !fast_track,
            (Stage2SubState::WaitGrillAnswer, Stage2SubState::WorkerComparing) => fast_track,
            (Stage2SubState::WrappingUp, Stage2SubState::WaitDecision) => true,
            (Stage2SubState::WrappingUp, Stage2SubState::WorkerExploring) => true,
            (Stage2SubState::WrappingUp, Stage2SubState::FailedDegraded) => true,
            (Stage2SubState::WrappingUp, Stage2SubState::WrappingUp) => true,
            (Stage2SubState::McpSolving, Stage2SubState::WorkerComparing) => true,
            (Stage2SubState::McpSolving, Stage2SubState::FailedDegraded) => true,
            (Stage2SubState::WorkerComparing, Stage2SubState::WaitDecision) => true,
            (Stage2SubState::WaitDecision, Stage2SubState::SpecFrozen) => true,
            (Stage2SubState::WaitDecision, Stage2SubState::WorkerExploring) => true,
            (Stage2SubState::WaitDecision, Stage2SubState::McpSolving) => true,
            (Stage2SubState::FailedDegraded, Stage2SubState::McpSolving) => true,
            (Stage2SubState::FailedDegraded, Stage2SubState::WorkerComparing) => true,
            _ => false,
        };

        transition(allowed, self.as_str(), next.as_str())
    }
}

wire_state_enum! {
    /// The lifecycle state of a Stage 3 ticket.
    ///
    /// `Succeeded` is only reachable through both verification phases: `VerifyingTicket`
    /// (Phase A, ticket worktree) and `MergingIntegration` (Phase B, integration branch).
    pub enum TicketStatus {
        /// Waiting for an upstream `depends_on` ticket.
        Pending => "pending",
        /// All dependencies reached `Succeeded`; dispatchable to a worker worktree.
        Ready => "ready",
        /// A managed agent session is implementing the ticket.
        Running => "running",
        /// Phase A: `owned_paths` diff check plus `verify_cmds` in the ticket worktree.
        VerifyingTicket => "verifying_ticket",
        /// Phase B: merge into `panel/<brief_id>/integration` under `IntegrationMergeLock`.
        MergingIntegration => "merging_integration",
        /// Phase A and Phase B are both green and the integration pointer advanced.
        Succeeded => "succeeded",
        /// A blocking `AttentionCard` (Tier 2 gate or `ask_human_decision`) is open.
        Blocked => "blocked",
        /// Unrecoverable failure, or the retry budget is exhausted.
        Failed => "failed",
    }
}

impl TicketStatus {
    /// Guard for the Stage 3 ticket state machine.
    ///
    /// `Running → Succeeded`, `VerifyingTicket → Succeeded`, and `Pending → Running` are the
    /// forbidden shortcuts: no ticket is done without passing Phase A and Phase B. No ticket
    /// state replays itself.
    pub fn can_transition_to(self, next: TicketStatus) -> Result<(), ProtocolError> {
        let allowed = matches!(
            (self, next),
            (TicketStatus::Pending, TicketStatus::Ready)
                | (TicketStatus::Ready, TicketStatus::Running)
                | (TicketStatus::Running, TicketStatus::VerifyingTicket)
                | (TicketStatus::Running, TicketStatus::Blocked)
                | (TicketStatus::Running, TicketStatus::Failed)
                | (TicketStatus::Blocked, TicketStatus::Running)
                | (TicketStatus::Blocked, TicketStatus::Failed)
                // Phase A feedback loop and budget exhaustion.
                | (TicketStatus::VerifyingTicket, TicketStatus::Running)
                | (TicketStatus::VerifyingTicket, TicketStatus::Failed)
                // Phase A all green: acquire the integration merge lock.
                | (TicketStatus::VerifyingTicket, TicketStatus::MergingIntegration)
                // Phase B feedback loop and budget exhaustion.
                | (TicketStatus::MergingIntegration, TicketStatus::Running)
                | (TicketStatus::MergingIntegration, TicketStatus::Failed)
                | (TicketStatus::MergingIntegration, TicketStatus::Succeeded)
        );

        transition(allowed, self.as_str(), next.as_str())
    }
}

wire_state_enum! {
    /// The lifecycle of one agent run (managed session, or observed unmanaged session).
    pub enum AgentRunState {
        /// The process is being spawned and its profile injected.
        Starting => "starting",
        /// The agent is actively working on its turn.
        Running => "running",
        /// An interactive session is between turns waiting for the next prompt.
        Idle => "idle",
        /// A human decision (`AttentionCard`) is required before the run may continue.
        AwaitingHuman => "awaiting_human",
        /// The run finished successfully.
        Completed => "completed",
        /// The run ended with an unrecoverable error.
        Failed => "failed",
        /// The run was aborted (orphan reconcile, superseded round, or explicit abort).
        Aborted => "aborted",
    }
}

impl AgentRunState {
    /// Guard for the agent run state machine; see module decision D1 for the frozen matrix.
    pub fn can_transition_to(self, next: AgentRunState) -> Result<(), ProtocolError> {
        let allowed = matches!(
            (self, next),
            (AgentRunState::Starting, AgentRunState::Running)
                | (AgentRunState::Starting, AgentRunState::Idle)
                | (AgentRunState::Starting, AgentRunState::Failed)
                | (AgentRunState::Starting, AgentRunState::Aborted)
                | (AgentRunState::Running, AgentRunState::Idle)
                | (AgentRunState::Running, AgentRunState::AwaitingHuman)
                | (AgentRunState::Running, AgentRunState::Completed)
                | (AgentRunState::Running, AgentRunState::Failed)
                | (AgentRunState::Running, AgentRunState::Aborted)
                | (AgentRunState::Idle, AgentRunState::Running)
                | (AgentRunState::Idle, AgentRunState::AwaitingHuman)
                | (AgentRunState::Idle, AgentRunState::Completed)
                | (AgentRunState::Idle, AgentRunState::Failed)
                | (AgentRunState::Idle, AgentRunState::Aborted)
                | (AgentRunState::AwaitingHuman, AgentRunState::Running)
                | (AgentRunState::AwaitingHuman, AgentRunState::Failed)
                | (AgentRunState::AwaitingHuman, AgentRunState::Aborted)
        );

        transition(allowed, self.as_str(), next.as_str())
    }
}

#[cfg(test)]
mod tests {
    //! Tests live at the public crate boundary: `panel_protocol::state::*` guards only.
    //!
    //! Expected matrices are transcribed from the spec's enumerated transitions (and, for
    //! `WorkflowStage` / `AgentRunState`, from module decision D1) as explicit pair lists, never
    //! from the production `match` tables.

    use crate::state::*;

    macro_rules! assert_wire_names {
        ($($ty:ty),* $(,)?) => {
            $(
                for &variant in <$ty>::ALL {
                    assert_eq!(
                        serde_json::to_value(variant).expect("serialize variant"),
                        serde_json::Value::String(variant.as_str().to_string()),
                        "serde tag and as_str diverged for {}",
                        variant.as_str()
                    );
                }
            )*
        };
    }

    fn allowed(result: Result<(), ProtocolError>) {
        assert_eq!(result, Ok(()));
    }

    fn rejected(result: Result<(), ProtocolError>) {
        assert!(
            matches!(result, Err(ProtocolError::InvalidStateTransition { .. })),
            "expected ProtocolError::InvalidStateTransition, got {result:?}"
        );
    }

    /// Spec §2: transitions that hold regardless of `fast_track`.
    const STAGE2_ALWAYS_LEGAL: &[(Stage2SubState, Stage2SubState)] = &[
        // "WorkerExploring → WorkerExploring: Valid (idempotent retry / reconcile continuation)"
        (
            Stage2SubState::WorkerExploring,
            Stage2SubState::WorkerExploring,
        ),
        (
            Stage2SubState::WorkerExploring,
            Stage2SubState::WaitGrillAnswer,
        ),
        (
            Stage2SubState::WorkerExploring,
            Stage2SubState::FailedDegraded,
        ),
        (
            Stage2SubState::WaitGrillAnswer,
            Stage2SubState::WorkerExploring,
        ),
        (Stage2SubState::WaitGrillAnswer, Stage2SubState::WrappingUp),
        (Stage2SubState::WrappingUp, Stage2SubState::WaitDecision),
        (Stage2SubState::WrappingUp, Stage2SubState::WorkerExploring),
        (Stage2SubState::WrappingUp, Stage2SubState::FailedDegraded),
        (Stage2SubState::WrappingUp, Stage2SubState::WrappingUp),
        (Stage2SubState::McpSolving, Stage2SubState::WorkerComparing),
        (Stage2SubState::McpSolving, Stage2SubState::FailedDegraded),
        (
            Stage2SubState::WorkerComparing,
            Stage2SubState::WaitDecision,
        ),
        (Stage2SubState::WaitDecision, Stage2SubState::SpecFrozen),
        (
            Stage2SubState::WaitDecision,
            Stage2SubState::WorkerExploring,
        ),
        (Stage2SubState::WaitDecision, Stage2SubState::McpSolving),
        (Stage2SubState::FailedDegraded, Stage2SubState::McpSolving),
        (
            Stage2SubState::FailedDegraded,
            Stage2SubState::WorkerComparing,
        ),
    ];

    /// Spec §2: transitions valid only when `fast_track == false`.
    const STAGE2_STANDARD_MODE_ONLY: &[(Stage2SubState, Stage2SubState)] = &[
        (Stage2SubState::WorkerExploring, Stage2SubState::McpSolving),
        (Stage2SubState::WaitGrillAnswer, Stage2SubState::McpSolving),
    ];

    /// Spec §2: transitions valid only when `fast_track == true`.
    const STAGE2_FAST_TRACK_ONLY: &[(Stage2SubState, Stage2SubState)] = &[
        (
            Stage2SubState::WorkerExploring,
            Stage2SubState::WaitDecision,
        ),
        (
            Stage2SubState::WaitGrillAnswer,
            Stage2SubState::WorkerComparing,
        ),
    ];

    /// Spec §2: the Stage 3 ticket pipeline, its recovery edges, and both verification retry loops.
    const TICKET_LEGAL: &[(TicketStatus, TicketStatus)] = &[
        (TicketStatus::Pending, TicketStatus::Ready),
        (TicketStatus::Ready, TicketStatus::Running),
        (TicketStatus::Running, TicketStatus::VerifyingTicket),
        (TicketStatus::Running, TicketStatus::Blocked),
        (TicketStatus::Running, TicketStatus::Failed),
        (TicketStatus::Blocked, TicketStatus::Running),
        (TicketStatus::Blocked, TicketStatus::Failed),
        (TicketStatus::VerifyingTicket, TicketStatus::Running),
        (TicketStatus::VerifyingTicket, TicketStatus::Failed),
        (
            TicketStatus::VerifyingTicket,
            TicketStatus::MergingIntegration,
        ),
        (TicketStatus::MergingIntegration, TicketStatus::Running),
        (TicketStatus::MergingIntegration, TicketStatus::Failed),
        (TicketStatus::MergingIntegration, TicketStatus::Succeeded),
    ];

    /// Workflow advances one stage at a time, plus `Accept → Implement` for Stage 4 rework,
    /// and any active stage may transition to terminal `Cancelled`.
    const WORKFLOW_LEGAL: &[(WorkflowStage, WorkflowStage)] = &[
        (WorkflowStage::Discuss, WorkflowStage::Specify),
        (WorkflowStage::Specify, WorkflowStage::Implement),
        (WorkflowStage::Implement, WorkflowStage::Accept),
        (WorkflowStage::Accept, WorkflowStage::Implement),
        (WorkflowStage::Discuss, WorkflowStage::Cancelled),
        (WorkflowStage::Specify, WorkflowStage::Cancelled),
        (WorkflowStage::Implement, WorkflowStage::Cancelled),
        (WorkflowStage::Accept, WorkflowStage::Cancelled),
    ];

    /// Decision D1: the agent run lifecycle, with `Completed` / `Failed` / `Aborted` terminal.
    const AGENT_RUN_LEGAL: &[(AgentRunState, AgentRunState)] = &[
        (AgentRunState::Starting, AgentRunState::Running),
        (AgentRunState::Starting, AgentRunState::Idle),
        (AgentRunState::Starting, AgentRunState::Failed),
        (AgentRunState::Starting, AgentRunState::Aborted),
        (AgentRunState::Running, AgentRunState::Idle),
        (AgentRunState::Running, AgentRunState::AwaitingHuman),
        (AgentRunState::Running, AgentRunState::Completed),
        (AgentRunState::Running, AgentRunState::Failed),
        (AgentRunState::Running, AgentRunState::Aborted),
        (AgentRunState::Idle, AgentRunState::Running),
        (AgentRunState::Idle, AgentRunState::AwaitingHuman),
        (AgentRunState::Idle, AgentRunState::Completed),
        (AgentRunState::Idle, AgentRunState::Failed),
        (AgentRunState::Idle, AgentRunState::Aborted),
        (AgentRunState::AwaitingHuman, AgentRunState::Running),
        (AgentRunState::AwaitingHuman, AgentRunState::Failed),
        (AgentRunState::AwaitingHuman, AgentRunState::Aborted),
    ];

    #[test]
    fn wire_tags_and_as_str_share_one_source_of_truth() {
        assert_wire_names!(WorkflowStage, Stage2SubState, TicketStatus, AgentRunState);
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
        for next in Stage2SubState::ALL {
            rejected(Stage2SubState::SpecFrozen.can_transition_to(*next, false));
            rejected(Stage2SubState::SpecFrozen.can_transition_to(*next, true));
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
    fn stage2_only_worker_exploring_and_wrapping_up_replay_themselves() {
        for &state in Stage2SubState::ALL {
            let expected = matches!(
                state,
                Stage2SubState::WorkerExploring | Stage2SubState::WrappingUp
            );
            for fast_track in [false, true] {
                assert_eq!(
                    state.can_transition_to(state, fast_track).is_ok(),
                    expected,
                    "self-transition verdict for {state:?} (fast_track = {fast_track})"
                );
            }
        }
    }

    #[test]
    fn stage2_conversational_grill_and_wrapping_up_edges() {
        for fast_track in [false, true] {
            allowed(
                Stage2SubState::WorkerExploring
                    .can_transition_to(Stage2SubState::WaitGrillAnswer, fast_track),
            );
            allowed(
                Stage2SubState::WorkerExploring
                    .can_transition_to(Stage2SubState::FailedDegraded, fast_track),
            );
            allowed(
                Stage2SubState::WaitGrillAnswer
                    .can_transition_to(Stage2SubState::WrappingUp, fast_track),
            );
            allowed(
                Stage2SubState::WrappingUp
                    .can_transition_to(Stage2SubState::WaitDecision, fast_track),
            );
            allowed(
                Stage2SubState::WrappingUp
                    .can_transition_to(Stage2SubState::WorkerExploring, fast_track),
            );
            allowed(
                Stage2SubState::WrappingUp
                    .can_transition_to(Stage2SubState::FailedDegraded, fast_track),
            );
            allowed(
                Stage2SubState::WaitDecision
                    .can_transition_to(Stage2SubState::SpecFrozen, fast_track),
            );
            allowed(
                Stage2SubState::WaitDecision
                    .can_transition_to(Stage2SubState::WorkerExploring, fast_track),
            );
            rejected(
                Stage2SubState::WaitGrillAnswer
                    .can_transition_to(Stage2SubState::SpecFrozen, fast_track),
            );
            rejected(
                Stage2SubState::WrappingUp
                    .can_transition_to(Stage2SubState::SpecFrozen, fast_track),
            );
        }
    }

    #[test]
    fn stage2_transition_matrix_matches_the_spec_bullets() {
        for &(from, to) in STAGE2_ALWAYS_LEGAL {
            for fast_track in [false, true] {
                allowed(from.can_transition_to(to, fast_track));
            }
        }
        for &(from, to) in STAGE2_STANDARD_MODE_ONLY {
            allowed(from.can_transition_to(to, false));
            rejected(from.can_transition_to(to, true));
        }
        for &(from, to) in STAGE2_FAST_TRACK_ONLY {
            allowed(from.can_transition_to(to, true));
            rejected(from.can_transition_to(to, false));
        }
    }

    #[test]
    fn stage2_rejects_every_transition_the_spec_does_not_enumerate() {
        for &from in Stage2SubState::ALL {
            for &to in Stage2SubState::ALL {
                for fast_track in [false, true] {
                    let expected = STAGE2_ALWAYS_LEGAL.contains(&(from, to))
                        || (!fast_track && STAGE2_STANDARD_MODE_ONLY.contains(&(from, to)))
                        || (fast_track && STAGE2_FAST_TRACK_ONLY.contains(&(from, to)));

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
    fn ticket_status_never_replays_itself() {
        for &state in TicketStatus::ALL {
            rejected(state.can_transition_to(state));
        }
    }

    #[test]
    fn ticket_status_transition_matrix_matches_the_spec_bullets() {
        for &(from, to) in TICKET_LEGAL {
            allowed(from.can_transition_to(to));
        }
    }

    #[test]
    fn ticket_status_rejects_every_transition_the_spec_does_not_enumerate() {
        for &from in TicketStatus::ALL {
            for &to in TicketStatus::ALL {
                assert_eq!(
                    from.can_transition_to(to).is_ok(),
                    TICKET_LEGAL.contains(&(from, to)),
                    "unexpected verdict for {from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn ticket_status_terminal_states_are_final() {
        use TicketStatus::*;

        for terminal in [Succeeded, Failed] {
            for &next in TicketStatus::ALL {
                rejected(terminal.can_transition_to(next));
            }
        }
    }

    #[test]
    fn workflow_stage_advances_only_one_stage_forward() {
        use WorkflowStage::*;

        for &(from, to) in WORKFLOW_LEGAL {
            allowed(from.can_transition_to(to));
        }

        rejected(Discuss.can_transition_to(Implement));
        rejected(Discuss.can_transition_to(Accept));
        rejected(Implement.can_transition_to(Specify));
    }

    #[test]
    fn workflow_stage_matrix_matches_decision_d1_without_replay() {
        for &from in WorkflowStage::ALL {
            for &to in WorkflowStage::ALL {
                assert_eq!(
                    from.can_transition_to(to).is_ok(),
                    WORKFLOW_LEGAL.contains(&(from, to)),
                    "unexpected verdict for {from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn workflow_stage_accept_only_allows_rework_to_implement_or_cancelled() {
        use WorkflowStage::*;

        allowed(Accept.can_transition_to(Implement));
        allowed(Accept.can_transition_to(Cancelled));
        for next in [Discuss, Specify, Accept] {
            rejected(Accept.can_transition_to(next));
        }
    }

    #[test]
    fn workflow_stage_cancelled_is_reachable_from_active_stages_and_is_terminal() {
        use WorkflowStage::*;

        for active in [Discuss, Specify, Implement, Accept] {
            allowed(active.can_transition_to(Cancelled));
        }
        for &next in WorkflowStage::ALL {
            rejected(Cancelled.can_transition_to(next));
        }
    }

    #[test]
    fn agent_run_state_allows_bounded_lifecycle_with_human_wait() {
        use AgentRunState::*;

        for &(from, to) in AGENT_RUN_LEGAL {
            allowed(from.can_transition_to(to));
        }

        rejected(Starting.can_transition_to(Completed));
        rejected(Starting.can_transition_to(AwaitingHuman));
        rejected(AwaitingHuman.can_transition_to(Completed));
        rejected(AwaitingHuman.can_transition_to(Idle));
        rejected(Idle.can_transition_to(Idle));
        rejected(Idle.can_transition_to(Starting));
    }

    #[test]
    fn agent_run_state_terminal_states_reject_reentry_and_replay() {
        use AgentRunState::*;

        for terminal in [Completed, Failed, Aborted] {
            for &next in AgentRunState::ALL {
                rejected(terminal.can_transition_to(next));
            }
        }
    }

    #[test]
    fn agent_run_state_matrix_matches_decision_d1_without_replay() {
        for &from in AgentRunState::ALL {
            for &to in AgentRunState::ALL {
                assert_eq!(
                    from.can_transition_to(to).is_ok(),
                    AGENT_RUN_LEGAL.contains(&(from, to)),
                    "unexpected verdict for {from:?} -> {to:?}"
                );
            }
        }
    }
}
