//! `solution-mcp` — the external, Bearer-Token-protected MCP server that generates a blind
//! [`McpProposal`] from a `RequirementBrief` and `SanitizedRepoFacts`.
//!
//! The crate is assembled in two tickets:
//!
//! * `M3-T1` (this slice): [`token_auth`] (Domain C Bearer tokens, per-token concurrency quota),
//!   [`job_manager`] (async `Queued → Running → Succeeded / Failed` jobs under a hard timeout),
//!   and [`mcp_server`] (the `POST /mcp` JSON-RPC surface exposing `submit_solution`,
//!   `get_solution_status`, and `refine_solution`).
//! * `M3-T2` (this slice): the backend module — the one-retry schema self-repair wrapper
//!   ([`ValidatingBackendWrapper`]), the Antigravity CLI subprocess supervisor
//!   ([`AgyCliBackend`] driving `agy --print` directly), the deterministic test double
//!   ([`MockSolutionBackend`]), and its process-group hygiene — all behind the
//!   [`SolutionBackend`] trait declared here.
//!
//! There is no Python in the shipped path: `docs/adr/0012-solution-mcp-uses-pure-rust-agy-cli-backend.md`
//! removed `runners/agy_runner.py` and its `AntigravitySdkBackend`, so this crate is one Rust binary
//! whose only external dependency at runtime is an authenticated `agy` on the host.
//!
//! Observability is [`diagnostics`]: every authentication failure, quota rejection and job state
//! transition writes one `solution-mcp: …` line to `stderr`, and there is deliberately no durable
//! audit store ([`docs/adr/0004-mcp-invocation-audit-is-not-shipped.md`]).
//!
//! Three credentials never mix: a `panel-web` session cookie and a `panel-hub` Worker `Node Token`
//! are both refused by [`token_auth`], which knows only its own Domain C hashes. Blindness is
//! enforced at ingress: `SubmitSolutionArgs` denies unknown fields, so a caller cannot smuggle a
//! `WorkerProposal` into this server.
//!
//! [`docs/adr/0004-mcp-invocation-audit-is-not-shipped.md`]: ../docs/adr/0004-mcp-invocation-audit-is-not-shipped.md
//!
//! See `GLOSSARY.md` for the canonical vocabulary (`RequirementBrief`, `SanitizedRepoFacts`,
//! `ProposalBody`, `McpProposal`, `solution-mcp`) used throughout.

#![forbid(unsafe_code)]

pub mod backend;
pub mod diagnostics;
pub mod job_manager;
pub mod mcp_server;
pub mod token_auth;

use async_trait::async_trait;
use panel_protocol::{ProposalBody, RequirementBrief, SanitizedRepoFacts};
use serde::{Deserialize, Serialize};

pub use backend::{
    AgyCliBackend, AgyCliConfig, McpProposal, MockMode, MockSolutionBackend, ProposalSource,
    ValidatingBackendWrapper,
};
pub use job_manager::{JobError, JobManager};
pub use mcp_server::McpServer;
pub use token_auth::{JobPermit, McpTokenConfig, QuotaExceeded, TokenAuthError, TokenRegistry};

/// Everything this server may learn about a requirement: the blind inputs, and nothing else.
///
/// There is deliberately no field able to transport a `WorkerProposal`, mirroring the ingress
/// `deny_unknown_fields` guard on [`panel_protocol::SubmitSolutionArgs`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpSolutionInput {
    /// The frozen Stage 1 output.
    pub brief: RequirementBrief,
    /// The Stage 2.1 sanitized facts.
    pub repo_facts: SanitizedRepoFacts,
    /// Optional steering hints; empty for the plain `submit_solution` path.
    pub focus_hints: Vec<String>,
    /// Sanitized `/grill-with-docs` Q&A conclusions and Commander notes (`ADR-0017`).
    #[serde(default)]
    pub clarified_constraints: Vec<String>,
    /// Present only for a `refine_solution` round.
    pub refinement_context: Option<RefinementContext>,
}

/// The previous round plus the Commander's feedback, for a `refine_solution` job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefinementContext {
    /// The proposal produced by the round being refined.
    pub previous_proposal: ProposalBody,
    /// What the Commander wants different this round.
    pub human_feedback: String,
    /// `<REPO_ROOT>/...` constraints the new proposal must respect.
    pub conflict_constraints: Vec<String>,
}

/// Why a backend could not produce a proposal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// The backend ran but reported a failure.
    #[error("{0}")]
    Failed(String),
    /// The backend ran but returned something the validating wrapper refused.
    #[error("backend output was rejected: {0}")]
    InvalidOutput(String),
    /// The backend could not be reached or driven (spawn, pipe, or timeout failure).
    #[error("backend transport failed: {0}")]
    Transport(String),
}

