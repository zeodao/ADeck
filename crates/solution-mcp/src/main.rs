//! `solution-mcp` server entry point.
//!
//! The shipped server is the Domain C blind-proposal service: Bearer authentication, the per-token
//! concurrency quota, the asynchronous job manager, and the real
//! [`AntigravitySdkBackend`] — one stateless `runners/agy_runner.py` subprocess per job — behind
//! the [`ValidatingBackendWrapper`] that enforces the `ProposalBody` schema, the
//! `ProposalSource::SolutionMcp` provenance tag and the non-empty `assumptions` invariant with
//! exactly one repair attempt.
//!
//! Configuration is environment only, and tokens are configured by SHA-256 hash so no plaintext
//! credential ever sits in this process's configuration:
//!
//! | Variable | Default | Meaning |
//! | :--- | :--- | :--- |
//! | `SOLUTION_MCP_ADDR` | `127.0.0.1:8787` | bind address |
//! | `SOLUTION_MCP_TOKENS` | — | comma-separated `token_id:sha256_hex:max_concurrent_jobs` |
//! | `SOLUTION_MCP_JOB_TIMEOUT_SECS` | `180` | hard per-job timeout; the runner's process group is SIGKILLed when it elapses |
//! | `SOLUTION_MCP_RUNNER_PATH` | `runners/agy_runner.py` | the runner script to execute |
//! | `SOLUTION_MCP_RUNNER_MODE` | — | passed to the runner as `AGY_RUNNER_MODE` (e.g. `mock` for the deterministic dry run) |
//!
//! A missing runner script is a startup failure rather than a runtime one: the server refuses to
//! listen if it could not answer a `submit_solution` call.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use solution_mcp::backend::{default_runner_path, AntigravitySdkBackend, ValidatingBackendWrapper};
use solution_mcp::job_manager::JobManager;
use solution_mcp::mcp_server::McpServer;
use solution_mcp::token_auth::{McpTokenConfig, TokenRegistry};
use solution_mcp::SolutionBackend;

/// The environment variable that relocates the shipped runner script.
pub const RUNNER_PATH_ENV: &str = "SOLUTION_MCP_RUNNER_PATH";

/// The environment variable forwarded to the runner as `AGY_RUNNER_MODE`.
pub const RUNNER_MODE_ENV: &str = "SOLUTION_MCP_RUNNER_MODE";

/// The runner's own dry-run/mode switch.
pub const RUNNER_MODE_VAR: &str = "AGY_RUNNER_MODE";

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

