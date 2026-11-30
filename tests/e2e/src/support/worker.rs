//! The Worker: `panel_worker::Daemon`, the crate's own composition root, running for real.
//!
//! [`Daemon`] owns everything the Work PC does — the offline SQLite WAL ([`HubLink`]), the
//! `127.0.0.1` IPC server, the worktree manager, the `PiDriver` that spawns the scripted agent, the
//! Stage 2 runner and the Stage 3/4 `VerifyLoop`. This module drives that daemon's loop the way
//! [`Daemon::run`] does — `reconnect` → long poll → dispatch → ack → flush — and it is deliberately
//! the same shape, so the protocol the suite exercises is the shipped one.
//!
//! # A re-delivered directive is executed once
//!
//! The Hub re-delivers every unacknowledged directive on each poll (that is the recovery design: a
//! crashed Worker owes nothing but its own `ack_cmd_ids`), and `HubLink::flush` only uploads an ack
//! when the batch also carries an event. A `DispatchExplore` therefore stays unacknowledged for the
//! whole round, while `DispatchTicket` duplicates are absorbed by the daemon's session registry. Stage
//! 2 has no such registry (Finding 1), and `Daemon::execute` spawns the runner and returns, so this
//! loop is where a re-delivered `cmd_id` is absorbed: one `executed` set covers the startup reconcile,
//! every recovery reconcile and every poll, and a `cmd_id` already in it is acknowledged but not run
//! again. The set is harness-side on purpose — the product really does re-deliver, which is exactly
//! what scenario 4 asserts off the Hub's own poll answers (README deviation 1).
//!
//! A poll failure is the severed network: the loop calls [`HubLink::reconnect`], which is exactly the
//! `POST /api/v1/worker/reconcile` + ordered WAL replay the offline-buffering scenario asserts, and
//! the directives that answer names are run through the same [`reap`] helper the startup step uses.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use panel_protocol::WorkerEventEnvelope;
use panel_worker::hub_link::ReconcileOutcome;
use panel_worker::{
    Daemon, DaemonConfig, HubLink, HubLinkConfig, HubLinkState, OutboundEventQueue,
};
use tokio::task::JoinHandle;

/// How long the loop pauses when a poll answered only directives it had already executed.
const REDELIVERY_PAUSE: Duration = Duration::from_millis(50);

/// How often the flush task asks the WAL queue for something to upload.
const FLUSH_TICK: Duration = Duration::from_millis(50);

/// A running Worker daemon.
pub struct Worker {
    config: DaemonConfig,
    daemon: Arc<Daemon>,
    stop: Arc<AtomicBool>,
    join: JoinHandle<()>,
}

impl Worker {
    /// Assemble the daemon and start driving it.
    ///
    /// The startup baseline scan runs here, on the scenario's own task, rather than inside the
    /// detached loop: a refused baseline is the first thing every scenario waits for, so it fails
    /// the test with the sanitizer's own message instead of scrolling past in the loop's stderr and
    /// surfacing 90 seconds later as a timeout.
    pub async fn start(config: DaemonConfig) -> Self {
        let daemon = Arc::new(
            Daemon::start(config.clone())
                .await
                .expect("the Worker daemon starts"),
        );
        daemon
            .report_baseline()
            .await
            .expect("the startup baseline scan is uploadable");
        // A second handle on the *same* WAL file: the daemon's own link is how every executor
        // persists an event, and this one is what uploads them and retires their acks.
        let link_config: HubLinkConfig = config
            .hub_link_config()
            .with_flush_interval(Duration::from_millis(50))
            // The production ceiling is 25 s. The harness keeps the same long-poll protocol but a
            // shorter ceiling, so an assertion about a stage transition does not wait a whole
            // proxy-safe window for the next upload tick.
            .with_poll_timeout(Duration::from_secs(1));
        let link = Arc::new(HubLink::new(link_config).expect("the outbound link starts"));

        let stop = Arc::new(AtomicBool::new(false));
        let join = tokio::spawn(drive(
            Arc::clone(&daemon),
            Arc::clone(&link),
            Arc::clone(&stop),
        ));

        Self {
            config,
            daemon,
            stop,
            join,
        }
    }

    /// The offline SQLite WAL the outbound events are buffered in.
    fn state_db(&self) -> PathBuf {
        self.config.state_db_path()
    }

    /// The assembled daemon, for assertions about the sessions it is running.
    pub fn daemon(&self) -> &Daemon {
        &self.daemon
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

    /// Stop the loop (the daemon drains and shuts the IPC server down on drop).
    pub async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.join.abort();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.join.abort();
    }
}