/// A pluggable high-compute reasoning backend.
///
/// The single method returns the raw JSON text so the validating wrapper
/// ([`ValidatingBackendWrapper`]) owns schema conformance: it parses a [`ProposalBody`], re-asks
/// once with `schema_error_feedback`, and only then hands a validated proposal to the job manager.
/// `schema_error_feedback` is `None` on the first attempt.
#[async_trait]
pub trait SolutionBackend: Send + Sync {
    /// Generates one `McpProposal` (as JSON) for `input`.
    async fn generate_proposal(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError>;
}

/// Sharing a backend behind an [`Arc`] is not a different backend: forward to the inner one.
///
/// This is what lets one process own a backend for the job manager while a test (or an operator
/// endpoint) keeps a handle on the same instance to read its call log.
#[async_trait]
impl<T: SolutionBackend + ?Sized> SolutionBackend for std::sync::Arc<T> {
    async fn generate_proposal(
        &self,
        input: &McpSolutionInput,
        schema_error_feedback: Option<&str>,
    ) -> Result<String, BackendError> {
        self.as_ref()
            .generate_proposal(input, schema_error_feedback)
            .await
    }
}

#[cfg(test)]
pub(crate) mod support {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use panel_protocol::{
        AssumptionProvenance, ContractItemKind, EstimatedScope, ProposalAssumption, ProposalBody,
        PublicContractFact, RequirementBrief, RiskMitigation, SanitizedRepoFacts, ScopeComplexity,
    };
    use tokio::sync::Notify;

    use super::{BackendError, McpSolutionInput, SolutionBackend};
    /// What the double answers a call with.
    pub(crate) enum MockReply {
        /// A valid `ProposalBody`, serialized for the caller.
        Proposal(Box<ProposalBody>),
        /// Raw text handed back verbatim (to simulate a malformed model response).
        Raw(String),
        /// A backend-side failure.
        Fail(String),
        /// The backend panics instead of answering, which is what proves the quota is panic-safe.
        Panic,
    }

    /// The two gates of a [`MockBackend::gated`] double, held by the test.
    pub(crate) struct MockGate {
        /// Notified once the job has actually entered the backend.
        pub started: Arc<Notify>,
        /// Notify this to let the backend return.
        pub release: Arc<Notify>,
    }

    /// How a [`MockBackend`] answers one call.
    type Reply = Box<dyn Fn() -> MockReply + Send + Sync>;

    /// The deterministic `SolutionBackend` double used at both test seams.
    pub(crate) struct MockBackend {
        reply: Reply,
        gate: Option<(Arc<Notify>, Arc<Notify>)>,
        delay: Option<std::time::Duration>,
        inputs: Mutex<Vec<McpSolutionInput>>,
        calls: AtomicUsize,
    }

    impl MockBackend {
        fn build(
            reply: impl Fn() -> MockReply + Send + Sync + 'static,
            gate: Option<(Arc<Notify>, Arc<Notify>)>,
        ) -> Arc<Self> {
            Self::build_with(reply, gate, None)
        }

        fn build_with(
            reply: impl Fn() -> MockReply + Send + Sync + 'static,
            gate: Option<(Arc<Notify>, Arc<Notify>)>,
            delay: Option<std::time::Duration>,
        ) -> Arc<Self> {
            Arc::new(Self {
                reply: Box::new(reply),
                gate,
                delay,
                inputs: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
            })
        }

        /// Always answers with `proposal`.
        pub(crate) fn proposal(proposal: ProposalBody) -> Arc<Self> {
            Self::build(
                move || MockReply::Proposal(Box::new(proposal.clone())),
                None,
            )
        }

        /// Always fails with `message`.
        pub(crate) fn failing(message: &str) -> Arc<Self> {
            let message = message.to_string();
            Self::build(move || MockReply::Fail(message.clone()), None)
        }

        /// Always answers with the raw text `json`.
        pub(crate) fn raw(json: &str) -> Arc<Self> {
            let json = json.to_string();
            Self::build(move || MockReply::Raw(json.clone()), None)
        }

        /// Answers with `proposal`, but only after the test releases the gate; the test can await
        /// `gate.started` to observe the job as `running`.
        pub(crate) fn gated(proposal: ProposalBody) -> (Arc<Self>, MockGate) {
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let backend = Self::build(
                move || MockReply::Proposal(Box::new(proposal.clone())),
                Some((Arc::clone(&started), Arc::clone(&release))),
            );
            (backend, MockGate { started, release })
        }

        /// Always panics instead of answering.
        pub(crate) fn panicking() -> Arc<Self> {
            Self::build(|| MockReply::Panic, None)
        }

