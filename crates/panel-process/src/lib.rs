//! The OS-level helpers every `panel` subprocess supervisor shares.
//!
//! `panel-worker` supervises `pi` sessions and `solution-mcp` supervises the Antigravity Python
//! runner. Both need the same guarantees — a timeout or an abort must leave *zero* zombie processes,
//! including whatever the child forked, and both binaries must stop on `SIGTERM` as well as on
//! `Ctrl-C` — and both used to carry byte-for-byte copies of the code that provides them. One copy
//! lives here instead, so the two crates cannot drift and the platform-specific parts are reviewed
//! once.

#![forbid(unsafe_code)]

pub mod liveness;
pub mod process_group;
pub mod shutdown;

pub use liveness::{is_process_alive, wait_until_process_dead};
pub use process_group::{terminate_pid_or_group_graceful, terminate_process_group};
pub use shutdown::shutdown_signal;
