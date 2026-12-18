//! `BlindMcpClient` — the anti-anchoring bridge from `panel-hub` to `solution-mcp`.
//!
//! See `docs/specs/stage2-dual-proposal.md` §"Stage 2.2 物理隔离盲出方案" and
//! `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries" → `mcp_client`.
//!
//! # Blindness is a type signature, not a convention
//!
//! ```text
//! submit_blind_solution(&self, brief: &RequirementBrief, repo_facts: &SanitizedRepoFacts)
//! ```
//!
//! There is no parameter, field, or builder on this type that can carry a `ProposalBody`, so a
//! `WorkerProposal` cannot reach `solution-mcp` even by mistake: the compiler has nothing to lend
//! it. The M1 wire structs behind the call ([`SubmitSolutionArgs`], [`RefineSolutionArgs`]) add a
//! `deny_unknown_fields` guard on the server side, and the tests below read the raw bytes the
//! client actually put on the socket rather than trusting the type.
//!
//! # Async job, bounded wait
//!
//! `solution-mcp` never answers inline: `submit_solution` / `refine_solution` return a task id,
//! and [`BlindMcpClient::await_blind_solution`] polls `get_solution_status` until the job leaves
//! `queued`/`running`. Three budgets bound that loop — [`McpCallPolicy::request_timeout`] per
//! HTTP request, [`McpCallPolicy::solution_budget`] for the whole wait, and
//! [`McpCallPolicy::max_attempts`] for transient transport failures — so a dead external service
//! degrades the round in bounded time instead of parking a Hub task forever.
//!
//! # Wire shape
//!
//! JSON-RPC 2.0 over `POST <endpoint>`, `Authorization: Bearer <mcp token>` (Domain C, distinct
//! from the Web session and the Worker `Node Token`):
//!
//! ```json
//! {"jsonrpc":"2.0","id":1,"method":"tools/call",
//!  "params":{"name":"submit_solution","arguments":{"brief":{…},"repo_facts":{…}}}}
//! ```

use std::time::Duration;

use panel_protocol::wire::{
    GetSolutionStatusArgs, GetSolutionStatusResult, McpJobStatus, RefineSolutionArgs,
    RefineSolutionResult, SubmitSolutionArgs, SubmitSolutionResult, GET_SOLUTION_STATUS_TOOL,
    REFINE_SOLUTION_TOOL, SUBMIT_SOLUTION_TOOL,
};
use panel_protocol::{ProposalBody, RequirementBrief, SanitizedRepoFacts};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::HubError;

/// The JSON-RPC `id` this client stamps on every call.
///
/// The Hub has at most one request in flight per call site, so a constant is enough to pair a
/// response with its request, and [`BlindMcpClient::post_once`] proves the pairing: an answer
/// carrying any other `id` is refused as [`HubError::McpRefused`] rather than accepted as this
/// call's result.
const JSON_RPC_ID: u32 = 1;

/// Bound on one `solution-mcp` round trip, and the retry/backoff policy around it.
///
/// Defaults are sized for the real deployment: `solution-mcp` runs a high-compute backend behind
/// an async job manager, so a single request is quick while the job itself can take minutes. A
/// Stage 2 round that cannot finish inside [`Self::solution_budget`] degrades to
/// `FailedDegraded` — the Commander then chooses retry or single-proposal execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallPolicy {
    /// Ceiling on one HTTP request, including connect and body read.
    pub request_timeout: Duration,
    /// Initial sleep between `get_solution_status` polls (grows exponentially up to
    /// [`Self::poll_max_interval`]).
    pub poll_interval: Duration,
    /// Ceiling on the exponential polling backoff between `get_solution_status` polls.
    pub poll_max_interval: Duration,
    /// Total budget for one job to reach `succeeded` or `failed`.
    pub solution_budget: Duration,
    /// Attempts per HTTP call before a transport failure becomes [`HubError::McpTransport`].
    pub max_attempts: u32,
    /// Sleep between attempts.
    pub retry_backoff: Duration,
}

impl Default for McpCallPolicy {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(20),
            poll_interval: Duration::from_millis(250),
            poll_max_interval: Duration::from_secs(2),
            solution_budget: Duration::from_secs(180),
            max_attempts: 3,
            retry_backoff: Duration::from_millis(200),
        }
    }
}

impl McpCallPolicy {
    /// The same policy with a short budget, for tests and for a Hub run against a stub backend.
    pub fn with_short_budgets() -> Self {
        Self {
            request_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(5),
            poll_max_interval: Duration::from_millis(40),
            solution_budget: Duration::from_millis(500),
            max_attempts: 2,
            retry_backoff: Duration::from_millis(5),
        }
    }
}

/// The handle of one queued `solution-mcp` job.
///
/// Only the task id crosses back into the Hub: the proposal itself is fetched later by
/// [`BlindMcpClient::await_blind_solution`], so a long external job never blocks the event that
/// started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpJobTicket {
    /// The `solution-mcp` job identifier.
    pub task_id: String,
}

impl McpJobTicket {
    /// A ticket for `task_id`.
    pub fn new(task_id: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
        }
    }
}