/// Builds the production backend stack: the Antigravity SDK runner behind the validating wrapper.
///
/// `lookup` is the environment, injected so the startup configuration is testable without touching
/// the process environment. The result is exactly what [`JobManager`] supervises, so a test can
/// drive a real job through it.
fn backend_from_env<F>(
    lookup: F,
    job_timeout: Duration,
) -> Result<ValidatingBackendWrapper<AntigravitySdkBackend>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let script = lookup(RUNNER_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(default_runner_path);
    if !script.is_file() {
        return Err(format!(
            "the Antigravity runner script {} does not exist; set {RUNNER_PATH_ENV}",
            script.display()
        ));
    }

    let mut backend = AntigravitySdkBackend::with_python_runner(script, job_timeout);
    if let Some(mode) = lookup(RUNNER_MODE_ENV) {
        backend = backend.with_env(RUNNER_MODE_VAR, mode);
    }
    Ok(ValidatingBackendWrapper::new(backend))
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

    let backend: Arc<dyn SolutionBackend> = Arc::new(backend_from_env(
        |name| std::env::var(name).ok(),
        job_timeout,
    )?);
    if tokens.is_empty() {
        eprintln!(
            "solution-mcp: no SOLUTION_MCP_TOKENS configured; every request will be rejected \
             with 401 until a Domain C token is registered"
        );
    }

    let jobs = Arc::new(JobManager::new(Arc::clone(&backend), job_timeout));
    let server = McpServer::new(Arc::new(tokens), jobs);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!(
        "solution-mcp {} listening on {addr}/mcp (jobs timed out after {}s)",
        env!("CARGO_PKG_VERSION"),
        job_timeout.as_secs()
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use panel_protocol::{
        AssumptionProvenance, McpJobStatus, RequirementBrief, SanitizedRepoFacts,
    };
    use solution_mcp::backend::AntigravitySdkBackend;
    use solution_mcp::job_manager::JobManager;
    use solution_mcp::token_auth::{McpTokenConfig, TokenRegistry};

    use super::*;

    /// A minimal blind input: everything this server is allowed to learn about a requirement.
    fn sample_brief() -> RequirementBrief {
        RequirementBrief {
            project_id: "project-1".to_string(),
            brief_id: "brief-1".to_string(),
            title: "Stage 2".to_string(),
            goal: "produce a blind proposal from sanitized facts".to_string(),
            target_modules: vec!["<REPO_ROOT>/crates/panel-hub".to_string()],
            constraints: vec!["no private source leaves the work PC".to_string()],
            fast_track: false,
            created_at_ms: 1_732_000_000_000,
        }
    }

    fn sample_repo_facts() -> SanitizedRepoFacts {
        SanitizedRepoFacts {
            brief_id: "brief-1".to_string(),
            head_commit_sha: "b847ef5".to_string(),
            public_contracts: vec![panel_protocol::PublicContractFact {
                path: "<REPO_ROOT>/crates/panel-hub/src/db.rs".to_string(),
                item_kind: panel_protocol::ContractItemKind::Struct,
                signature: "pub struct Db { .. }".to_string(),
            }],
            constraints_and_debt: vec!["no unsafe code".to_string()],
        }
    }

    /// The backend the shipped configuration builds is the Antigravity SDK runner behind the
    /// validating wrapper, running the crate's own `runners/agy_runner.py`.
    #[test]
    fn the_shipped_configuration_installs_the_antigravity_backend() {
        let backend = backend_from_env(|_| None, Duration::from_secs(30))
            .expect("the shipped runner exists next to the crate");

        let script = backend
            .inner()
            .runner_script()
            .expect("the Antigravity backend runs a Python script");
        assert!(
            script.ends_with("runners/agy_runner.py"),
            "unexpected runner script: {script}"
        );
    }

    /// `SOLUTION_MCP_RUNNER_PATH` relocates the script, and `SOLUTION_MCP_RUNNER_MODE` reaches the
    /// runner as `AGY_RUNNER_MODE`; a missing script is a startup error rather than a per-job one.
    #[test]
    fn the_runner_path_and_mode_come_from_the_environment() {
        let script = default_runner_path();
        let relocated = script.display().to_string();
        let backend = backend_from_env(
            |name| match name {
                RUNNER_PATH_ENV => Some(relocated.clone()),
                RUNNER_MODE_ENV => Some("mock".to_string()),
                _ => None,
            },
            Duration::from_secs(30),
        )
        .expect("the relocated runner exists");
        assert_eq!(backend.inner().runner_script(), Some(relocated.as_str()));

        let missing = backend_from_env(
            |name| (name == RUNNER_PATH_ENV).then(|| "/nonexistent/agy_runner.py".to_string()),
            Duration::from_secs(30),
        )
        .err()
        .expect("a missing runner is a startup failure");
        assert!(
            missing.contains("does not exist"),
            "the error names the missing script: {missing}"
        );
    }

    /// The shipped stack answers a real job: `JobManager` → validating wrapper → the dry-run
    /// runner, so the M3-T2 invariant (one proposal, schema-checked, source-tagged) is reachable
    /// from the binary's own configuration.
    #[tokio::test]
    async fn a_job_through_the_shipped_stack_succeeds_on_the_dry_run_runner() {
        let backend = backend_from_env(
            |name| (name == RUNNER_MODE_ENV).then(|| "mock".to_string()),
            Duration::from_secs(60),
        )
        .expect("the shipped runner exists");
        let backend: Arc<dyn SolutionBackend> = Arc::new(backend);
        let manager = JobManager::new(Arc::clone(&backend), Duration::from_secs(60));

        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-a",
            "mcp_live_test_token",
            1,
        ));
        let permit = registry
            .authenticate(Some("Bearer mcp_live_test_token"))
            .expect("the test token is registered")
            .try_acquire()
            .expect("the quota has a free slot");

        let queued = manager.submit(sample_brief(), sample_repo_facts(), permit);
        let finished = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let status = manager.status(&queued.task_id).expect("the task is known");
                if matches!(
                    status.status,
                    McpJobStatus::Succeeded | McpJobStatus::Failed
                ) {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the job finishes");

        assert_eq!(
            finished.status,
            McpJobStatus::Succeeded,
            "the shipped stack produced no proposal: {:?}",
            finished.error
        );
        let proposal = finished.proposal.expect("a validated proposal");
        assert!(
            !proposal.understanding.trim().is_empty(),
            "the runner restated the requirement"
        );
        assert!(
            !proposal.assumptions.is_empty(),
            "the wrapper refuses a proposal with no assumptions"
        );
        assert!(
            proposal
                .assumptions
                .iter()
                .any(|assumption| assumption.provenance == AssumptionProvenance::VerifiedInRepo),
            "the dry-run runner classifies the premises it can cite: {proposal:?}"
        );
    }

    /// `AntigravitySdkBackend` exposes what it will execute, which is what makes the startup
    /// configuration assertable.
    #[test]
    fn the_backend_reports_its_runner_script() {
        let backend =
            AntigravitySdkBackend::with_python_runner("/tmp/runner.py", Duration::from_secs(1));
        assert_eq!(backend.program().to_string_lossy(), "python3");
        assert_eq!(backend.runner_script(), Some("/tmp/runner.py"));
    }

    /// `parse_tokens` is the only place a Domain C credential is read.
    #[test]
    fn token_entries_are_token_id_sha256_and_a_quota() {
        let tokens = parse_tokens("hub-client-a:abc123:4, hub-client-b:def456:1").expect("parsed");
        assert_eq!(tokens.len(), 2);
        assert!(parse_tokens("hub-client-a:abc123").is_err());
        assert!(parse_tokens("hub-client-a:abc123:not-a-number").is_err());
    }
}
