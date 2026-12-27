//! The canonical `id` of every `AttentionCard` option the control plane routes.
//!
//! A card's option ids are wire vocabulary, not labels: `panel-hub` decides what a resolution
//! *means* by matching `AttentionResolution::chosen_option_id`, and `panel-web` sends an id back
//! when the Commander picks an option. Both sides currently carry **their own copies** of this
//! vocabulary — `crates/panel-hub/src/workflow_engine.rs` (ticket 24's path) and
//! `packages/panel-web/src/views/**`, i.e. `SpecStudio.tsx` and `PipelineDagBoard.tsx` (ticket 30's
//! path) — and this module is where it is meant to come from (`docs/adr/0008` §7 asked M1 to
//! generate it, which `export_schemas` now does). Until those two tickets switch their views and
//! the Hub engine over, the values here are the transitional single source of truth: the Rust
//! constants generate the TypeScript ones, and the copies that still exist are expected to be
//! deleted, not extended.
//!
//! [`CARD_OPTION_CONSTANTS`] is the export list: the generated
//! `schemas/typescript/panel-protocol.d.ts` declares one `export const` per entry, in this order.

/// One exported card option: the TypeScript identifier to emit and the wire id it stands for.
///
/// The name is derived from the constant's own identifier by `stringify!`, so a rename cannot
/// leave a stale string behind, and the named fields mean no reader has to remember which half of
/// a tuple is which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardOptionConstant {
    /// The exported TypeScript identifier, identical to the Rust constant's name.
    pub name: &'static str,
    /// The `AttentionOption::option_id` value the control plane routes.
    pub option_id: &'static str,
}