/// The Hub's client for `solution-mcp`.
///
/// Deliberately holds no repository data, no worker data and no proposal: it can only be called
/// with a [`RequirementBrief`] and a [`SanitizedRepoFacts`], which is the physical isolation the
/// anti-anchoring rule in `GLOSSARY.md` §3 requires.
///
/// `Debug` is implemented by hand: the Domain C `MCP Bearer Token` is a server-side credential, so
/// no `{:?}` on this client (or on any struct holding it) may write it to a log.
#[derive(Clone)]
pub struct BlindMcpClient {
    endpoint: String,
    bearer_token: String,
    http: reqwest::Client,
    policy: McpCallPolicy,
}

impl std::fmt::Debug for BlindMcpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BlindMcpClient")
            .field("endpoint", &self.endpoint)
            .field("bearer_token", &"<redacted>")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl BlindMcpClient {
    /// A client for `endpoint` (e.g. `https://mcp.example/mcp`) authenticating with the Domain C
    /// `MCP Bearer Token`.
    ///
    /// # Panics
    ///
    /// Panics if the TLS/HTTP stack cannot be initialised, which can only mean a broken build.
    pub fn new(endpoint: impl Into<String>, bearer_token: impl Into<String>) -> Self {
        let policy = McpCallPolicy::default();
        let http = reqwest::Client::builder()
            .timeout(policy.request_timeout)
            .build()
            .expect("the TLS/HTTP client stack is initialised at build time");
        Self {
            endpoint: endpoint.into(),
            bearer_token: bearer_token.into(),
            http,
            policy,
        }
    }

    /// Replace the retry/timeout policy.
    ///
    /// The HTTP client is rebuilt so [`McpCallPolicy::request_timeout`] applies to the connection
    /// pool as well, not only to the per-request budget.
    pub fn with_policy(mut self, policy: McpCallPolicy) -> Self {
        self.http = reqwest::Client::builder()
            .timeout(policy.request_timeout)
            .build()
            .expect("the TLS/HTTP client stack is initialised at build time");
        self.policy = policy;
        self
    }

    /// The endpoint this client posts to.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The policy this client applies.
    pub fn policy(&self) -> &McpCallPolicy {
        &self.policy
    }

    /// Queue a blind `McpProposal` generation.
    ///
    /// This is the whole blind-proposal boundary: `brief` and `repo_facts` are the only inputs,
    /// so the Worker's own proposal is not merely omitted by discipline, it is unable to be
    /// expressed here.
    ///
    /// # Errors
    ///
    /// [`HubError::McpTransport`] when every attempt failed at the transport level,
    /// [`HubError::McpRefused`] when `solution-mcp` rejected the call.
    pub async fn submit_blind_solution(
        &self,
        brief: &RequirementBrief,
        repo_facts: &SanitizedRepoFacts,
    ) -> Result<McpJobTicket, HubError> {
        self.submit_blind_solution_with_constraints(brief, repo_facts, &[])
            .await
    }

    /// Queue a blind proposal job carrying sanitized `/grill-with-docs` `clarified_constraints`.
    pub async fn submit_blind_solution_with_constraints(
        &self,
        brief: &RequirementBrief,
        repo_facts: &SanitizedRepoFacts,
        clarified_constraints: &[String],
    ) -> Result<McpJobTicket, HubError> {
        let args = SubmitSolutionArgs {
            brief: brief.clone(),
            repo_facts: repo_facts.clone(),
            clarified_constraints: clarified_constraints.to_vec(),
        };
        let result: SubmitSolutionResult = self.call_tool(SUBMIT_SOLUTION_TOOL, &args).await?;
        Ok(McpJobTicket::new(result.task_id))
    }

    /// Queue a `round + 1` refinement of `previous`, steered by the Commander's feedback.
    ///
    /// The refinement reuses the previous job's brief and facts on the `solution-mcp` side, so no
    /// proposal of any kind is sent from the Hub — the server already holds the only proposal it
    /// may see.
    ///
    /// # Errors
    ///
    /// As [`Self::submit_blind_solution`].
    pub async fn refine_blind_solution(
        &self,
        previous: &McpJobTicket,
        human_feedback: &str,
        conflict_constraints: &[String],
    ) -> Result<McpJobTicket, HubError> {
        let args = RefineSolutionArgs {
            previous_task_id: previous.task_id.clone(),
            human_feedback: human_feedback.to_string(),
            conflict_constraints: conflict_constraints.to_vec(),
        };
        let result: RefineSolutionResult = self.call_tool(REFINE_SOLUTION_TOOL, &args).await?;
        Ok(McpJobTicket::new(result.task_id))
    }

    /// Wait for `ticket` to reach `succeeded`, returning its `McpProposal`.
    ///
    /// # Errors
    ///
    /// [`HubError::McpJobFailed`] when the job reports `failed`,
    /// [`HubError::McpTimeout`] when [`McpCallPolicy::solution_budget`] runs out first, or the
    /// transport/protocol errors of [`Self::call_tool`].
    pub async fn await_blind_solution(
        &self,
        ticket: &McpJobTicket,
    ) -> Result<ProposalBody, HubError> {
        let started = std::time::Instant::now();
        let max_delay = self.policy.poll_max_interval.max(self.policy.poll_interval);
        let mut delay = self.policy.poll_interval;
        loop {
            let args = GetSolutionStatusArgs {
                task_id: ticket.task_id.clone(),
            };
            let status: GetSolutionStatusResult =
                self.call_tool(GET_SOLUTION_STATUS_TOOL, &args).await?;

            match status.status {
                McpJobStatus::Succeeded => {
                    return status.proposal.ok_or_else(|| HubError::McpJobFailed {
                        task_id: ticket.task_id.clone(),
                        error: "the job succeeded without a proposal".to_string(),
                    })
                }
                McpJobStatus::Failed => {
                    return Err(HubError::McpJobFailed {
                        task_id: ticket.task_id.clone(),
                        error: status.error.unwrap_or_else(|| "no diagnostic".to_string()),
                    })
                }
                McpJobStatus::Queued | McpJobStatus::Running => {
                    let elapsed = started.elapsed();
                    if elapsed >= self.policy.solution_budget {
                        return Err(HubError::McpTimeout {
                            task_id: ticket.task_id.clone(),
                            budget_ms: self.policy.solution_budget.as_millis() as u64,
                        });
                    }
                    let remaining = self.policy.solution_budget.saturating_sub(elapsed);
                    tokio::time::sleep(delay.min(remaining)).await;
                    delay = delay.saturating_mul(2).min(max_delay);
                }
            }
        }
    }

    /// One `tools/call`, retried while the failure is transport-level.
    async fn call_tool<T: DeserializeOwned>(
        &self,
        tool: &str,
        arguments: &impl Serialize,
    ) -> Result<T, HubError> {
        let request = json!({
            "jsonrpc": "2.0",
            "id": JSON_RPC_ID,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });

        let attempts = self.policy.max_attempts.max(1);
        let mut last_detail = String::new();
        for attempt in 1..=attempts {
            match self.post_once(&request).await {
                Ok(value) => {
                    return serde_json::from_value(value).map_err(|error| HubError::McpRefused {
                        detail: format!("`{tool}` result is not the M1 shape: {error}"),
                    })
                }
                Err(Attempt::Fatal(error)) => return Err(error),
                Err(Attempt::Retryable(detail)) => {
                    last_detail = detail;
                    if attempt < attempts {
                        tokio::time::sleep(self.policy.retry_backoff).await;
                    }
                }
            }
        }

        Err(HubError::McpTransport {
            attempts,
            detail: last_detail,
        })
    }

    /// One HTTP round trip, classified as fatal or worth retrying.
    async fn post_once(&self, request: &Value) -> Result<Value, Attempt> {
        let response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.bearer_token)
            .json(request)
            .send()
            .await
            .map_err(|error| Attempt::Retryable(format!("request failed: {error}")))?;

        let status = response.status();
        if status.as_u16() == 429 || status.is_server_error() {
            return Err(Attempt::Retryable(format!("HTTP {status}")));
        }
        if !status.is_success() {
            // A rejected credential or a refused argument will not become valid on a retry.
            let detail = response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(512)
                .collect::<String>();
            return Err(Attempt::Fatal(HubError::McpRefused {
                detail: format!("HTTP {status}: {detail}"),
            }));
        }

        // A truncated or non-JSON body on a 200 is usually a proxy reset or HTML gateway page
        // rather than a definitive refusal, so retry within `max_attempts`.
        let body: Value = response
            .json()
            .await
            .map_err(|error| Attempt::Retryable(format!("response body is not JSON: {error}")))?;

        match body.get("id") {
            Some(id) if id.as_u64() == Some(u64::from(JSON_RPC_ID)) => {}
            Some(id) => {
                return Err(Attempt::Fatal(HubError::McpRefused {
                    detail: format!(
                        "the JSON-RPC answer carries id {id}, not this call's {JSON_RPC_ID}"
                    ),
                }));
            }
            None => {
                return Err(Attempt::Fatal(HubError::McpRefused {
                    detail: format!("the JSON-RPC answer is missing id (expected {JSON_RPC_ID})"),
                }));
            }
        }

        if let Some(error) = body.get("error") {
            return Err(Attempt::Fatal(HubError::McpRefused {
                detail: error.to_string().chars().take(512).collect(),
            }));
        }

        body.get("result").cloned().ok_or_else(|| {
            Attempt::Fatal(HubError::McpRefused {
                detail: "the JSON-RPC answer carries neither result nor error".to_string(),
            })
        })
    }
}

