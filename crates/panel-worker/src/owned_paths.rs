//! The one `owned_paths` boundary check that `local_ipc` and `verify_loop` share.
//!
//! Two places enforce a ticket's exclusive modification boundary, and they must agree:
//!
//! * [`crate::local_ipc`] — the L1 in-turn `tool_call` gate, which blocks an out-of-bounds edit
//!   *before* it happens, synchronously inside the agent's turn.
//! * [`crate::verify_loop`] — Stage 3 Phase A, which reads the worktree's `git diff --name-only`
//!   and fails a ticket that wrote outside its boundary.
//!
//! The crate used to carry two hand-written matchers for this, with opposite argument orders and
//! subtly different rules, in a crate whose own docs argue that duplicate glob implementations
//! "eventually disagree". A gate that blocks a write the verifier then accepts (or the reverse) is
//! worse than either rule alone, so the matching lives here once and delegates to
//! [`panel_protocol::globs_overlap`] — the same matcher `TicketDAGDraft::validate` used to prove two
//! concurrent tickets cannot collide.
//!
//! The normalization around the match is what makes the two call sites compatible: an IPC target
//! arrives in the sanitizer's canonical spelling (`GLOSSARY.md` §5: repository paths travel as
//! `<REPO_ROOT>/…`), while a Phase A path is relative to the worktree root. Both reduce to a
//! repository-relative path before matching, and a path that leaves the repository — absolute, or
//! through `..` — is never owned.

use crate::sanitizer::{HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER};

/// True when `target` is inside the `owned_paths` boundary.
///
/// `owned_paths` is the ticket's declared boundary (repository-relative globs); `target` is the path
/// being checked, either in the sanitizer's `<REPO_ROOT>/…` spelling or already relative. An empty
/// boundary owns nothing — it is not a wildcard — and `<HOME>/…` is outside the repository by
/// construction.
///
/// A filename that itself contains `*` or `?` is read as a pattern. That is a documented limit of the
/// shared matcher rather than a rule of either gate: such a path would also have been matched as a
/// pattern by the validator that approved the ticket.
pub fn path_is_owned(owned_paths: &[String], target: &str) -> bool {
    let Some(normalized) = normalize(target) else {
        return false;
    };
    owned_paths
        .iter()
        .filter_map(|pattern| normalize(pattern))
        .any(|pattern| panel_protocol::globs_overlap(&pattern, &normalized))
}

