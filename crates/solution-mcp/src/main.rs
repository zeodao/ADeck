//! `solution-mcp` server entry point.
//!
//! The shipped server is the Domain C blind-proposal service: Bearer authentication, the per-token
//! concurrency quota, the asynchronous job manager, and the real [`AgyCliBackend`] — one stateless
//! `agy --print` child process per job, in a fresh empty temp directory and its own process group —
//! behind the [`ValidatingBackendWrapper`] that enforces the `ProposalBody` schema, the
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
//! | `SOLUTION_MCP_BACKEND` | `agy_cli` | `agy_cli` (the host CLI) or `mock` (deterministic) |
//! | `SOLUTION_MCP_AGY_BINARY` | `agy` | the `agy` executable, resolved through `PATH` |
//! | `SOLUTION_MCP_AGY_PROJECT` | `panel-solution-mcp` | the isolated `agy` project |
//! | `SOLUTION_MCP_AGY_MODEL` | — | optional `--model` |
//! | `SOLUTION_MCP_AGY_EFFORT` | — | optional `--effort` |
//! | `SOLUTION_MCP_JOB_TIMEOUT_SECS` | `180` | per-**attempt** timeout; `agy` also receives it as `--print-timeout` |
//!
//! The per-attempt budget is deliberately not the per-job budget: a job may spend one attempt plus
//! the wrapper's single repair retry, so [`JobManager::with_attempt_budget`] sizes the outer
//! supervisor above both. Nothing about `agy` is checked at startup — an absent CLI is a per-job
//! transport failure that names `SOLUTION_MCP_AGY_BINARY`, not a reason to refuse to listen; a
//! missing *credential* is likewise a warning, because the Hub's token may not exist yet.
//!
//! `GET /health` answerers without a credential for the same reason a probe exists at all.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use solution_mcp::backend::{AgyCliBackend, ValidatingBackendWrapper};
use solution_mcp::job_manager::JobManager;
use solution_mcp::mcp_server::McpServer;
use solution_mcp::token_auth::{McpTokenConfig, TokenRegistry};
use solution_mcp::{MockMode, MockSolutionBackend, SolutionBackend};

/// The environment variable that selects the reasoning backend.
pub const BACKEND_ENV: &str = "SOLUTION_MCP_BACKEND";

/// The backend a deployment gets when nothing is selected.
pub const DEFAULT_BACKEND: &str = "agy_cli";

/// Which reasoning backend this process installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// The host's Antigravity CLI, one `agy --print` process per job (`docs/adr/0012-…`).
    AgyCli,
    /// The in-process deterministic double, for offline and end-to-end runs.
    Mock,
}

impl BackendKind {
    /// Reads the selection from `lookup` (the environment, injected so it is testable).
    pub fn from_env<F>(lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let raw = lookup(BACKEND_ENV)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_BACKEND.to_string());
        Self::parse(&raw)
    }

    /// Parses one selection, naming the variable and the legal values when it is not one of them.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "agy_cli" => Ok(Self::AgyCli),
            "mock" => Ok(Self::Mock),
            other => Err(format!(
                "{BACKEND_ENV} must be `agy_cli` or `mock`, found `{other}`"
            )),
        }
    }

    /// The spelling this backend is configured with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgyCli => "agy_cli",
            Self::Mock => "mock",
        }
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