/// The verdict of one HTTP attempt: retry it, or give up with `HubError`.
enum Attempt {
    /// A transient failure; the call may be retried.
    Retryable(String),
    /// A definitive refusal.
    Fatal(HubError),
}

// ---------------------------------------------------------------------------
// Test double
// ---------------------------------------------------------------------------

/// A scripted `solution-mcp` on a real loopback socket, recording the raw requests it received.
///
/// The wire-inspection tests need the bytes that actually left the process, so the double is a
/// real axum server on `127.0.0.1:0` rather than a mocked transport: `Content-Length`, headers and
/// JSON serialisation all go through the same stack the production client uses.
#[cfg(test)]
pub(crate) mod mock {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::Json;
    use axum::Router;
    use panel_protocol::wire::{
        GetSolutionStatusResult, McpJobStatus, RefineSolutionResult, SubmitSolutionResult,
    };
    use panel_protocol::ProposalBody;
    use serde_json::{json, Value};

    /// One request the double received, exactly as it arrived.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RecordedRequest {
        /// The request path, e.g. `/mcp`.
        pub path: String,
        /// The `Authorization` header, when the caller sent one.
        pub authorization: Option<String>,
        /// The raw request body, as text.
        pub body: String,
    }

    /// How the double should answer.
    #[derive(Debug, Clone)]
    pub enum Script {
        /// Queue a job, answer `running` for `running_polls` status calls, then `succeeded`.
        Succeeds {
            /// The proposal the job produces.
            proposal: Box<ProposalBody>,
            /// How many `get_solution_status` calls answer `running` first.
            running_polls: usize,
        },
        /// Fail the first `failures` jobs, then answer like [`Script::Succeeds`].
        ///
        /// This is how a degraded round is exercised end to end: the Commander's "Retry MCP" must
        /// be able to succeed after the transient outage that degraded the round.
        FailsThenSucceeds {
            /// The proposal the surviving job produces.
            proposal: Box<ProposalBody>,
            /// How many queued jobs fail before one succeeds.
            failures: usize,
        },
        /// Queue a job, then answer `failed` with a diagnostic.
        JobFails(String),
        /// Queue a job, then answer `running` forever.
        NeverCompletes,
        /// Answer every request with `HTTP 500`.
        TransportFailure,
        /// Answer every request with a JSON-RPC error.
        ProtocolError(String),
        /// Answer a valid result, but under another request's JSON-RPC `id`.
        ForeignResponseId,
        /// Answer a valid result, but omit the JSON-RPC `id` field altogether.
        MissingResponseId,
        /// Return a truncated non-JSON 200 body for the first request, then succeed normally.
        TruncatedThenSucceeds {
            /// The proposal returned once JSON resumes.
            proposal: Box<ProposalBody>,
        },
    }

    #[derive(Debug, Default)]
    struct MockState {
        requests: Vec<RecordedRequest>,
        /// `task_id` → how many status polls it has received.
        polls: std::collections::HashMap<String, usize>,
        jobs: usize,
    }

    struct Shared {
        script: Script,
        state: Mutex<MockState>,
    }

    /// A running `solution-mcp` double.
    pub struct MockSolutionMcp {
        shared: Arc<Shared>,
        endpoint: String,
        server: tokio::task::JoinHandle<()>,
    }

    impl MockSolutionMcp {
        /// Start a double answering with `script`.
        pub async fn start(script: Script) -> Self {
            let shared = Arc::new(Shared {
                script,
                state: Mutex::new(MockState::default()),
            });
            let app = Router::new()
                .route("/mcp", post(handle))
                .with_state(Arc::clone(&shared));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a loopback port is available");
            let address: SocketAddr = listener.local_addr().expect("the socket is bound");
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                shared,
                endpoint: format!("http://{address}/mcp"),
                server,
            }
        }

        /// The `POST <endpoint>` URL to hand to [`super::BlindMcpClient::new`].
        pub fn endpoint(&self) -> &str {
            &self.endpoint
        }

        /// Every request the double has received, in arrival order.
        pub fn requests(&self) -> Vec<RecordedRequest> {
            self.shared
                .state
                .lock()
                .expect("mock state is not poisoned")
                .requests
                .clone()
        }

        /// The concatenation of every request body received so far.
        ///
        /// The blind-isolation tests scan this for `WorkerProposal` text, so it is deliberately
        /// the raw wire bytes rather than a parsed view that could hide a smuggled field.
        pub fn raw_request_bodies(&self) -> String {
            self.requests()
                .into_iter()
                .map(|request| request.body)
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    impl Drop for MockSolutionMcp {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn handle(
        State(shared): State<Arc<Shared>>,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let raw = String::from_utf8_lossy(&body).to_string();
        let authorization = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);

        {
            let mut state = shared.state.lock().expect("mock state is not poisoned");
            state.requests.push(RecordedRequest {
                path: uri.path().to_string(),
                authorization,
                body: raw.clone(),
            });
        }

        if let Script::TransportFailure = shared.script {
            return (StatusCode::INTERNAL_SERVER_ERROR, "transport failure").into_response();
        }
        if let Script::TruncatedThenSucceeds { .. } = shared.script {
            let count = shared
                .state
                .lock()
                .expect("mock state is not poisoned")
                .requests
                .len();
            if count == 1 {
                return (StatusCode::OK, "{\"jsonrpc\":\"2.0\",\"result\":{truncated")
                    .into_response();
            }
        }
        if let Script::ProtocolError(detail) = &shared.script {
            return Json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32602, "message": detail },
            }))
            .into_response();
        }

        let request: Value = match serde_json::from_str(&raw) {
            Ok(request) => request,
            Err(error) => {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": error.to_string() },
                }))
                .into_response()
            }
        };
        let tool = request["params"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();

        let response_id = match shared.script {
            Script::ForeignResponseId => json!(999),
            _ => json!(super::JSON_RPC_ID),
        };

        let result = match tool.as_str() {
            panel_protocol::wire::SUBMIT_SOLUTION_TOOL => {
                let task_id = queue_job(&shared);
                json!(SubmitSolutionResult {
                    task_id,
                    status: McpJobStatus::Queued,
                })
            }
            panel_protocol::wire::REFINE_SOLUTION_TOOL => json!(refine_result(&queue_job(&shared))),
            panel_protocol::wire::GET_SOLUTION_STATUS_TOOL => {
                let task_id = request["params"]["arguments"]["task_id"]
                    .as_str()
                    .unwrap_or("task_1")
                    .to_string();
                let polls = {
                    let mut state = shared.state.lock().expect("mock state is not poisoned");
                    let polls = state.polls.entry(task_id.clone()).or_insert(0);
                    *polls += 1;
                    *polls
                };
                status_result(&shared.script, &task_id, polls)
            }
            other => {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "error": { "code": -32602, "message": format!("unknown tool `{other}`") },
                }))
                .into_response()
            }
        };

        if matches!(shared.script, Script::MissingResponseId) {
            return Json(json!({ "jsonrpc": "2.0", "result": result })).into_response();
        }
        Json(json!({ "jsonrpc": "2.0", "id": response_id, "result": result })).into_response()
    }

    /// Number and hand out the next job id.
    fn queue_job(shared: &Arc<Shared>) -> String {
        let mut state = shared.state.lock().expect("mock state is not poisoned");
        state.jobs += 1;
        format!("task_{}", state.jobs)
    }

    fn status_result(script: &Script, task_id: &str, polls: usize) -> Value {
        let running = || GetSolutionStatusResult {
            task_id: task_id.to_string(),
            status: McpJobStatus::Running,
            proposal: None,
            error: None,
        };
        let succeeded = |proposal: &ProposalBody| GetSolutionStatusResult {
            task_id: task_id.to_string(),
            status: McpJobStatus::Succeeded,
            proposal: Some(proposal.clone()),
            error: None,
        };
        let failed = |detail: &str| GetSolutionStatusResult {
            task_id: task_id.to_string(),
            status: McpJobStatus::Failed,
            proposal: None,
            error: Some(detail.to_string()),
        };

        let job_index = task_id
            .trim_start_matches("task_")
            .parse::<usize>()
            .unwrap_or(1);

        let result = match script {
            Script::Succeeds {
                proposal,
                running_polls,
            } => {
                if polls <= *running_polls {
                    running()
                } else {
                    succeeded(proposal)
                }
            }
            Script::FailsThenSucceeds { proposal, failures } => {
                if job_index <= *failures {
                    failed("the reasoning backend is unavailable")
                } else if polls <= 1 {
                    running()
                } else {
                    succeeded(proposal)
                }
            }
            Script::TruncatedThenSucceeds { proposal } => succeeded(proposal),
            Script::JobFails(detail) => failed(detail),
            Script::NeverCompletes
            | Script::TransportFailure
            | Script::ProtocolError(_)
            | Script::ForeignResponseId
            | Script::MissingResponseId => running(),
        };
        json!(result)
    }

    /// The `refine_solution` answer shape, kept beside `SubmitSolutionResult` so a drift in either
    /// struct fails to compile here first.
    fn refine_result(task_id: &str) -> RefineSolutionResult {
        RefineSolutionResult {
            task_id: task_id.to_string(),
            status: McpJobStatus::Queued,
        }
    }
}

