//! A severable TCP forwarder: the Worker↔Hub network, with a switch.
//!
//! The offline-buffering scenario needs the Hub to be unreachable *without* the Hub stopping: the
//! Worker must see a dead connection, fall back to its local WAL, and later reconcile against the
//! same Hub state it had before. So the Worker points at this gate, which forwards byte-for-byte to
//! the Hub's TLS listener; severing it aborts every live connection and refuses new ones, exactly as
//! a dropped network path would. Restoring it re-opens the same port, so the Worker's configured URL
//! never changes.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// A TCP forwarder whose connectivity can be cut and restored.
pub struct TcpGate {
    port: u16,
    cut: Arc<AtomicBool>,
    refused_while_severed: Arc<AtomicUsize>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: JoinHandle<()>,
}

impl TcpGate {
    /// Forward to `upstream` on an ephemeral loopback port.
    pub async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the gate");
        let port = listener.local_addr().expect("gate addr").port();
        let cut = Arc::new(AtomicBool::new(false));
        let refused_while_severed = Arc::new(AtomicUsize::new(0));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();

        let accept = {
            let cut = Arc::clone(&cut);
            let refused_while_severed = Arc::clone(&refused_while_severed);
            let connections = Arc::clone(&connections);
            tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    if cut.load(Ordering::SeqCst) {
                        // A severed path: the connection is closed immediately, no bytes flow.
                        refused_while_severed.fetch_add(1, Ordering::SeqCst);
                        drop(client);
                        continue;
                    }
                    let handle = tokio::spawn(async move {
                        let Ok(mut server) = TcpStream::connect(upstream).await else {
                            return;
                        };
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                    });
                    connections
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push(handle);
                }
            })
        };

        Self {
            port,
            cut,
            refused_while_severed,
            connections,
            accept,
        }
    }

    /// The port the Worker points at.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// `https://localhost:<gate>` — the Worker's configured Hub base URL.
    pub fn base_url(&self) -> String {
        format!("https://localhost:{}", self.port)
    }

    /// Cut the path: abort every live connection and refuse new ones.
    pub fn sever(&self) {
        self.cut.store(true, Ordering::SeqCst);
        let handles: Vec<JoinHandle<()>> = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *connections)
        };
        for handle in handles {
            handle.abort();
        }
    }

    /// Restore the path on the same port.
    pub fn restore(&self) {
        self.cut.store(false, Ordering::SeqCst);
    }

    /// Number of connection attempts rejected while severed (monotonic).
    pub fn refused_while_severed(&self) -> usize {
        self.refused_while_severed.load(Ordering::SeqCst)
    }

    /// Whether the path is currently severed.
    pub fn is_severed(&self) -> bool {
        self.cut.load(Ordering::SeqCst)
    }
}

impl Drop for TcpGate {
    fn drop(&mut self) {
        self.accept.abort();
    }
}
