//! `panel-worker` — the Work PC daemon that talks to `panel-hub` and drives local agents.
//!
//! This crate delivers the outbound half of the daemon, plus the loopback surface the local
//! bridge extensions talk to:
//!
//! * [`sanitizer`] — the three-layer deterministic [`Sanitizer`](sanitizer::Sanitizer) that
//!   rewrites `<REPO_ROOT>`/`<HOME>` paths in place (L2 normalization), blocks credentials and
//!   high-entropy tokens (L1), blocks private network fingerprints (L2 blocking), and blocks
//!   `>15`-line control-flow implementation blocks while letting arbitrarily long public contract
//!   signatures through (L3).
//! * [`baseline_scanner`] — [`BaselineScanner`](baseline_scanner::BaselineScanner) builds a
//!   sanitized `RepoBaselineFacts` for a bound repository.
//! * [`hub_link`] — [`HubLink`](hub_link::HubLink) is the enterprise-proxy-friendly outbound link:
//!   system/custom CA trust, `HTTPS_PROXY` routing, a local SQLite WAL event buffer with monotonic
//!   `seq_id`, reconnect reconcile, and 25-second long-polling.
//! * [`local_ipc`] — [`LocalIpcServer`](local_ipc::LocalIpcServer) is the `127.0.0.1`-only server
//!   guarded by `~/.panel/ipc.token`, giving `pi-panel-bridge` synchronous in-turn validation
//!   (`422` self-repair), Tier 2 gate checks, human decision forwarding, and unmanaged heartbeats.
//!
//! Vocabulary follows `GLOSSARY.md` §5: a payload leaving the workstation passes through
//! `Sanitizer::scrub_and_validate`, and repository paths travel as `<REPO_ROOT>/…`.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod baseline_scanner;
pub mod hub_link;
pub mod local_ipc;
pub mod sanitizer;

pub use baseline_scanner::{BaselineScanError, BaselineScanner};
pub use hub_link::{
    backoff_delay, EmitOutcome, HubLink, HubLinkConfig, HubLinkError, HubLinkState,
    OutboundEventQueue, OutboundEventSink, ProxyConfig, WorkerGatewayEndpoints,
};
pub use local_ipc::{
    LocalIpcConfig, LocalIpcError, LocalIpcServer, RunningLocalIpc, Tier2Decision, Tier2Policy,
};
pub use sanitizer::{
    Sanitizer, SanitizerConfig, SanitizerError, SanitizerViolation, DEFAULT_MAX_IMPL_LINES,
    HOME_PLACEHOLDER, REPO_ROOT_PLACEHOLDER,
};

/// The `~/.panel` directory the daemon owns (state database, IPC token, worktrees).
///
/// Returns `None` when the process has no `HOME`: without it the daemon has nowhere private to
/// keep the IPC token or the offline event buffer, so callers must treat that as fatal rather
/// than silently falling back to the current directory.
pub fn panel_home_dir() -> Option<PathBuf> {
    panel_home_dir_from(std::env::var_os("HOME"))
}

/// [`panel_home_dir`] against an explicit `HOME` value.
///
/// The environment lookup is split out so both branches — a real home and a `HOME`-less process —
/// are testable without mutating the test process's environment.
pub fn panel_home_dir_from(home: Option<OsString>) -> Option<PathBuf> {
    let home = home?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".panel"))
}

/// The current wall clock in Unix milliseconds; `0` if the clock is before the epoch.
///
/// Wire timestamps (`emitted_at_ms`, `reported_at_ms`) are Unix milliseconds throughout
/// `panel-protocol`, so the daemon has exactly one place that reads the clock.
pub fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}