// ---------------------------------------------------------------------------
// Shared Stage 2 fixtures
// ---------------------------------------------------------------------------

/// The Stage 2 payloads every test in this crate builds by hand.
///
/// Centralised so the blind-isolation assertions in `mcp_client` and `workflow_engine` scan for
/// the same marker strings: the marker appears **only** inside the Worker's own proposal, so
/// finding it on the `solution-mcp` wire is a proven leak.
#[cfg(test)]
pub(crate) mod fixtures {
    use panel_protocol::domain::*;

    /// A string that exists only in a `WorkerProposal`, never in a brief or in sanitized facts.
    pub const WORKER_PROPOSAL_MARKER: &str =
        "WORKER-ONLY-ANCHOR-MARKER: keep the Worker's shortcut";

    /// A string that exists only in `SanitizedRepoFacts`.
    pub const REPO_FACT_MARKER: &str = "pub fn worker_gateway_entrypoint()";

    /// A string that exists only in the `RequirementBrief`.
    pub const BRIEF_MARKER: &str = "BRIEF-ONLY: deliver the Stage 2 blind proposal pipeline";

    /// The frozen Stage 1 output used across the Stage 2 tests.
    pub fn sample_brief(fast_track: bool) -> RequirementBrief {
        RequirementBrief {
            project_id: "project-panel".to_string(),
            brief_id: "brief-stage2".to_string(),
            title: "Stage 2 dual proposal".to_string(),
            goal: BRIEF_MARKER.to_string(),
            target_modules: vec!["<REPO_ROOT>/crates/panel-hub".to_string()],
            constraints: vec!["no private source leaves the work PC".to_string()],
            fast_track,
            created_at_ms: 1_732_000_000_000,
        }
    }