        /// Answers malformed JSON first and a valid proposal afterwards, each after `delay`.
        ///
        /// This is the shape the repair loop sees from a real backend: two attempts inside one job,
        /// which is what the manager's outer timeout must not cut short.
        pub(crate) fn slow_repair(delay: std::time::Duration) -> Arc<Self> {
            let attempt = Arc::new(AtomicUsize::new(0));
            let proposal = sample_proposal();
            let repaired = serde_json::to_string(&crate::backend::McpProposal {
                source: crate::backend::ProposalSource::SolutionMcp,
                body: proposal,
            })
            .expect("a proposal always serializes");
            Self::build_with(
                move || {
                    if attempt.fetch_add(1, Ordering::SeqCst) == 0 {
                        MockReply::Raw("{\"understanding\": \"a reply that".to_string())
                    } else {
                        MockReply::Raw(repaired.clone())
                    }
                },
                None,
                Some(delay),
            )
        }

        /// How many times the backend was invoked.
        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        /// Every input the backend was invoked with, in order.
        pub(crate) fn inputs(&self) -> Vec<McpSolutionInput> {
            self.inputs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl SolutionBackend for MockBackend {
        async fn generate_proposal(
            &self,
            input: &McpSolutionInput,
            _schema_error_feedback: Option<&str>,
        ) -> Result<String, BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inputs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(input.clone());

            if let Some((started, release)) = &self.gate {
                started.notify_one();
                release.notified().await;
            }
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }

            match (self.reply)() {
                MockReply::Proposal(proposal) => {
                    Ok(serde_json::to_string(&proposal).expect("a ProposalBody always serializes"))
                }
                MockReply::Raw(raw) => Ok(raw),
                MockReply::Fail(message) => Err(BackendError::Failed(message)),
                MockReply::Panic => panic!("the mock backend panicked mid-proposal"),
            }
        }
    }

    /// A frozen Stage 1 output.
    pub(crate) fn sample_brief() -> RequirementBrief {
        RequirementBrief {
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            title: "External solution MCP server".to_string(),
            goal: "generate a blind proposal from sanitized facts".to_string(),
            target_modules: vec!["<REPO_ROOT>/crates/solution-mcp".to_string()],
            constraints: vec!["no private source code leaves the work PC".to_string()],
            fast_track: false,
            created_at_ms: 1_732_000_000_000,
        }
    }

    /// The Stage 2.1 sanitized facts for [`sample_brief`].
    pub(crate) fn sample_repo_facts() -> SanitizedRepoFacts {
        SanitizedRepoFacts {
            brief_id: "brief-42".to_string(),
            head_commit_sha: "387d43b".to_string(),
            public_contracts: vec![PublicContractFact {
                path: "<REPO_ROOT>/crates/panel-protocol/src/wire.rs".to_string(),
                item_kind: ContractItemKind::Struct,
                signature: "pub struct SubmitSolutionArgs".to_string(),
            }],
            constraints_and_debt: vec!["panel-protocol must stay zero-I/O".to_string()],
        }
    }

    /// The blind input a `submit_solution` job hands its backend.
    pub(crate) fn sample_input() -> McpSolutionInput {
        McpSolutionInput {
            brief: sample_brief(),
            repo_facts: sample_repo_facts(),
            focus_hints: Vec::new(),
            clarified_constraints: Vec::new(),
            refinement_context: None,
        }
    }

    /// A valid `McpProposal` body: provenance-tagged assumptions, as the skill demands.
    pub(crate) fn sample_proposal() -> ProposalBody {
        ProposalBody {
            understanding: "Expose the three solution tools over JSON-RPC".to_string(),
            architecture_changes: vec!["add a token registry and a job manager".to_string()],
            interface_and_data_flow: "hub POSTs /mcp, polls task_id".to_string(),
            ux_or_interaction_design: "no new UI; the hub polls".to_string(),
            assumptions: vec![
                ProposalAssumption {
                    statement: "SubmitSolutionArgs already denies unknown fields".to_string(),
                    provenance: AssumptionProvenance::VerifiedInRepo,
                },
                ProposalAssumption {
                    statement: "Antigravity SDK is reachable from the external host".to_string(),
                    provenance: AssumptionProvenance::Inferred,
                },
            ],
            risks_and_mitigations: vec![RiskMitigation {
                risk: "a hung SDK call burns a quota slot".to_string(),
                mitigation: "hard job timeout".to_string(),
            }],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Medium,
                modules_touched: vec!["<REPO_ROOT>/crates/solution-mcp".to_string()],
                estimated_ticket_count: 2,
            },
        }
    }
}