/// Builds the selected backend behind the validating wrapper: exactly what `JobManager` supervises.
///
/// `lookup` is the environment, injected so the startup configuration is testable without touching
/// the process environment.
pub fn backend_from_env<F>(
    lookup: F,
    attempt_timeout: Duration,
) -> Result<Arc<dyn SolutionBackend>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let kind = BackendKind::from_env(&lookup)?;
    Ok(match kind {
        BackendKind::AgyCli => Arc::new(ValidatingBackendWrapper::new(AgyCliBackend::from_env(
            &lookup,
            attempt_timeout,
        ))),
        BackendKind::Mock => Arc::new(ValidatingBackendWrapper::new(MockSolutionBackend::new(
            MockMode::Valid,
        ))),
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr: SocketAddr = std::env::var("SOLUTION_MCP_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8787".to_string())
        .parse()?;
    let attempt_timeout = Duration::from_secs(
        std::env::var("SOLUTION_MCP_JOB_TIMEOUT_SECS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(180),
    );
    let lookup = |name: &str| std::env::var(name).ok();

    let mut tokens = TokenRegistry::new();
    for config in parse_tokens(&std::env::var("SOLUTION_MCP_TOKENS").unwrap_or_default())? {
        // An operator's typo is a startup failure, not a credential that silently never matches.
        tokens.try_register(config)?;
    }

    let backend = backend_from_env(lookup, attempt_timeout)?;
    if tokens.is_empty() {
        eprintln!(
            "solution-mcp: no SOLUTION_MCP_TOKENS configured; every request will be rejected \
             with 401 until a Domain C token is registered"
        );
    }

    let jobs = Arc::new(JobManager::with_attempt_budget(
        Arc::clone(&backend),
        attempt_timeout,
    ));
    let server = McpServer::new(Arc::new(tokens), jobs);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!(
        "solution-mcp {} listening on {addr}/mcp (backend {}, {}s per agy attempt, jobs timed out \
         after {}s, health at /health)",
        env!("CARGO_PKG_VERSION"),
        BackendKind::from_env(lookup)
            .map(BackendKind::as_str)
            .unwrap_or("unknown"),
        attempt_timeout.as_secs(),
        JobManager::outer_timeout_for(attempt_timeout).as_secs(),
    );
    axum::serve(
        listener,
        // `connect_info` is what lets an auth-rejection diagnostic name the peer address.
        server
            .router()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    // The signal itself is `panel-process`'s: both binaries stop on `Ctrl-C` and on
    // `SIGTERM`, which is what `systemctl stop` sends.
    .with_graceful_shutdown(panel_process::shutdown_signal())
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use panel_protocol::{
        AssumptionProvenance, McpJobStatus, RequirementBrief, SanitizedRepoFacts,
    };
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

    /// The shipped configuration installs the `agy` CLI backend and does not require the binary to
    /// exist yet: an absent CLI fails the individual job, it does not stop the server from starting.
    #[test]
    fn the_default_backend_is_the_agy_cli() {
        assert_eq!(BackendKind::from_env(|_| None), Ok(BackendKind::AgyCli));
        assert_eq!(
            BackendKind::from_env(|_| Some(String::new())),
            Ok(BackendKind::AgyCli),
            "an empty variable means `unset`"
        );
        assert!(
            backend_from_env(|_| None, Duration::from_secs(30)).is_ok(),
            "no `agy` on PATH is a per-job failure, not a startup one"
        );
    }

    #[test]
    fn the_backend_selection_and_its_overrides_come_from_the_environment() {
        assert_eq!(
            BackendKind::from_env(|name| (name == BACKEND_ENV).then(|| "mock".to_string())),
            Ok(BackendKind::Mock)
        );
        assert_eq!(BackendKind::parse("agy_cli"), Ok(BackendKind::AgyCli));
        assert_eq!(BackendKind::AgyCli.as_str(), "agy_cli");
        assert_eq!(BackendKind::Mock.as_str(), "mock");

        let refused =
            BackendKind::from_env(|name| (name == BACKEND_ENV).then(|| "sdk".to_string()))
                .expect_err("the removed Python SDK backend is not a legal selection");
        assert!(
            refused.contains(BACKEND_ENV)
                && refused.contains("agy_cli")
                && refused.contains("mock"),
            "the refusal names the variable and the legal values: {refused}"
        );
    }

    /// The shipped stack answers a real job end to end: `JobManager` → validating wrapper → the
    /// selected backend. `mock` is the deterministic selection here; the real `agy` seam is the
    /// stub-`agy` tests in `backend::agy_cli`.
    #[tokio::test]
    async fn a_job_through_the_mock_backend_succeeds() {
        let backend = backend_from_env(
            |name| (name == BACKEND_ENV).then(|| "mock".to_string()),
            Duration::from_secs(60),
        )
        .expect("the mock backend needs no host CLI");
        let manager =
            JobManager::with_attempt_budget(Arc::clone(&backend), Duration::from_secs(60));

        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-a",
            "mcp_live_test_token",
            1,
        ));
        let grant = registry
            .authenticate(Some("Bearer mcp_live_test_token"))
            .expect("the test token is registered");
        let token_id = grant.token_id().to_string();

        let queued = manager.submit(
            sample_brief(),
            sample_repo_facts(),
            grant.try_acquire().expect("the quota has a free slot"),
        );
        let finished = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let status = manager
                    .status(&queued.task_id, &token_id)
                    .expect("the task is known");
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
            !proposal.assumptions.is_empty(),
            "the wrapper refuses a proposal with no assumptions"
        );
        assert!(
            proposal
                .assumptions
                .iter()
                .any(|assumption| assumption.provenance == AssumptionProvenance::VerifiedInRepo),
            "the proposal classifies the premises it can cite: {proposal:?}"
        );
    }

    /// `parse_tokens` is the only place a Domain C credential is read, and the registry refuses a
    /// hash that could never match.
    #[test]
    fn token_entries_are_token_id_sha256_and_a_quota() {
        let digest_a = "a".repeat(64);
        let digest_b = "b".repeat(64);
        let tokens = parse_tokens(&format!(
            "hub-client-a:{digest_a}:4, hub-client-b:{digest_b}:1"
        ))
        .expect("parsed");
        assert_eq!(tokens.len(), 2);
        assert!(parse_tokens("hub-client-a:abc123").is_err());
        assert!(parse_tokens("hub-client-a:abc123:not-a-number").is_err());

        let mut registry = TokenRegistry::new();
        for config in tokens {
            registry
                .try_register(config)
                .expect("a well-formed 64-hex digest is accepted");
        }
        assert!(!registry.is_empty());
        assert!(
            registry
                .try_register(McpTokenConfig::new("hub-client-c", "abc123", 1))
                .is_err(),
            "a short hash is a startup failure rather than a dead credential"
        );
    }
}