    /// The project-level baseline a Worker uploads when a repository is bound.
    pub fn sample_baseline_facts(project_id: &str) -> RepoBaselineFacts {
        RepoBaselineFacts {
            project_id: project_id.to_string(),
            head_commit_sha: "b847ef5".to_string(),
            tech_stack: vec!["rust".to_string(), "axum".to_string()],
            module_topology: vec![ModuleTopologyEntry {
                path: "<REPO_ROOT>/crates/panel-hub".to_string(),
                summary: "control plane hub".to_string(),
                depends_on: vec!["<REPO_ROOT>/crates/panel-protocol".to_string()],
            }],
            build_and_test_cmds: vec!["bash scripts/test-all.sh".to_string()],
            health_findings: Vec::new(),
            scanned_at_ms: 1_732_000_000_000,
        }
    }

    /// The requirement-specific facts Stage 2.1 extracted.
    pub fn sample_repo_facts() -> SanitizedRepoFacts {
        SanitizedRepoFacts {
            brief_id: "brief-stage2".to_string(),
            head_commit_sha: "b847ef5".to_string(),
            public_contracts: vec![PublicContractFact {
                path: "<REPO_ROOT>/crates/panel-hub/src/worker_gateway.rs".to_string(),
                item_kind: ContractItemKind::Function,
                signature: REPO_FACT_MARKER.to_string(),
            }],
            constraints_and_debt: vec!["sqlite WAL is the only durable state".to_string()],
        }
    }

