//! One OS-level helper shared by every `panel` subprocess supervisor.
//!
//! `panel-worker` supervises `pi` sessions and `solution-mcp` supervises the Antigravity Python
//! runner. Both need the same guarantee — a timeout or an abort must leave *zero* zombie processes,
//! including whatever the child forked — and both used to carry a byte-for-byte copy of
//! [`process_group`]. One copy lives here instead, so the two crates cannot drift and the
//! platform-specific parts are reviewed once.

#![forbid(unsafe_code)]

pub mod process_group;

pub use process_group::terminate_process_group;