/// `target` as a repository-relative path, or `None` when it is outside the repository.
fn normalize(target: &str) -> Option<String> {
    let trimmed = target.trim();
    if trimmed.starts_with(HOME_PLACEHOLDER) {
        // A `<HOME>`-normalized path is outside the repository by construction.
        return None;
    }
    let relative = match trimmed.strip_prefix(REPO_ROOT_PLACEHOLDER) {
        // `<REPO_ROOT>/crates/x` is the normalized spelling of the in-repo path `crates/x`.
        Some(rest) => rest.trim_start_matches('/').trim_start_matches("./"),
        None => trimmed.trim_start_matches("./"),
    };
    if relative.is_empty()
        || relative.starts_with('/')
        || relative
            .split('/')
            .any(|segment| segment == ".." || segment == ".")
    {
        return None;
    }
    Some(relative.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|pattern| pattern.to_string()).collect()
    }

    /// The cases the L1 gate has to get right, including the sanitizer's `<REPO_ROOT>` spelling of an
    /// in-bounds absolute path and the two spellings that leave the repository.
    #[test]
    fn the_ipc_gate_boundary_is_enforced() {
        let cases: Vec<(&str, Vec<&str>, bool)> = vec![
            (
                "crates/panel-worker/src/lib.rs",
                vec!["crates/panel-worker/**"],
                true,
            ),
            (
                "crates/panel-worker/src/lib.rs",
                vec!["crates/panel-hub/**"],
                false,
            ),
            (
                "./crates/panel-worker/src/lib.rs",
                vec!["crates/panel-worker/**"],
                true,
            ),
            ("src/auth/mod.rs", vec!["**"], true),
            ("src/auth/mod.rs", vec!["src/auth/*"], true),
            ("src/auth/deep/mod.rs", vec!["src/auth/*"], false),
            ("src/auth/deep/mod.rs", vec!["src/auth/**"], true),
            ("../etc/passwd", vec!["**"], false),
            ("/etc/passwd", vec!["**"], false),
            ("", vec!["**"], false),
            ("src/lib.rs", vec![], false),
            // A sanitizer-normalized target stays in bounds; `GLOSSARY.md` §5 makes the placeholder
            // the canonical form of a repository path.
            (
                "<REPO_ROOT>/crates/panel-worker/src/lib.rs",
                vec!["crates/panel-worker/**"],
                true,
            ),
            (
                "<REPO_ROOT>/crates/panel-hub/src/lib.rs",
                vec!["crates/panel-worker/**"],
                false,
            ),
            ("<REPO_ROOT>", vec!["**"], false),
            ("<HOME>/.cargo/config.toml", vec!["**"], false),
        ];

        for (target, patterns, expected) in cases {
            let patterns = owned(&patterns);
            assert_eq!(
                path_is_owned(&patterns, target),
                expected,
                "path_is_owned({patterns:?}, {target:?})"
            );
        }
    }

    /// The cases Phase A has to get right: the boundary is the same one, so the same helper answers.
    #[test]
    fn the_phase_a_boundary_is_enforced() {
        let boundary = owned(&["src/auth/**"]);
        assert!(path_is_owned(&boundary, "src/auth/mod.rs"));
        assert!(path_is_owned(&boundary, "src/auth/deep/nested/file.rs"));
        assert!(!path_is_owned(&boundary, "src/billing/pay.rs"));
        assert!(!path_is_owned(&boundary, "src/authx/mod.rs"));

        // Segments, not string prefixes: `*` stays inside one segment, `**` crosses them.
        let single = owned(&["src/auth/*.rs"]);
        assert!(path_is_owned(&single, "src/auth/mod.rs"));
        assert!(!path_is_owned(&single, "src/auth/deep/mod.rs"));

        // A hand-written `./` prefix and an exact path both work.
        assert!(path_is_owned(
            &owned(&["./src/auth/mod.rs"]),
            "src/auth/mod.rs"
        ));
        assert!(path_is_owned(
            &owned(&["crates/panel-worker/src/verify_loop.rs"]),
            "crates/panel-worker/src/verify_loop.rs"
        ));

        // Nothing owned admits nothing: an empty boundary is not a wildcard.
        assert!(!path_is_owned(&owned(&[]), "src/auth/mod.rs"));
        assert!(!path_is_owned(&owned(&["  "]), "src/auth/mod.rs"));
        assert!(!path_is_owned(&boundary, "   "));
    }

    /// The two gates must answer identically for every spelling of the same path — that is the whole
    /// point of one helper.
    #[test]
    fn both_spellings_of_one_path_get_one_answer() {
        let boundary = owned(&["crates/panel-worker/src/**"]);
        for relative in [
            "crates/panel-worker/src/lib.rs",
            "./crates/panel-worker/src/lib.rs",
        ] {
            assert!(path_is_owned(&boundary, relative), "{relative}");
            assert!(
                path_is_owned(&boundary, &format!("<REPO_ROOT>/{relative}")),
                "{relative} in the sanitizer's spelling"
            );
        }
        // `<REPO_ROOT>/...` patterns in `owned_paths` normalize identically to relative patterns.
        assert!(path_is_owned(
            &owned(&["<REPO_ROOT>/PANEL_SMOKE_TEST.md"]),
            "PANEL_SMOKE_TEST.md"
        ));
        assert!(path_is_owned(
            &owned(&["<REPO_ROOT>/crates/panel-worker/**"]),
            "crates/panel-worker/src/owned_paths.rs"
        ));
        assert!(!path_is_owned(
            &owned(&["<REPO_ROOT>"]),
            "PANEL_SMOKE_TEST.md"
        ));
        assert!(!path_is_owned(
            &owned(&["<HOME>/.ssh/**"]),
            "id_rsa"
        ));
    }
}
