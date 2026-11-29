//! One process-level shutdown signal shared by every `panel` long-running binary.
//!
//! `panel-worker`'s daemon and `solution-mcp`'s HTTP server both have to stop on `Ctrl-C` **and** on
//! `SIGTERM` — an operator's `systemctl stop` sends the latter, and a supervisor that only listened
//! for the former would be killed without draining its queue or finishing an in-flight job. Both
//! binaries used to carry a byte-for-byte copy of the same twenty lines, so one copy lives here and
//! the two crates cannot drift.
//!
//! Each binary still owns *what* shutdown means (the daemon stops its loopback server and every
//! managed session; the MCP server stops accepting connections); this module only owns the signal.

/// Resolves on `Ctrl-C` or `SIGTERM`, so a caller can drain and stop instead of being killed.
///
/// On a platform without `SIGTERM` the second arm never resolves, which leaves `Ctrl-C` as the only
/// interrupt — the same contract the per-binary copies had.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// The signal future is installed and *pending*: it must never resolve on its own, or every
    /// caller would shut down immediately.
    #[tokio::test]
    async fn the_shutdown_signal_never_resolves_without_a_signal() {
        let resolved = tokio::time::timeout(Duration::from_millis(100), shutdown_signal()).await;
        assert!(
            resolved.is_err(),
            "the shutdown signal resolved without Ctrl-C or SIGTERM"
        );
    }
}