    /// A proposal body whose every free-text field carries `marker`.
    pub fn sample_proposal(marker: &str) -> ProposalBody {
        ProposalBody {
            understanding: format!("{marker} / understanding"),
            architecture_changes: vec![format!("{marker} / architecture")],
            interface_and_data_flow: format!("{marker} / data flow"),
            ux_or_interaction_design: format!("{marker} / ux"),
            assumptions: vec![ProposalAssumption {
                statement: format!("{marker} / assumption"),
                provenance: AssumptionProvenance::Inferred,
            }],
            risks_and_mitigations: vec![RiskMitigation {
                risk: format!("{marker} / risk"),
                mitigation: format!("{marker} / mitigation"),
            }],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Medium,
                modules_touched: vec!["<REPO_ROOT>/crates/panel-hub".to_string()],
                estimated_ticket_count: 2,
            },
        }
    }

    /// The Worker's own Stage 2.1 proposal; never allowed near `solution-mcp`.
    pub fn sample_worker_proposal() -> ProposalBody {
        sample_proposal(WORKER_PROPOSAL_MARKER)
    }

    /// The blind external proposal `solution-mcp` would generate.
    pub fn sample_mcp_proposal() -> ProposalBody {
        sample_proposal("MCP-PROPOSAL: introduce a workflow engine seam")
    }

    /// A diamond ticket graph (`T1 -> (T2, T3) -> T4`) that passes `TicketDAGDraft::validate`.
    pub fn sample_dag() -> TicketDAGDraft {
        let ticket = |id: &str, deps: &[&str], owned: &str| TicketDraftItem {
            ticket_id: id.to_string(),
            title: format!("{id} title"),
            objective: format!("{id} objective"),
            depends_on: deps.iter().map(|dep| dep.to_string()).collect(),
            owned_paths: vec![owned.to_string()],
            shared_readonly_paths: vec!["GLOSSARY.md".to_string()],
            verify_cmds: vec![format!("cargo test -p panel-hub {id}")],
            acceptance_criteria: vec![format!("{id} criterion")],
        };

        TicketDAGDraft {
            brief_id: "brief-stage2".to_string(),
            tickets: vec![
                ticket("T1", &[], "crates/panel-hub/src/workflow_engine.rs"),
                ticket("T2", &["T1"], "crates/panel-hub/src/mcp_client.rs"),
                ticket("T3", &["T1"], "crates/panel-hub/src/db.rs"),
                ticket("T4", &["T2", "T3"], "crates/panel-hub/src/lib.rs"),
            ],
        }
    }

    /// A `ComparisonReport` that passes `ComparisonReport::validate()`.
    pub fn sample_report(fast_track: bool, proposal_round: u32) -> ComparisonReport {
        ComparisonReport {
            degraded_single_proposal: false,
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: "project-panel".to_string(),
            brief_id: "brief-stage2".to_string(),
            proposal_round,
            parent_round: if proposal_round > 1 {
                Some(proposal_round - 1)
            } else {
                None
            },
            head_commit_sha: "b847ef5".to_string(),
            fast_track,
            worker_proposal: sample_worker_proposal(),
            mcp_proposal: if fast_track {
                None
            } else {
                Some(sample_mcp_proposal())
            },
            reality_checks: vec![RealityCheckItem {
                assumption: "a workflow engine seam exists".to_string(),
                verdict: RealityVerdict::Verified,
                code_reference: "<REPO_ROOT>/crates/panel-hub/src/lib.rs:1".to_string(),
                note: String::new(),
            }],
            mcp_steelman_strengths: vec![
                "separates Stage 2 side effects from transport".to_string()
            ],
            adopted_from_mcp: vec![AdoptedIdea {
                idea: "own the transitions in one module".to_string(),
                rationale: "the gateway already owns idempotency".to_string(),
            }],
            rejected_from_mcp: vec![RejectedIdea {
                idea: "move the outbox into the engine".to_string(),
                code_reference: "<REPO_ROOT>/crates/panel-hub/src/worker_gateway.rs:1".to_string(),
                reason: "the gateway owns wake channels and the outbox".to_string(),
            }],
            synthesized_proposal: sample_proposal("SYNTHESIZED"),
            execution_plan: sample_dag(),
            open_questions: vec![OpenQuestion {
                question_id: "q1".to_string(),
                question: "Should Stage 3 ticket dispatch live in the same module?".to_string(),
                options: vec!["yes".to_string(), "no".to_string()],
                mandatory: true,
                answer: None,
                recommended: None,
                allow_custom_answer: false,
            }],
            domain_doc_draft: None,
        }
    }
}

#[cfg(test)]
mod tests {
    //! Wire-level tests: every assertion below reads what the client actually put on a socket.
    //!
    //! `mcp_client` has no database and no state machine, so these tests stop at the HTTP
    //! boundary; the workflow-level consequences are covered in `workflow_engine::tests`.

    use super::fixtures::*;
    use super::mock::{MockSolutionMcp, Script};
    use super::*;

    fn client(server: &MockSolutionMcp) -> BlindMcpClient {
        BlindMcpClient::new(server.endpoint(), "mcp_live_test_token")
            .with_policy(McpCallPolicy::with_short_budgets())
    }

