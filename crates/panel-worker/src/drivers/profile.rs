//! The role profile a managed session is spawned for.
//!
//! A profile is not a prompt suggestion; it is a process-level configuration. `Stage2ReadOnly`
//! physically unloads the mutating tools from the `pi` process, so a Stage 2 exploration agent
//! cannot write a file or run `bash` even if its prompt is subverted. `ImplementFlowOrchestrator`
//! keeps the full tool set (including L1 `ask_human_decision`) and delegates Stage 3 execution to
//! session-mode `/pi-matt-implement-flow` (`ADR-0014`).
//!
//! # Decision: the `PANEL_PROFILE` spelling for Stage 2
//!
//! Two repo specs disagree. `docs/specs/m6-agent-plugins.md` §2 "Environment Variables Injected by
//! `PiDriver`" and its L2 good-test example both list `stage2_explore` / `stage2_compare`, while
//! `docs/specs/stage2-dual-proposal.md` line 72 and m6 User Story 3 mention `stage2_ro`.
//!
//! This module follows the m6 §2 env list, because that section is the ticket's own contract and
//! the ticket never mentions `stage2_ro`. The same spec's User Story 3 is loose prose, and
//! `stage2-dual-proposal.md` predates the explore/compare split that the comparison round needs
//! (a single `stage2_ro` cannot distinguish Stage 2.1 from Stage 2.3).
//!
//! The strings below are the contract for L1 `pi-panel-bridge` (ticket #15): it must key tool
//! registration on `stage2_explore` / `stage2_compare` / `stage3_ticket`, or a Stage 2 session
//! registers no `git_ro_query` / `submit_stage2_*` tools. The stale line in
//! `docs/specs/stage2-dual-proposal.md` is outside this ticket's owned paths and still needs a
//! follow-up doc fix.

/// The built-in tools a `Stage2ReadOnly` session is allowed to keep.
///
/// Stage 2 exists to read and reason. `bash`, `edit`, and `write` are deliberately absent: the
/// read-only Git access Stage 2 needs comes from the L1 `git_ro_query` tool, not from a shell.
pub const STAGE2_READ_ONLY_TOOLS: [&str; 4] = ["read", "grep", "find", "ls"];

/// The L1 extension tool that gives Stage 2 its read-only view of the repository.
pub const STAGE2_GIT_QUERY_TOOL: &str = "git_ro_query";

/// The L1 extension tool the Stage 2.1 exploration round submits its artifact through.
pub const STAGE2_EXPLORE_SUBMIT_TOOL: &str = "submit_stage2_explore";

/// The L1 extension tool the Stage 2.3 comparison round submits its artifact through.
pub const STAGE2_COMPARE_SUBMIT_TOOL: &str = "submit_stage2_compare";

/// The role a managed session plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSessionProfile {
    /// A Stage 2 exploration session: read-only, either the Worker's own proposal round or the
    /// comparison round that follows `McpProposal` generation.
    Stage2ReadOnly {
        /// The 1-based Stage 2 `proposal_round` this session belongs to.
        round: u32,
        /// True for the Stage 2.3 comparison round, false for the Stage 2.1 exploration round.
        is_compare: bool,
    },
    /// A Stage 2 persistent `/grill-with-docs` session (`ADR-0020`).
    Stage2Grill {
        /// Owning requirement brief identifier, injected as `PANEL_BRIEF_ID` and used to scope `.scratch/<brief_id>/**`.
        brief_id: String,
    },
    /// A Stage 3 `/pi-matt-implement-flow` orchestrator session (`ADR-0014`).
    ImplementFlowOrchestrator,
}

impl AgentSessionProfile {
    /// The `PANEL_PROFILE` value the L1 `pi-panel-bridge` extension switches on.
    pub fn panel_profile(&self) -> &'static str {
        match self {
            AgentSessionProfile::Stage2ReadOnly {
                is_compare: false, ..
            } => "stage2_explore",
            AgentSessionProfile::Stage2ReadOnly {
                is_compare: true, ..
            } => "stage2_compare",
            AgentSessionProfile::Stage2Grill { .. } => "stage2_grill",
            AgentSessionProfile::ImplementFlowOrchestrator => "implement_flow_orchestrator",
        }
    }

    /// The tool allowlist this profile may keep, or `None` when the session keeps the full set.
    ///
    /// `ImplementFlowOrchestrator` returns `None` deliberately: `pi --tools` replaces the whole
    /// selection, and the orchestrator needs the L1 `ask_human_decision` tool as well as the
    /// built-ins (`bash`, `read`, `edit`, `write`, …) to run `/pi-matt-implement-flow`.
    ///
    /// `Stage2ReadOnly` must name its L1 tools explicitly for the same reason: `--tools` replaces
    /// the whole selection, so a list of the four built-ins alone strips `git_ro_query` and
    /// `submit_stage2_*` from a real `pi@1.7.0` — leaving the session with no way to read Git and no
    /// way to submit, which is exactly the Stage 2 dead end this list exists to prevent.
    pub fn tool_allowlist(&self) -> Option<String> {
        match self {
            AgentSessionProfile::Stage2ReadOnly { is_compare, .. } => {
                let submit = if *is_compare {
                    STAGE2_COMPARE_SUBMIT_TOOL
                } else {
                    STAGE2_EXPLORE_SUBMIT_TOOL
                };
                Some(format!(
                    "{},{STAGE2_GIT_QUERY_TOOL},{submit}",
                    STAGE2_READ_ONLY_TOOLS.join(",")
                ))
            }
            AgentSessionProfile::Stage2Grill { .. } => None,
            AgentSessionProfile::ImplementFlowOrchestrator => None,
        }
    }
}
