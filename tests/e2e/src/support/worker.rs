//! The Worker: `panel_worker::Daemon::run`, the crate's own production loop, running for real.
//!
//! [`Daemon`] owns everything the Work PC does — the offline SQLite WAL ([`panel_worker::HubLink`]),
//! the `127.0.0.1` IPC server, the worktree manager, the `PiDriver` that spawns the scripted agent,
//! the Stage 2 runner and the Stage 3/4 `VerifyLoop`. This module spawns [`Daemon::run`] directly
//! with no test-only poll loop, no harness-side deduplication `HashSet`, and no duplicate `HubLink`.

use std::path::PathBuf;
use std::time::Duration;

use panel_protocol::WorkerEventEnvelope;
use panel_worker::{Daemon, DaemonConfig, OutboundEventQueue};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// A running Worker daemon driven by the real [`Daemon::run`] loop.
pub struct Worker {
    config: DaemonConfig,
    ipc_base_url: String,
    ipc_token: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    /// Assemble the daemon and run [`Daemon::run`] in a background task.
    pub async fn start(config: DaemonConfig) -> Self {
        let daemon = Daemon::start(config.clone())
            .await
            .expect("the Worker daemon starts");
        let ipc_base_url = daemon.ipc().base_url();
        let ipc_token = daemon.ipc().token().to_string();

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            daemon
                .run(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        Self {
            config,
            ipc_base_url,
            ipc_token,
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        }
    }

    /// The offline SQLite WAL the outbound events are buffered in.
    fn state_db(&self) -> PathBuf {
        self.config.state_db_path()
    }

    /// The loopback IPC server base URL (`http://127.0.0.1:<port>`).
    pub fn ipc_base_url(&self) -> &str {
        &self.ipc_base_url
    }

    /// The `0600` IPC token for the loopback IPC server.
    pub fn ipc_token(&self) -> &str {
        &self.ipc_token
    }

    /// Every event still sitting in the offline queue, in `seq_id` order.
    pub fn buffered_events(&self) -> Vec<WorkerEventEnvelope> {
        let queue = OutboundEventQueue::open(self.state_db()).expect("open the offline queue");
        let waiting = queue
            .pending_len(&self.config.worker_id)
            .expect("count the offline queue");
        queue
            .pending(&self.config.worker_id, waiting)
            .expect("read the offline queue")
    }

    /// The `seq_id` the Hub has acknowledged so far, as the Worker recorded it.
    pub fn last_ack_seq_id(&self) -> u64 {
        let queue = OutboundEventQueue::open(self.state_db()).expect("open the offline queue");
        queue
            .last_ack_seq_id(&self.config.worker_id)
            .expect("read the ack")
    }

    /// The SQLite journal mode the offline queue is running in.
    pub fn journal_mode(&self) -> String {
        let queue = OutboundEventQueue::open(self.state_db()).expect("open the offline queue");
        queue.journal_mode().expect("read the journal mode")
    }

    /// The worktree root every Stage 2 snapshot and Stage 3 ticket lives under.
    pub fn worktrees_dir(&self) -> PathBuf {
        self.config.worktrees_dir()
    }

    /// Trigger shutdown of [`Daemon::run`] without sending completion/cancellation to the Hub,
    /// while aborting active in-process sessions and shutting down loopback IPC cleanly.
    pub async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), join).await;
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}