/// The daemon loop: reconcile, then a flush task beside the poll/dispatch task.
async fn drive(daemon: Arc<Daemon>, link: Arc<HubLink>, stop: Arc<AtomicBool>) {
    daemon.reconcile_stage4();

    // `cmd_id`s already executed. The Hub re-delivers every unacknowledged directive, and an ack
    // only leaves the workstation on a batch that also carries an event, so a fast round can finish
    // before its own ack is uploaded. Production absorbs `DispatchTicket` duplicates in the daemon's
    // session registry; nothing absorbs a duplicate `DispatchExplore`, so this loop does — and it is
    // the same set the startup reconcile below and the steady-state poll share, so a directive the
    // daemon already ran before the path came back is not run again.
    let executed = Arc::new(Mutex::new(HashSet::new()));

    // `Connecting`: reconcile, then drain what the WAL already holds — the same first step
    // `HubLink::run` takes, and the reason a reconnection is `POST /reconcile` followed by the
    // ordered replay rather than an upload that happens to succeed first.
    if let Ok(outcome) = link.reconnect().await {
        reap(&daemon, &link, &executed, outcome).await;
    }

    // Whether the current `Active` session is still healthy. The flush loop only exists inside one,
    // so a failed upload ends it — and only the next successful `reconnect` (reconcile) re-arms it.
    // That is what makes "reconcile, then replay" an ordering rather than a race.
    let link_ready = Arc::new(AtomicBool::new(true));
    let flush_task = tokio::spawn(drain(
        Arc::clone(&link),
        Arc::clone(&link_ready),
        Arc::clone(&stop),
    ));
    dispatch_loop(
        daemon,
        Arc::clone(&link),
        Arc::clone(&link_ready),
        executed,
        stop,
    )
    .await;
    flush_task.abort();
}

/// Execute the directives a reconcile answer says the Hub still owes, then acknowledge them.
///
/// This is the one reconcile path: the startup step and every recovery inside the poll loop call
/// it, so neither can drift into keeping only half of the answer. `reenqueue_commands` is the Hub's
/// own statement that these directives were dispatched and never retired — a recovery that dropped
/// them would lose the batch the reconcile exists to recover.
async fn reap(
    daemon: &Daemon,
    link: &HubLink,
    executed: &Mutex<HashSet<String>>,
    outcome: ReconcileOutcome,
) {
    for envelope in outcome.directive.reenqueue_commands {
        let first_time = executed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(envelope.cmd_id.clone());
        if first_time {
            // `execute` never acks; the ack is queued after the work, exactly as the daemon's own
            // `dispatch` orders it, so a crash mid-directive keeps it owed.
            daemon.execute(envelope.command).await;
        }
        link.ack_command(envelope.cmd_id);
    }
}

/// Upload whatever the WAL holds, forever: the same periodic flush `HubLink::run` runs, so a
/// buffered event (and the acks riding on it) leaves the workstation without waiting for a directive.
async fn drain(link: Arc<HubLink>, ready: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(FLUSH_TICK).await;
        if !ready.load(Ordering::SeqCst) || link.state() != HubLinkState::Active {
            // Outside a live `Active` session the link has not reconciled yet, so uploading would
            // bypass the `Connecting` step the protocol requires before anything is replayed.
            continue;
        }
        loop {
            match link.flush().await {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => {
                    ready.store(false, Ordering::SeqCst);
                    break;
                }
            }
        }
    }
}

/// Long poll, dispatch, acknowledge, and wait for the batch's work before polling again.
async fn dispatch_loop(
    daemon: Arc<Daemon>,
    link: Arc<HubLink>,
    ready: Arc<AtomicBool>,
    executed: Arc<Mutex<HashSet<String>>>,
    stop: Arc<AtomicBool>,
) {
    let mut attempt: u32 = 0;
    while !stop.load(Ordering::SeqCst) {
        // `Active` is only ever entered through `Connecting`: if the link is not there yet (a failed
        // reconnect left it in `BackoffRetry`), run that step now — reconcile first, then replay the
        // WAL — instead of polling a Hub the link has not aligned with.
        if link.state() != HubLinkState::Active {
            match link.reconnect().await {
                Ok(outcome) => {
                    attempt = 0;
                    ready.store(true, Ordering::SeqCst);
                    reap(&daemon, &link, &executed, outcome).await;
                    continue;
                }
                Err(_) => {
                    attempt = attempt.saturating_add(1);
                    tokio::time::sleep(panel_worker::backoff_delay(attempt, now_ms())).await;
                    continue;
                }
            }
        }

        let commands = match link.poll().await {
            Ok(commands) => {
                attempt = 0;
                ready.store(true, Ordering::SeqCst);
                commands
            }
            Err(_) => {
                // A failed poll ends `Active`: `HubLink::run` answers it with an exponential backoff
                // and the `Connecting` step, never with another poll on a stale state. Only
                // `reconnect` can move the state machine, so it is what leaves `Active` here — and
                // once the path is back it is `POST /reconcile` followed by the ordered replay, the
                // same `reap` the startup step runs.
                ready.store(false, Ordering::SeqCst);
                attempt = attempt.saturating_add(1);
                tokio::time::sleep(panel_worker::backoff_delay(attempt, now_ms())).await;
                if let Ok(outcome) = link.reconnect().await {
                    attempt = 0;
                    ready.store(true, Ordering::SeqCst);
                    reap(&daemon, &link, &executed, outcome).await;
                }
                continue;
            }
        };

        if commands.is_empty() {
            continue;
        }

        let mut ran_something = false;
        for envelope in &commands {
            let first_time = executed
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(envelope.cmd_id.clone());
            if first_time {
                ran_something = true;
                // `execute` never acks; the ack is queued after the work, exactly as the daemon's
                // own `dispatch` orders it, so a crash mid-directive keeps it owed.
                daemon.execute(envelope.command.clone()).await;
            }
            link.ack_command(envelope.cmd_id.clone());
        }

        if !ran_something {
            // Every directive in the batch was a re-delivery whose work is already in flight. The
            // ack only leaves on a batch that carries an event, so pause instead of spinning on the
            // same batch until the round it belongs to reports.
            tokio::time::sleep(REDELIVERY_PAUSE).await;
        }
    }
}

/// The current wall clock in Unix milliseconds.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}