    #[tokio::test]
    async fn a_submission_posts_the_brief_and_the_facts_to_the_mcp_endpoint() {
        let server = MockSolutionMcp::start(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let client = client(&server);

        let ticket = client
            .submit_blind_solution(&sample_brief(false), &sample_repo_facts())
            .await
            .expect("the double queues the job");

        assert_eq!(ticket, McpJobTicket::new("task_1"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "one POST for one submission");
        assert_eq!(requests[0].path, "/mcp");
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer mcp_live_test_token"),
            "the Domain C Bearer token authenticates the call"
        );

        let body: Value = serde_json::from_str(&requests[0].body).expect("the body is JSON");
        assert_eq!(body["method"], "tools/call");
        assert_eq!(body["params"]["name"], "submit_solution");
        assert_eq!(body["params"]["arguments"]["brief"]["goal"], BRIEF_MARKER);
        assert_eq!(
            body["params"]["arguments"]["repo_facts"]["public_contracts"][0]["signature"],
            REPO_FACT_MARKER
        );
    }

    #[tokio::test]
    async fn the_outbound_request_carries_zero_bytes_of_the_worker_proposal() {
        let server = MockSolutionMcp::start(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 0,
        })
        .await;
        let client = client(&server);

        // The Worker proposal is built here and *cannot* be handed to the client: there is no
        // parameter for it. The test still builds it, so the marker it would leak is a value in
        // scope while the call is made.
        let worker_proposal = sample_worker_proposal();
        assert!(worker_proposal
            .understanding
            .contains(WORKER_PROPOSAL_MARKER));

        client
            .submit_blind_solution(&sample_brief(false), &sample_repo_facts())
            .await
            .expect("the double queues the job");
        client
            .await_blind_solution(&McpJobTicket::new("task_1"))
            .await
            .expect("the double completes the job");

        let wire = server.raw_request_bodies();
        assert!(
            wire.contains(BRIEF_MARKER),
            "the brief must be on the wire: {wire}"
        );
        assert!(
            wire.contains(REPO_FACT_MARKER),
            "the sanitized facts must be on the wire: {wire}"
        );
        assert!(
            !wire.contains(WORKER_PROPOSAL_MARKER),
            "not one byte of the WorkerProposal may reach solution-mcp: {wire}"
        );
        assert!(
            !wire.contains("worker_proposal") && !wire.contains("WorkerProposal"),
            "no field of the WorkerProposal may reach solution-mcp: {wire}"
        );

        // The schema-boundary guard is the second line of defence: an extra key is rejected.
        let smuggled = json!({
            "brief": sample_brief(false),
            "repo_facts": sample_repo_facts(),
            "worker_proposal": worker_proposal,
        });
        assert!(
            serde_json::from_value::<SubmitSolutionArgs>(smuggled).is_err(),
            "SubmitSolutionArgs must refuse a smuggled worker_proposal key"
        );
    }

    #[tokio::test]
    async fn a_refinement_round_posts_only_the_previous_task_id_and_the_feedback() {
        let server = MockSolutionMcp::start(Script::Succeeds {
            proposal: Box::new(sample_mcp_proposal()),
            running_polls: 1,
        })
        .await;
        let client = client(&server);

        let ticket = client
            .refine_blind_solution(
                &McpJobTicket::new("task_7"),
                "keep the gateway seam",
                &["<REPO_ROOT>/crates/panel-hub/src/db.rs is the only SQL".to_string()],
            )
            .await
            .expect("the double queues the refinement");

        assert_eq!(
            ticket.task_id, "task_1",
            "the double numbers its jobs per queue"
        );
        let wire = server.raw_request_bodies();
        assert!(wire.contains("refine_solution"), "{wire}");
        assert!(wire.contains("task_7"), "the previous job is named: {wire}");
        assert!(wire.contains("keep the gateway seam"), "{wire}");
        assert!(
            !wire.contains(WORKER_PROPOSAL_MARKER),
            "a refinement is blind too: {wire}"
        );
    }

    #[tokio::test]
    async fn awaiting_a_solution_polls_until_the_job_succeeds() {
        let proposal = sample_mcp_proposal();
        let server = MockSolutionMcp::start(Script::Succeeds {
            proposal: Box::new(proposal.clone()),
            running_polls: 3,
        })
        .await;
        let client = client(&server);

        let received = client
            .await_blind_solution(&McpJobTicket::new("task_1"))
            .await
            .expect("the job succeeds");

        assert_eq!(received, proposal, "the McpProposal is returned verbatim");
        assert_eq!(
            server.requests().len(),
            4,
            "three `running` polls then one `succeeded`"
        );
    }

