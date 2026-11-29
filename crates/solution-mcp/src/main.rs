//! `solution-mcp` server entry point.
//!
//! The binary is assembled ticket by ticket. `M3-T1` ships the HTTP/JSON-RPC surface with Domain C
//! Bearer authentication, the per-token concurrency quota, and the asynchronous job manager;
//! `M3-T2` adds the real [`solution_mcp::SolutionBackend`] implementations (the Antigravity Python
//! SDK runner behind the schema self-repair wrapper). Until that ticket lands, the server runs
//! with a deliberately failing backend so the surface can be exercised end to end.
//!
//! Configuration is environment only, and tokens are configured by SHA-256 hash so no plaintext
//! credential ever sits in this process's configuration:
//!
//! * `SOLUTION_MCP_ADDR` — bind address, default `127.0.0.1:8787`.
//! * `SOLUTION_MCP_TOKENS` — comma-separated `token_id:sha256_hex:max_concurrent_jobs` entries.
//! * `SOLUTION_MCP_JOB_TIMEOUT_SECS` — hard per-job timeout, default `180`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use solution_mcp::job_manager::JobManager;
use solution_mcp::mcp_server::McpServer;
use solution_mcp::token_auth::{McpTokenConfig, TokenRegistry};
use solution_mcp::{BackendError, McpSolutionInput, SolutionBackend};

/// Placeholder backend until `M3-T2` wires the Antigravity Python SDK runner.
struct UnconfiguredBackend;

#[async_trait]
impl SolutionBackend for UnconfiguredBackend {
    async fn generate_proposal(
        &self,
        _input: &McpSolutionInput,
        _schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError> {
        Err(BackendError::Transport(
            "no solution backend is configured yet; the Antigravity SDK backend lands in M3-T2"
                .to_string(),
        ))
    }
}

/// Parses `token_id:sha256_hex:max_concurrent_jobs` entries.
fn parse_tokens(raw: &str) -> Result<Vec<McpTokenConfig>, String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut parts = entry.split(':');
            let (Some(token_id), Some(token_sha256), Some(max_concurrent_jobs), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(format!(
                    "token entry `{entry}` must be `token_id:sha256_hex:max_concurrent_jobs`"
                ));
            };
            let max_concurrent_jobs = max_concurrent_jobs.parse::<usize>().map_err(|error| {
                format!("token entry `{entry}`: invalid max_concurrent_jobs: {error}")
            })?;
            Ok(McpTokenConfig::new(
                token_id,
                token_sha256,
                max_concurrent_jobs,
            ))
        })
        .collect()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr: SocketAddr = std::env::var("SOLUTION_MCP_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8787".to_string())
        .parse()?;
    let job_timeout = Duration::from_secs(
        std::env::var("SOLUTION_MCP_JOB_TIMEOUT_SECS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(180),
    );

    let mut tokens = TokenRegistry::new();
    for config in parse_tokens(&std::env::var("SOLUTION_MCP_TOKENS").unwrap_or_default())? {
        tokens.register(config);
    }

    let jobs = Arc::new(JobManager::new(Arc::new(UnconfiguredBackend), job_timeout));
    let server = McpServer::new(Arc::new(tokens), jobs);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!(
        "solution-mcp {} listening on {addr}/mcp",
        env!("CARGO_PKG_VERSION")
    );
    axum::serve(listener, server.router())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// Stops accepting connections on Ctrl-C or `SIGTERM`.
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
