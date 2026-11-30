//! The canonical `id` of every `AttentionCard` option the control plane routes.
//!
//! A card's option ids are wire vocabulary, not labels: `panel-hub` decides what a resolution
//! *means* by comparing `AttentionResolution::chosen_option_id` against these values, and
//! `panel-web` sends exactly these strings back. Keeping one definition here — and generating the
//! TypeScript constants from it — is what makes `GLOSSARY.md` §1's "single source of truth" true
//! for values as well as shapes (`docs/adr/0008` §7).
//!
//! [`CARD_OPTION_CONSTANTS`] is the export list: the generated
//! `schemas/typescript/panel-protocol.d.ts` declares one `export const` per entry, in this order.

/// Stage 2: approve the decision package and freeze the spec (`SpecFrozen`).
pub const CARD_OPTION_APPROVE_AND_FREEZE: &str = "approve_and_freeze";
/// Stage 2: send the round back for a fresh exploration (`round + 1`).
pub const CARD_OPTION_REJECT_AND_RE_EXPLORE: &str = "reject_and_re_explore";
/// Stage 2: keep the Worker's proposal and refresh only the blind external one (`round + 1`).
pub const CARD_OPTION_REFINE_MCP_SOLUTION: &str = "refine_mcp_solution";
/// Stage 2: retry `McpSolving`, keeping the round.
pub const CARD_OPTION_RETRY_MCP: &str = "retry_mcp";
/// Stage 2: drop the blind proposal and let the Worker synthesise from its own proposal alone.
pub const CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL: &str = "degrade_to_single_proposal";
/// Stage 2: re-run the 2.1/2.3 step a lost Worker session was supposed to deliver.
pub const CARD_OPTION_RETRY_STAGE2_SESSION: &str = "retry_stage2_session";
/// Stage 4: merge the integration branch into the target branch.
pub const CARD_OPTION_ACCEPT_AND_MERGE: &str = "accept_and_merge";
/// Stage 4: archive the integration commit as a tag instead of merging it.
pub const CARD_OPTION_ACCEPT_AND_TAG: &str = "accept_and_tag";
/// Tier 2: allow the gated operation once.
pub const CARD_OPTION_TIER2_APPROVE: &str = "tier2_approve";
/// Tier 2: refuse the gated operation.
pub const CARD_OPTION_TIER2_DENY: &str = "tier2_deny";

/// Every card option id, paired with the Rust constant that defines it, in declaration order.
///
/// This is the list `export_schemas` renders into `schemas/typescript/panel-protocol.d.ts`, so a
/// new option id cannot reach the console without being declared here first.
pub const CARD_OPTION_CONSTANTS: &[(&str, &str)] = &[
    (
        "CARD_OPTION_APPROVE_AND_FREEZE",
        CARD_OPTION_APPROVE_AND_FREEZE,
    ),
    (
        "CARD_OPTION_REJECT_AND_RE_EXPLORE",
        CARD_OPTION_REJECT_AND_RE_EXPLORE,
    ),
    (
        "CARD_OPTION_REFINE_MCP_SOLUTION",
        CARD_OPTION_REFINE_MCP_SOLUTION,
    ),
    ("CARD_OPTION_RETRY_MCP", CARD_OPTION_RETRY_MCP),
    (
        "CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL",
        CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
    ),
    (
        "CARD_OPTION_RETRY_STAGE2_SESSION",
        CARD_OPTION_RETRY_STAGE2_SESSION,
    ),
    ("CARD_OPTION_ACCEPT_AND_MERGE", CARD_OPTION_ACCEPT_AND_MERGE),
    ("CARD_OPTION_ACCEPT_AND_TAG", CARD_OPTION_ACCEPT_AND_TAG),
    ("CARD_OPTION_TIER2_APPROVE", CARD_OPTION_TIER2_APPROVE),
    ("CARD_OPTION_TIER2_DENY", CARD_OPTION_TIER2_DENY),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The exported vocabulary is exactly the ten ids the Hub routes, with the values the console
    /// already sends: a rename here is a wire change and must break this test.
    #[test]
    fn the_card_option_vocabulary_is_the_routed_set() {
        assert_eq!(
            CARD_OPTION_CONSTANTS,
            &[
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
            ]
        );
    }

    /// Two options sharing an id would be indistinguishable to `panel-hub`'s resolution match, and
    /// a duplicated constant name would not compile in TypeScript.
    #[test]
    fn every_card_option_id_and_constant_name_is_unique() {
        let mut names: Vec<&str> = Vec::new();
        let mut ids: Vec<&str> = Vec::new();

        for (name, id) in CARD_OPTION_CONSTANTS {
            assert!(!names.contains(name), "{name} is declared twice");
            assert!(!ids.contains(id), "{id} is declared twice");
            assert!(
                name.starts_with("CARD_OPTION_"),
                "{name} follows the exported naming convention"
            );
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "{id} is a snake_case wire id"
            );
            names.push(name);
            ids.push(id);
        }

        assert_eq!(names.len(), 10, "the Hub routes ten card options");
    }
}
