//! The role profile a managed session is spawned for.
//!
//! A profile is not a prompt suggestion; it is a process-level configuration. `Stage2ReadOnly`
//! physically unloads the mutating tools from the `pi` process, so a Stage 2 exploration agent
//! cannot write a file or run `bash` even if its prompt is subverted. `Stage3Ticket` keeps the
//! full tool set (a ticket is supposed to edit code) and instead scopes *where* it may write via
//! `PANEL_OWNED_PATHS`, enforced by the L1 `tool_call` hook.

use serde::{Deserialize, Serialize};

/// The built-in tools a `Stage2ReadOnly` session is allowed to keep.
///
/// Stage 2 exists to read and reason. `bash`, `edit`, and `write` are deliberately absent: the
/// read-only Git access Stage 2 needs comes from the L1 `git_ro_query` tool, not from a shell.
pub const STAGE2_READ_ONLY_TOOLS: [&str; 4] = ["read", "grep", "find", "ls"];

/// The role a managed session plays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentSessionProfile {
    /// A Stage 2 exploration session: read-only, either the Worker's own proposal round or the
    /// comparison round that follows `McpProposal` generation.
    Stage2ReadOnly {
        /// The 1-based Stage 2 `proposal_round` this session belongs to.
        round: u32,
        /// True for the Stage 2.3 comparison round, false for the Stage 2.1 exploration round.
        is_compare: bool,
    },
    /// A Stage 3 ticket implementation session.
    Stage3Ticket {
        /// The ticket being implemented.
        ticket_id: String,
        /// The glob patterns this ticket exclusively owns.
        owned_paths: Vec<String>,
    },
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
            AgentSessionProfile::Stage3Ticket { .. } => "stage3_ticket",
        }
    }

    /// The tool allowlist this profile may keep, or `None` when the session keeps the full set.
    ///
    /// `Stage3Ticket` returns `None` deliberately: `pi --tools` replaces the whole selection, and
    /// a Stage 3 session needs the L1 extension tools (`ask_human_decision`, …) as well as the
    /// built-ins, so narrowing the list here would silently disable them.
    pub fn tool_allowlist(&self) -> Option<String> {
        match self {
            AgentSessionProfile::Stage2ReadOnly { .. } => Some(STAGE2_READ_ONLY_TOOLS.join(",")),
            AgentSessionProfile::Stage3Ticket { .. } => None,
        }
    }

    /// The glob patterns this session may write, for `Stage3Ticket` only.
    pub fn owned_paths(&self) -> Option<&[String]> {
        match self {
            AgentSessionProfile::Stage2ReadOnly { .. } => None,
            AgentSessionProfile::Stage3Ticket { owned_paths, .. } => Some(owned_paths),
        }
    }

    /// The Stage 2 round, when this is a Stage 2 session.
    pub fn round(&self) -> Option<u32> {
        match self {
            AgentSessionProfile::Stage2ReadOnly { round, .. } => Some(*round),
            AgentSessionProfile::Stage3Ticket { .. } => None,
        }
    }
}