/// Declares the card option constants once and derives the export list from them.
macro_rules! card_options {
    ($(
        $(#[$meta:meta])*
        $name:ident => $value:literal,
    )*) => {
        $(
            $(#[$meta])*
            pub const $name: &str = $value;
        )*

        /// Every card option id, in declaration order.
        ///
        /// This is the list `export_schemas` renders into
        /// `schemas/typescript/panel-protocol.d.ts`, so a new option id cannot reach the console
        /// without being declared here first.
        pub const CARD_OPTION_CONSTANTS: &[CardOptionConstant] = &[
            $(
                CardOptionConstant {
                    name: stringify!($name),
                    option_id: $name,
                },
            )*
        ];
    };
}

card_options! {
    /// Stage 2: submit answers to the current grill round and continue exploring (`grill_round + 1`).
    CARD_OPTION_CONTINUE_GRILL => "continue_grill",
    /// Stage 2: finalize the grill Q&A ledger and proceed to blind MCP / comparison.
    CARD_OPTION_FINISH_GRILL => "finish_grill",
    /// Stage 2: approve the decision package and freeze the spec (`SpecFrozen`).
    CARD_OPTION_APPROVE_AND_FREEZE => "approve_and_freeze",
    /// Stage 2: send the round back for a fresh exploration (`round + 1`).
    CARD_OPTION_REJECT_AND_RE_EXPLORE => "reject_and_re_explore",
    /// Stage 2: keep the Worker's proposal and refresh only the blind external one (`round + 1`).
    CARD_OPTION_REFINE_MCP_SOLUTION => "refine_mcp_solution",
    /// Stage 2: retry `McpSolving`, keeping the round.
    CARD_OPTION_RETRY_MCP => "retry_mcp",
    /// Stage 2: drop the blind proposal and let the Worker synthesise from its own proposal alone.
    CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL => "degrade_to_single_proposal",
    /// Stage 2: re-run the 2.1/2.3 step a lost Worker session was supposed to deliver.
    CARD_OPTION_RETRY_STAGE2_SESSION => "retry_stage2_session",
    /// Stage 4: merge the integration branch into the target branch.
    CARD_OPTION_ACCEPT_AND_MERGE => "accept_and_merge",
    /// Stage 4: archive the integration commit as a tag instead of merging it.
    CARD_OPTION_ACCEPT_AND_TAG => "accept_and_tag",
    /// Tier 2: allow the gated operation once.
    CARD_OPTION_TIER2_APPROVE => "tier2_approve",
    /// Tier 2: refuse the gated operation.
    CARD_OPTION_TIER2_DENY => "tier2_deny",
    /// Stage 2->3 pre-flight: commit all dirty files before creating the integration branch.
    CARD_OPTION_PREFLIGHT_COMMIT_ALL => "commit_all",
    /// Stage 2->3 pre-flight: stash unrelated dirty files and commit only brief domain docs.
    CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS => "stash_unrelated_and_commit_docs",
    /// Stage 2->3 pre-flight: retry pre-flight check after manual cleanup.
    CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP => "retry_after_manual_cleanup",
    /// Stage 4: reject the acceptance bundle and rework on `panel/<brief_id>/integration`.
    CARD_OPTION_STAGE4_REJECT_AND_REWORK => "stage4_reject_and_rework",
    /// Stage 4 conflict card: run the conflict-resolution agent on the integration branch
    /// (`docs/merge-conflict-policy.md`: whitelist docs are unioned, everything else asks).
    CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT => "resolve_conflict_with_agent",
    /// Stage 4 conflict card: the Commander resolved the conflict on the integration branch by
    /// hand, so the Worker re-runs acceptance on the new head and re-offers the bundle.
    CARD_OPTION_CONFLICT_RESOLVED_RETRY => "conflict_resolved_retry",
    /// Stage 3 recovery: resume an interrupted `/pi-matt-implement-flow` run from disk state.
    CARD_OPTION_STAGE3_COLD_RESUME => "stage3_cold_resume",
    /// Requirement cancellation: abort sessions and clean up worktrees/branches for the brief.
    CARD_OPTION_CANCEL_BRIEF => "cancel_brief",
    /// Unmanaged notice: dismiss a non-blocking notification or interactive-idle notice.
    CARD_OPTION_DISMISS_NOTICE => "dismiss_notice",
    /// Unmanaged interactive-idle (`pi` only): send a remote reply as the next user message.
    CARD_OPTION_REPLY_UNMANAGED_PI => "reply_unmanaged_pi",
    /// Unmanaged long tool: snooze the >1h tool reminder for another interval.
    CARD_OPTION_SNOOZE_LONG_TOOL => "snooze_long_tool",
    /// Unmanaged unexpected stop: acknowledge an unmanaged process crash alert.
    CARD_OPTION_ACK_UNEXPECTED_STOP => "ack_unexpected_stop",
    /// Worker offline: acknowledge a Worker poll-timeout alert.
    CARD_OPTION_ACK_WORKER_OFFLINE => "ack_worker_offline",
    /// Stage 2 conversational grill: send a natural-language reply and continue exploring.
    CARD_OPTION_REPLY_GRILL => "reply_grill",
    /// Stage 2 conversational grill: finalize spec.md, issues/*.md, and domain docs.
    CARD_OPTION_WRAP_UP_GRILL => "wrap_up_grill",
    /// Stage 2 spec gate: return the spec snapshot to the persistent grill session for revision.
    CARD_OPTION_RETURN_TO_GRILL => "return_to_grill",
    /// Worktree cleanup alert: retry removing residual worktree directories, symlinks, or branches.
    CARD_OPTION_RETRY_WORKTREE_CLEANUP => "retry_worktree_cleanup",
    /// Worktree cleanup alert: dismiss the alert without retrying cleanup.
    CARD_OPTION_DISMISS_WORKTREE_CLEANUP => "dismiss_worktree_cleanup",
    /// Human decision cards: supply a mutually exclusive free-form Commander directive in resolution.note.
    CARD_OPTION_CUSTOM_DECISION => "custom_decision",
}

/// Canonical option ids for an [`AttentionKind::WorktreeCleanupFailed`](crate::AttentionKind::WorktreeCleanupFailed) card.
pub fn worktree_cleanup_failed_options() -> Vec<String> {
    vec![
        CARD_OPTION_RETRY_WORKTREE_CLEANUP.to_string(),
        CARD_OPTION_DISMISS_WORKTREE_CLEANUP.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exported() -> Vec<(&'static str, &'static str)> {
        CARD_OPTION_CONSTANTS
            .iter()
            .map(|option| (option.name, option.option_id))
            .collect()
    }

    /// The exported vocabulary is exactly the ten ids the Hub routes, with the values the console
    /// already sends: a rename here is a wire change and must break this test.
    #[test]
    fn the_card_option_vocabulary_is_the_routed_set() {
        assert_eq!(
            exported(),
            vec![
                ("CARD_OPTION_CONTINUE_GRILL", "continue_grill"),
                ("CARD_OPTION_FINISH_GRILL", "finish_grill"),
                ("CARD_OPTION_APPROVE_AND_FREEZE", "approve_and_freeze"),
                ("CARD_OPTION_REJECT_AND_RE_EXPLORE", "reject_and_re_explore"),
                ("CARD_OPTION_REFINE_MCP_SOLUTION", "refine_mcp_solution"),
                ("CARD_OPTION_RETRY_MCP", "retry_mcp"),
                (
                    "CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL",
                    "degrade_to_single_proposal"
                ),
                ("CARD_OPTION_RETRY_STAGE2_SESSION", "retry_stage2_session"),
                ("CARD_OPTION_ACCEPT_AND_MERGE", "accept_and_merge"),
                ("CARD_OPTION_ACCEPT_AND_TAG", "accept_and_tag"),
                ("CARD_OPTION_TIER2_APPROVE", "tier2_approve"),
                ("CARD_OPTION_TIER2_DENY", "tier2_deny"),
                ("CARD_OPTION_PREFLIGHT_COMMIT_ALL", "commit_all"),
                (
                    "CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS",
                    "stash_unrelated_and_commit_docs"
                ),
                (
                    "CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP",
                    "retry_after_manual_cleanup"
                ),
                (
                    "CARD_OPTION_STAGE4_REJECT_AND_REWORK",
                    "stage4_reject_and_rework"
                ),
                (
                    "CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT",
                    "resolve_conflict_with_agent"
                ),
                (
                    "CARD_OPTION_CONFLICT_RESOLVED_RETRY",
                    "conflict_resolved_retry"
                ),
                ("CARD_OPTION_STAGE3_COLD_RESUME", "stage3_cold_resume"),
                ("CARD_OPTION_CANCEL_BRIEF", "cancel_brief"),
                ("CARD_OPTION_DISMISS_NOTICE", "dismiss_notice"),
                ("CARD_OPTION_REPLY_UNMANAGED_PI", "reply_unmanaged_pi"),
                ("CARD_OPTION_SNOOZE_LONG_TOOL", "snooze_long_tool"),
                ("CARD_OPTION_ACK_UNEXPECTED_STOP", "ack_unexpected_stop"),
                ("CARD_OPTION_ACK_WORKER_OFFLINE", "ack_worker_offline"),
                ("CARD_OPTION_REPLY_GRILL", "reply_grill"),
                ("CARD_OPTION_WRAP_UP_GRILL", "wrap_up_grill"),
                ("CARD_OPTION_RETURN_TO_GRILL", "return_to_grill"),
                (
                    "CARD_OPTION_RETRY_WORKTREE_CLEANUP",
                    "retry_worktree_cleanup"
                ),
                (
                    "CARD_OPTION_DISMISS_WORKTREE_CLEANUP",
                    "dismiss_worktree_cleanup"
                ),
                ("CARD_OPTION_CUSTOM_DECISION", "custom_decision"),
            ]
        );
    }

    /// Two options sharing an id would be indistinguishable to a resolution match, and a
    /// duplicated constant name would not compile in TypeScript.
    #[test]
    fn every_card_option_id_and_constant_name_is_unique() {
        let mut names: Vec<&str> = Vec::new();
        let mut ids: Vec<&str> = Vec::new();

        for option in CARD_OPTION_CONSTANTS {
            assert!(
                !names.contains(&option.name),
                "{} is exported twice",
                option.name
            );
            assert!(
                !ids.contains(&option.option_id),
                "{} is exported twice",
                option.option_id
            );
            assert!(
                option.name.starts_with("CARD_OPTION_"),
                "{} follows the exported naming convention",
                option.name
            );
            assert!(
                option
                    .option_id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "{} is a snake_case wire id",
                option.option_id
            );
            names.push(option.name);
            ids.push(option.option_id);
        }

        assert_eq!(names.len(), 31, "the Hub routes thirty-one card options");
    }

    /// The exported name is the constant's own identifier, so the generated TypeScript cannot drift
    /// from the Rust item it names.
    #[test]
    fn an_export_name_is_the_identifier_of_its_constant() {
        for (option, constant) in CARD_OPTION_CONSTANTS.iter().zip([
            CARD_OPTION_CONTINUE_GRILL,
            CARD_OPTION_FINISH_GRILL,
            CARD_OPTION_APPROVE_AND_FREEZE,
            CARD_OPTION_REJECT_AND_RE_EXPLORE,
            CARD_OPTION_REFINE_MCP_SOLUTION,
            CARD_OPTION_RETRY_MCP,
            CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
            CARD_OPTION_RETRY_STAGE2_SESSION,
            CARD_OPTION_ACCEPT_AND_MERGE,
            CARD_OPTION_ACCEPT_AND_TAG,
            CARD_OPTION_TIER2_APPROVE,
            CARD_OPTION_TIER2_DENY,
            CARD_OPTION_PREFLIGHT_COMMIT_ALL,
            CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS,
            CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP,
            CARD_OPTION_STAGE4_REJECT_AND_REWORK,
            CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT,
            CARD_OPTION_CONFLICT_RESOLVED_RETRY,
            CARD_OPTION_STAGE3_COLD_RESUME,
            CARD_OPTION_CANCEL_BRIEF,
            CARD_OPTION_DISMISS_NOTICE,
            CARD_OPTION_REPLY_UNMANAGED_PI,
            CARD_OPTION_SNOOZE_LONG_TOOL,
            CARD_OPTION_ACK_UNEXPECTED_STOP,
            CARD_OPTION_ACK_WORKER_OFFLINE,
            CARD_OPTION_REPLY_GRILL,
            CARD_OPTION_WRAP_UP_GRILL,
            CARD_OPTION_RETURN_TO_GRILL,
            CARD_OPTION_RETRY_WORKTREE_CLEANUP,
            CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
            CARD_OPTION_CUSTOM_DECISION,
        ]) {
            assert_eq!(option.option_id, constant, "{}", option.name);
        }

        assert_eq!(
            CARD_OPTION_CONSTANTS[0].name, "CARD_OPTION_CONTINUE_GRILL",
            "the exported identifier is stringified from the constant itself"
        );
        assert_eq!(
            CARD_OPTION_CONSTANTS[30].name, "CARD_OPTION_CUSTOM_DECISION",
            "the list ends where the declaration ends"
        );
    }
}
