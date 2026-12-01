//! A real `solution-mcp` process image, in-process.
//!
//! `McpServer::router()` is served over HTTP on a loopback port exactly as `solution-mcp`'s own
//! binary does, with a Domain C `Bearer` token and the async `JobManager`. The only thing replaced is
//! the reasoning backend: [`MockSolutionBackend`] with a harness-chosen proposal is the controlled
//! runner the ticket asks for, so the external proposal is deterministic while the JSON-RPC surface,
//! the credential, the job lifecycle and the schema-conformance wrapper are the real ones.
//!
//! Every request body is tapped (see [`crate::support::tap`]) because the anti-anchoring redline is
//! a statement about what this server *received*.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::Router;
use panel_protocol::ProposalBody;
use solution_mcp::backend::mock::MockMode;
use solution_mcp::{JobManager, McpServer, McpTokenConfig, MockSolutionBackend, TokenRegistry};
use tokio::task::JoinHandle;

use crate::support::tap::{tap_requests, Tap};

/// A running `solution-mcp` endpoint.
pub struct McpStand {
    /// The `POST /mcp` URL the Hub is configured with.
    pub url: String,
    /// The Domain C token the Hub presents.
    pub token: String,
    /// Every request this server received.
    pub tap: Tap,
    /// The controlled runner's call log, when started with [`Self::start`].
    pub backend: Arc<MockSolutionBackend>,
    accept: JoinHandle<()>,
}

impl McpStand {
    /// Serve the MCP endpoint with `proposal` as the controlled runner's output.
    pub async fn start(proposal: ProposalBody) -> Self {
        let backend = Arc::new(MockSolutionBackend::with_proposal(
            MockMode::Valid,
            proposal,
        ));
        Self::start_with_custom_backend(
            Arc::clone(&backend) as Arc<dyn solution_mcp::SolutionBackend>,
            backend,
        )
        .await
    }

    /// Serve the MCP endpoint backed by any [`solution_mcp::SolutionBackend`] implementation
    /// (for scenarios that inject per-brief failures or drive the real `AgyCliBackend`).
    pub async fn start_with_backend(backend: Arc<dyn solution_mcp::SolutionBackend>) -> Self {
        let placeholder = Arc::new(MockSolutionBackend::new(MockMode::Valid));
        Self::start_with_custom_backend(backend, placeholder).await
    }

    async fn start_with_custom_backend(
        active_backend: Arc<dyn solution_mcp::SolutionBackend>,
        mock_handle: Arc<MockSolutionBackend>,
    ) -> Self {
        let token = "mcp_live_e2e_5c1f7a9d".to_string();
        let mut tokens = TokenRegistry::new();
        tokens.register(McpTokenConfig::from_plaintext("hub-e2e", &token, 4));
        let server = McpServer::new(
            Arc::new(tokens),
            Arc::new(JobManager::new(active_backend, Duration::from_secs(30))),
        );

        let tap = Tap::new();
        let app = Router::new()
            .merge(server.router())
            .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
            .layer(from_fn_with_state(tap.clone(), tap_requests));

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind solution-mcp");
        let addr: SocketAddr = listener.local_addr().expect("solution-mcp addr");
        let accept = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            url: format!("http://{addr}/mcp"),
            token,
            tap,
            backend: mock_handle,
            accept,
        }
    }
}

impl Drop for McpStand {
    fn drop(&mut self) {
        self.accept.abort();
    }
}