    #[tokio::test]
    async fn a_failed_job_surfaces_its_diagnostic_instead_of_a_proposal() {
        let server = MockSolutionMcp::start(Script::JobFails("backend exploded".to_string())).await;
        let client = client(&server);

        let error = client
            .await_blind_solution(&McpJobTicket::new("task_1"))
            .await
            .expect_err("a failed job yields no proposal");

        match error {
            HubError::McpJobFailed { task_id, error } => {
                assert_eq!(task_id, "task_1");
                assert!(error.contains("backend exploded"), "{error}");
            }
            other => panic!("expected McpJobFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_job_that_never_finishes_hits_the_solution_budget() {
        let server = MockSolutionMcp::start(Script::NeverCompletes).await;
        let client = client(&server);
        assert_eq!(
            client.policy().solution_budget,
            Duration::from_millis(500),
            "the test policy's budget is what the timeout assertion pins"
        );

        let error = client
            .await_blind_solution(&McpJobTicket::new("task_1"))
            .await
            .expect_err("a job that never finishes must time out");

        match error {
            HubError::McpTimeout { task_id, budget_ms } => {
                assert_eq!(task_id, "task_1");
                assert_eq!(budget_ms, 500);
            }
            other => panic!("expected McpTimeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_transport_failure_is_retried_before_it_becomes_an_error() {
        let server = MockSolutionMcp::start(Script::TransportFailure).await;
        let client = client(&server);

        let error = client
            .submit_blind_solution(&sample_brief(false), &sample_repo_facts())
            .await
            .expect_err("every attempt fails");

        match error {
            HubError::McpTransport { attempts, detail } => {
                assert_eq!(attempts, 2, "the test policy allows two attempts");
                assert!(detail.contains("500"), "{detail}");
            }
            other => panic!("expected McpTransport, got {other:?}"),
        }
        assert_eq!(
            server.requests().len(),
            2,
            "the retry budget bounds how often the Hub dials out"
        );
    }

    #[test]
    fn the_client_debug_output_redacts_the_bearer_token() {
        let client = BlindMcpClient::new("https://mcp.example/mcp", "mcp_live_secret_token");

        let rendered = format!("{client:?}");

        assert!(
            !rendered.contains("mcp_live_secret_token"),
            "the Domain C credential may never reach a log: {rendered}"
        );
        assert!(
            rendered.contains("<redacted>") && rendered.contains("mcp.example"),
            "the endpoint stays legible while the credential does not: {rendered}"
        );
    }

    #[tokio::test]
    async fn a_result_carrying_another_requests_id_is_refused() {
        let server = MockSolutionMcp::start(Script::ForeignResponseId).await;
        let client = client(&server);

        let error = client
            .submit_blind_solution(&sample_brief(false), &sample_repo_facts())
            .await
            .expect_err("the answer belongs to a different request");

        match error {
            HubError::McpRefused { detail } => {
                assert!(detail.contains("999"), "the foreign id is named: {detail}");
            }
            other => panic!("expected McpRefused, got {other:?}"),
        }
        assert_eq!(
            server.requests().len(),
            1,
            "a mismatched answer is definitive, not a retryable transport fault"
        );
    }

    #[tokio::test]
    async fn a_json_rpc_refusal_is_not_retried() {
        let server =
            MockSolutionMcp::start(Script::ProtocolError("missing brief".to_string())).await;
        let client = client(&server);

        let error = client
            .submit_blind_solution(&sample_brief(false), &sample_repo_facts())
            .await
            .expect_err("the server refused the call");

        match error {
            HubError::McpRefused { detail } => {
                assert!(detail.contains("missing brief"), "{detail}")
            }
            other => panic!("expected McpRefused, got {other:?}"),
        }
        assert_eq!(
            server.requests().len(),
            1,
            "a refusal is definitive: retrying cannot fix a rejected argument"
        );
    }

    #[tokio::test]
    async fn a_result_missing_json_rpc_id_is_refused_without_retrying() {
        let server = MockSolutionMcp::start(Script::MissingResponseId).await;
        let client = client(&server);

        let error = client
            .submit_blind_solution(&sample_brief(false), &sample_repo_facts())
            .await
            .expect_err("a JSON-RPC response without an id must be refused");

        match error {
            HubError::McpRefused { detail } => {
                assert!(detail.contains("missing id"), "{detail}");
            }
            other => panic!("expected McpRefused, got {other:?}"),
        }
        assert_eq!(
            server.requests().len(),
            1,
            "missing id is a protocol refusal, not a retryable transport fault"
        );
    }

    #[tokio::test]
    async fn a_truncated_non_json_response_is_retried_and_recovers() {
        let server = MockSolutionMcp::start(Script::TruncatedThenSucceeds {
            proposal: Box::new(sample_mcp_proposal()),
        })
        .await;
        let client = client(&server);

        let ticket = client
            .submit_blind_solution(&sample_brief(false), &sample_repo_facts())
            .await
            .expect("retry recovers after a truncated response");

        assert_eq!(ticket, McpJobTicket::new("task_1"));
        assert_eq!(
            server.requests().len(),
            2,
            "first truncated 200 body was retried and succeeded on the second attempt"
        );
    }

    #[tokio::test]
    async fn polling_backs_off_exponentially_up_to_cap() {
        let default_policy = McpCallPolicy::default();
        assert_eq!(default_policy.poll_interval, Duration::from_millis(250));
        assert_eq!(default_policy.poll_max_interval, Duration::from_secs(2));

        let server = MockSolutionMcp::start(Script::NeverCompletes).await;
        let client = BlindMcpClient::new(server.endpoint(), "mcp_live_test_token").with_policy(
            McpCallPolicy {
                request_timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                poll_max_interval: Duration::from_millis(80),
                solution_budget: Duration::from_millis(200),
                max_attempts: 1,
                retry_backoff: Duration::from_millis(5),
            },
        );

        let error = client
            .await_blind_solution(&McpJobTicket::new("task_1"))
            .await
            .expect_err("never completes");
        assert!(matches!(error, HubError::McpTimeout { .. }));
        // Without backoff, 200ms / 10ms would issue ~20 polls; with 10->20->40->80->80ms backoff,
        // it issues far fewer polls (around 5-7).
        let polls = server.requests().len();
        assert!(
            (3..=10).contains(&polls),
            "exponential backoff should bound poll count between 3 and 10, got {polls}"
        );
    }
}
