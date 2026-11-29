//! `panel-worker` — the Work PC daemon that talks to `panel-hub` and drives local agents.
//!
//! This crate currently delivers the outbound security gate and the project baseline scan that
//! every later Worker module depends on:
//!
//! * [`sanitizer`] — the three-layer deterministic [`Sanitizer`](sanitizer::Sanitizer) that
//!   rewrites `<REPO_ROOT>`/`<HOME>` paths in place (L2 normalization), blocks credentials and
//!   high-entropy tokens (L1), blocks private network fingerprints (L2 blocking), and blocks
//!   `>15`-line control-flow implementation blocks while letting arbitrarily long public contract
//!   signatures through (L3).
//! * [`baseline_scanner`] — [`BaselineScanner`](baseline_scanner::BaselineScanner) builds a
//!   sanitized `RepoBaselineFacts` for a bound repository.
//!
//! Vocabulary follows `GLOSSARY.md` §5: a payload leaving the workstation passes through
//! `Sanitizer::scrub_and_validate`, and repository paths travel as `<REPO_ROOT>/…`.

#![forbid(unsafe_code)]

pub mod baseline_scanner;
pub mod sanitizer;

pub use baseline_scanner::{BaselineScanError, BaselineScanner};
pub use sanitizer::{
    Sanitizer, SanitizerConfig, SanitizerError, SanitizerViolation, DEFAULT_MAX_IMPL_LINES,
    HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER,
};
