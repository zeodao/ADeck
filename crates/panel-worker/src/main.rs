//! `panel-worker` daemon entry point.
//!
//! This binary is the M4 process `docs/specs/m4-panel-worker.md` describes: one long-lived daemon on
//! the developer's work PC that holds every outbound payload to the three-layer
//! [`Sanitizer`](panel_worker::sanitizer::Sanitizer), keeps a local SQLite WAL queue so no event is
//! lost while the Hub is unreachable, serves the loopback IPC surface for `pi-panel-bridge`, and
//! drives the local `pi` agent through Stage 2 exploration/comparison, Stage 3 implementation and
//! Stage 4 acceptance.
//!
//! All of that is assembled by [`panel_worker::daemon::Daemon`]; this file only reads the
//! configuration, reports a startup failure in a way an operator can act on, and waits for
//! `Ctrl-C`/`SIGTERM`.
//!
//! | Variable | Required | Meaning |
//! | :--- | :--- | :--- |
//! | `PANEL_HUB_URL` | yes | Hub base URL, e.g. `https://hub.example.com` |
//! | `PANEL_WORKER_ID` | yes | this Worker's identity (`workers.worker_id` on the Hub) |
//! | `PANEL_NODE_TOKEN` | yes | the Worker `Node Token` the Hub issued |
//! | `PANEL_REPO_ROOT` | yes | the bound repository Git worktrees are cut from |
//! | `PANEL_PROJECT_ID` | yes | the project the repository is bound to on the Hub |
//! | `PANEL_PI_BINARY` | yes | resolved absolute path of the `pi` executable |
//! | `PANEL_HUB_CA_CERT` | no | PEM root CA of the enterprise TLS proxy |
//! | `PANEL_IPC_PORT` | no | loopback port for `local_ipc`; default `0` (ephemeral) |
//! | `PANEL_TARGET_BRANCH` | no | local branch a Stage 4 sign-off merges into; default `main` |
//! | `PANEL_ACCEPTANCE_CMDS` | no | comma-separated Stage 4 `global_acceptance_cmds` |
//!
//! `HOME` must be set: the offline queue, the `0600` IPC token and every worktree live under
//! `~/.panel`, and the daemon refuses to fall back to the working directory.
//!
//! ```text
//! PANEL_HUB_URL=https://hub.example.com \
//! PANEL_WORKER_ID=work-wsl-01 \
//! PANEL_NODE_TOKEN=node_… \
//! PANEL_REPO_ROOT=$HOME/work/adopt-a-pet \
//! PANEL_PROJECT_ID=project_9d31c0f4 \
//! PANEL_PI_BINARY=/usr/local/bin/pi \
//!   panel-worker
//! ```

use std::error::Error;

use panel_worker::daemon::{Daemon, DaemonConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let config = match DaemonConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("panel-worker: {error}");
            std::process::exit(2);
        }
    };
    println!(
        "panel-worker {} — hub {} as worker {} for project {} (repo {})",
        env!("CARGO_PKG_VERSION"),
        config.hub_base_url,
        config.worker_id,
        config.project_id,
        config.repo_root.display()
    );

    let daemon = Daemon::start(config).await?;
    println!(
        "panel-worker: loopback IPC on {} (token {})",
        daemon.ipc().base_url(),
        daemon.ipc().token_path().display()
    );
    println!("panel-worker: connecting to the Hub; events are buffered until it answers");

    daemon.run(shutdown_signal()).await;
    println!("panel-worker: stopped");
    Ok(())
}

/// Resolves on `Ctrl-C` or `SIGTERM`, so the link, the IPC server and every session stop together.
async fn shutdown_signal() {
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
