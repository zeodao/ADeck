//! The `POST /mcp` JSON-RPC surface: Domain C auth, quota, and the three solution tools.
//!
//! Every other module plugs in here: [`crate::token_auth`] decides whether the caller may talk at
//! all and hands out a concurrency slot, [`crate::job_manager`] owns the asynchronous job, and the
//! strict `deny_unknown_fields` argument structs from `panel-protocol` reject anything that tries
//! to smuggle a `WorkerProposal` across the blind-proposal boundary.
//!
//! Responses follow JSON-RPC 2.0 over HTTP: transport-level refusals (bad or revoked credential,
//! quota exhausted) are HTTP status codes, while protocol-level failures are `error` objects with
//! the standard codes (`-32600`, `-32601`, `-32602`).

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, RETRY_AFTER, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use panel_protocol::{
    GetSolutionStatusArgs, McpToolSchemas, RefineSolutionArgs, SubmitSolutionArgs,
    GET_SOLUTION_STATUS_TOOL, REFINE_SOLUTION_TOOL, SUBMIT_SOLUTION_TOOL,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::job_manager::JobManager;
use crate::token_auth::{AuthGrant, QuotaExceeded, TokenRegistry};

/// JSON-RPC: the request body was not parsable.
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC: the request envelope is not a valid JSON-RPC 2.0 request.
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC: the method does not exist.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC: the method exists but its parameters are invalid.
pub const INVALID_PARAMS: i64 = -32602;

/// The `solution-mcp` HTTP server: Domain C credentials in front of an asynchronous job manager.
#[derive(Clone)]
pub struct McpServer {
    tokens: Arc<TokenRegistry>,
    jobs: Arc<JobManager>,
}

impl McpServer {
    /// Wires the token registry and the job manager into one server.
    pub fn new(tokens: Arc<TokenRegistry>, jobs: Arc<JobManager>) -> Self {
        Self { tokens, jobs }
    }

    /// The Axum router exposing `POST /mcp`.
    pub fn router(self) -> Router {
        Router::new()
            .route("/mcp", post(handle_mcp))
            .with_state(self)
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

async fn handle_mcp(State(server): State<McpServer>, headers: HeaderMap, body: Bytes) -> Response {
    let authorization = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let grant = match server.tokens.authenticate(authorization) {
        Ok(grant) => grant,
        Err(error) => {
            // ADR-0004's compensating observability: an authentication failure is one `stderr`
            // line, because this service owns no audit store to write it to.
            eprintln!("{}", crate::diagnostics::auth_rejection(&error, None));
            return (
                StatusCode::UNAUTHORIZED,
                [(WWW_AUTHENTICATE, "Bearer")],
                Json(json!({
                    "error": "unauthorized",
                    "detail": error.to_string(),
                })),
            )
                .into_response();
        }
    };

    let request: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return error_response(
                &Value::Null,
                PARSE_ERROR,
                format!("request body is not valid JSON: {error}"),
            )
        }
    };
    let id = request.id.clone();

    if request.jsonrpc.as_deref() != Some("2.0") {
        return error_response(&id, INVALID_REQUEST, "jsonrpc must be \"2.0\"");
    }

    match request.method.as_str() {
        "tools/list" => result_response(&id, tools_list()),
        "tools/call" => {
            let Some(params) = request.params else {
                return error_response(&id, INVALID_PARAMS, "tools/call requires params");
            };
            call_tool(&server, &grant, &id, params)
        }
        other => error_response(&id, METHOD_NOT_FOUND, format!("unknown method `{other}`")),
    }
}

/// Dispatches one `tools/call`, validating arguments before any quota or backend work.
fn call_tool(server: &McpServer, grant: &AuthGrant, id: &Value, params: Value) -> Response {
    let params: ToolCallParams = match serde_json::from_value(params) {
        Ok(params) => params,
        Err(error) => {
            return error_response(
                id,
                INVALID_PARAMS,
                format!("invalid tools/call params: {error}"),
            )
        }
    };
    let arguments = params.arguments.unwrap_or_else(|| json!({}));

    match params.name.as_str() {
        SUBMIT_SOLUTION_TOOL => {
            let args: SubmitSolutionArgs = match serde_json::from_value(arguments) {
                Ok(args) => args,
                Err(error) => {
                    return error_response(
                        id,
                        INVALID_PARAMS,
                        format!("{SUBMIT_SOLUTION_TOOL} arguments rejected: {error}"),
                    )
                }
            };
            let permit = match grant.try_acquire() {
                Ok(permit) => permit,
                Err(exceeded) => return over_quota(&exceeded),
            };
            let result = server.jobs.submit(args.brief, args.repo_facts, permit);
            result_response(id, json!(result))
        }
        GET_SOLUTION_STATUS_TOOL => {
            let args: GetSolutionStatusArgs = match serde_json::from_value(arguments) {
                Ok(args) => args,
                Err(error) => {
                    return error_response(
                        id,
                        INVALID_PARAMS,
                        format!("{GET_SOLUTION_STATUS_TOOL} arguments rejected: {error}"),
                    )
                }
            };
            match server.jobs.status(&args.task_id) {
                Ok(status) => result_response(id, json!(status)),
                Err(error) => error_response(id, INVALID_PARAMS, error.to_string()),
            }
        }
        REFINE_SOLUTION_TOOL => {
            let args: RefineSolutionArgs = match serde_json::from_value(arguments) {
                Ok(args) => args,
                Err(error) => {
                    return error_response(
                        id,
                        INVALID_PARAMS,
                        format!("{REFINE_SOLUTION_TOOL} arguments rejected: {error}"),
                    )
                }
            };
            let permit = match grant.try_acquire() {
                Ok(permit) => permit,
                Err(exceeded) => return over_quota(&exceeded),
            };
            match server.jobs.refine(
                &args.previous_task_id,
                args.human_feedback,
                args.conflict_constraints,
                permit,
            ) {
                Ok(result) => result_response(id, json!(result)),
                Err(error) => error_response(id, INVALID_PARAMS, error.to_string()),
            }
        }
        other => error_response(id, INVALID_PARAMS, format!("unknown tool `{other}`")),
    }
}

/// The three tool descriptors, with schemas derived from `panel-protocol` so they cannot drift.
fn tools_list() -> Value {
    let schemas = McpToolSchemas::current();
    json!({
        "tools": [
            {
                "name": SUBMIT_SOLUTION_TOOL,
                "description": "Queue a blind McpProposal generation from a RequirementBrief and SanitizedRepoFacts. Returns a task_id immediately.",
                "inputSchema": schemas.submit_solution_args,
            },
            {
                "name": GET_SOLUTION_STATUS_TOOL,
                "description": "Report the live state of a solution job: queued, running, succeeded with the ProposalBody, or failed with a diagnostic.",
                "inputSchema": schemas.get_solution_status_args,
            },
            {
                "name": REFINE_SOLUTION_TOOL,
                "description": "Queue a new round that reuses a previous job's brief, facts, and proposal, steered by human feedback and conflict constraints.",
                "inputSchema": schemas.refine_solution_args,
            },
        ]
    })
}

fn result_response(id: &Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn error_response(id: &Value, code: i64, message: impl Into<String>) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    }))
    .into_response()
}

/// The token is authenticated but already at its `max_concurrent_jobs`.
fn over_quota(exceeded: &QuotaExceeded) -> Response {
    // A quota rejection is the second class of line ADR-0004 promises: it names the saturated token
    // so an operator can tell abuse from a client that under-sized its budget.
    eprintln!("{}", crate::diagnostics::quota_rejection(exceeded));
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(RETRY_AFTER, "1")],
        Json(json!({
            "error": "too_many_requests",
            "token_id": exceeded.token_id,
            "max_concurrent_jobs": exceeded.max_concurrent_jobs,
            "detail": exceeded.to_string(),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::{sample_brief, sample_proposal, sample_repo_facts, MockBackend};
    use crate::token_auth::{McpTokenConfig, TokenRegistry};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use panel_protocol::McpJobStatus;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt;

    /// A Domain C credential.
    const MCP_TOKEN: &str = "mcp_live_0f3a9c27b1";

    /// The same credential in its wire form.
    const MCP_AUTHORIZATION: &str = "Bearer mcp_live_0f3a9c27b1";

    /// A `panel-hub` Worker `Node Token`: a Domain B credential, useless here.
    const WORKER_NODE_TOKEN: &str = "node_wsl_01_4d8e1c6b92";

    fn registry(max_concurrent_jobs: usize) -> TokenRegistry {
        let mut registry = TokenRegistry::new();
        registry.register(McpTokenConfig::from_plaintext(
            "hub-client-a",
            MCP_TOKEN,
            max_concurrent_jobs,
        ));
        registry
    }

    fn server_with(backend: Arc<MockBackend>, max_concurrent_jobs: usize) -> McpServer {
        McpServer::new(
            Arc::new(registry(max_concurrent_jobs)),
            Arc::new(JobManager::new(backend, Duration::from_secs(5))),
        )
    }

    fn server() -> McpServer {
        server_with(MockBackend::proposal(sample_proposal()), 4)
    }

    fn bearer() -> Option<&'static str> {
        Some(MCP_AUTHORIZATION)
    }

    async fn post(
        server: &McpServer,
        authorization: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json");
        if let Some(credential) = authorization {
            request = request.header("authorization", credential);
        }
        let request = request
            .body(Body::from(body.to_string()))
            .expect("the test request is well formed");

        let response = server
            .clone()
            .router()
            .oneshot(request)
            .await
            .expect("the router always answers");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("the body is readable")
            .to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("every body is JSON")
        };
        (status, json)
    }

    fn tools_call(name: &str, arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        })
    }

    fn submit_arguments() -> Value {
        json!({ "brief": sample_brief(), "repo_facts": sample_repo_facts() })
    }

    fn status_call(task_id: &str) -> Value {
        tools_call(GET_SOLUTION_STATUS_TOOL, json!({ "task_id": task_id }))
    }

    /// Polls `get_solution_status` over HTTP until the job reaches `want`.
    async fn wait_for_status(server: &McpServer, task_id: &str, want: McpJobStatus) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (status, body) = post(server, bearer(), status_call(task_id)).await;
                assert_eq!(status, StatusCode::OK);
                if body["result"]["status"] == json!(want) {
                    return body;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the job reaches the expected state well before the test deadline")
    }

    #[tokio::test]
    async fn post_mcp_without_authorization_is_unauthorized() {
        let (status, body) = post(&server(), None, tools_list_call()).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], json!("unauthorized"));
    }

    #[tokio::test]
    async fn post_mcp_with_a_revoked_token_is_unauthorized() {
        let tokens = Arc::new(registry(4));
        tokens.revoke("hub-client-a");
        let server = McpServer::new(
            tokens,
            Arc::new(JobManager::new(
                MockBackend::proposal(sample_proposal()),
                Duration::from_secs(5),
            )),
        );

        let (status, body) = post(&server, bearer(), tools_list_call()).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], json!("unauthorized"));
        assert!(
            body["detail"]
                .as_str()
                .expect("a detail string is returned")
                .contains("revoked"),
            "the refusal names the revocation: {body}"
        );
    }

    #[tokio::test]
    async fn post_mcp_with_a_worker_node_token_is_unauthorized() {
        let credential = format!("Bearer {WORKER_NODE_TOKEN}");
        let (status, body) = post(&server(), Some(&credential), tools_list_call()).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], json!("unauthorized"));
    }

    #[tokio::test]
    async fn tools_list_advertises_the_three_solution_tools() {
        let (status, body) = post(&server(), bearer(), tools_list_call()).await;

        assert_eq!(status, StatusCode::OK);
        let tools = body["result"]["tools"]
            .as_array()
            .expect("tools/list returns an array of tools");
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("every tool has a name"))
            .collect();
        assert_eq!(
            names,
            vec![
                SUBMIT_SOLUTION_TOOL,
                GET_SOLUTION_STATUS_TOOL,
                REFINE_SOLUTION_TOOL
            ]
        );
        assert!(
            tools[0]["inputSchema"].is_object(),
            "each tool advertises its JSON Schema"
        );
    }

    #[tokio::test]
    async fn submit_solution_rejects_a_smuggled_worker_proposal_with_invalid_params() {
        let backend = MockBackend::proposal(sample_proposal());
        let server = server_with(Arc::clone(&backend), 4);
        let smuggled = json!({
            "brief": sample_brief(),
            "repo_facts": sample_repo_facts(),
            "worker_proposal": sample_proposal(),
        });

        let (status, body) = post(
            &server,
            bearer(),
            tools_call(SUBMIT_SOLUTION_TOOL, smuggled),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "protocol errors ride on HTTP 200");
        assert_eq!(body["error"]["code"], json!(INVALID_PARAMS));
        assert!(
            body["error"]["message"]
                .as_str()
                .expect("a message string")
                .contains("worker_proposal"),
            "the refusal names the offending field: {body}"
        );
        assert_eq!(
            backend.calls(),
            0,
            "the payload is rejected before any backend inference happens"
        );
    }

    #[tokio::test]
    async fn submit_solution_returns_queued_and_the_job_runs_in_the_background() {
        let (backend, gate) = MockBackend::gated(sample_proposal());
        let server = server_with(backend, 4);

        let (status, body) = post(
            &server,
            bearer(),
            tools_call(SUBMIT_SOLUTION_TOOL, submit_arguments()),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["status"], json!("queued"));
        let task_id = body["result"]["task_id"]
            .as_str()
            .expect("a task id comes back")
            .to_string();

        gate.started.notified().await;
        let running = wait_for_status(&server, &task_id, McpJobStatus::Running).await;
        assert_eq!(running["result"]["proposal"], Value::Null);

        gate.release.notify_one();
        let succeeded = wait_for_status(&server, &task_id, McpJobStatus::Succeeded).await;
        assert_eq!(
            succeeded["result"]["proposal"],
            json!(sample_proposal()),
            "the validated ProposalBody is returned once the job succeeds"
        );
        assert_eq!(succeeded["result"]["error"], Value::Null);
    }

    #[tokio::test]
    async fn get_solution_status_reports_a_failed_job_with_its_error() {
        let server = server_with(MockBackend::failing("antigravity sdk exploded"), 4);

        let (_, queued) = post(
            &server,
            bearer(),
            tools_call(SUBMIT_SOLUTION_TOOL, submit_arguments()),
        )
        .await;
        let task_id = queued["result"]["task_id"]
            .as_str()
            .expect("a task id comes back")
            .to_string();

        let failed = wait_for_status(&server, &task_id, McpJobStatus::Failed).await;
        assert_eq!(
            failed["result"]["error"],
            json!("antigravity sdk exploded"),
            "the structured diagnostic reaches the client"
        );
        assert_eq!(failed["result"]["proposal"], Value::Null);
    }

    #[tokio::test]
    async fn submit_solution_over_quota_returns_too_many_requests() {
        let (backend, gate) = MockBackend::gated(sample_proposal());
        let server = server_with(backend, 1);

        let (status, queued) = post(
            &server,
            bearer(),
            tools_call(SUBMIT_SOLUTION_TOOL, submit_arguments()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let task_id = queued["result"]["task_id"]
            .as_str()
            .expect("a task id comes back")
            .to_string();
        gate.started.notified().await;

        let (status, body) = post(
            &server,
            bearer(),
            tools_call(SUBMIT_SOLUTION_TOOL, submit_arguments()),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], json!("too_many_requests"));
        assert_eq!(body["max_concurrent_jobs"], json!(1));
        assert_eq!(body["token_id"], json!("hub-client-a"));

        let (status, _) = post(
            &server,
            bearer(),
            tools_call(
                REFINE_SOLUTION_TOOL,
                json!({
                    "previous_task_id": task_id,
                    "human_feedback": "tighten it",
                    "conflict_constraints": [],
                }),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "refine_solution is quota-limited too"
        );

        gate.release.notify_one();
        wait_for_status(&server, &task_id, McpJobStatus::Succeeded).await;

        let (status, body) = post(
            &server,
            bearer(),
            tools_call(SUBMIT_SOLUTION_TOOL, submit_arguments()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the completed job hands its slot back to the token"
        );
        assert_eq!(body["result"]["status"], json!("queued"));
    }

    #[tokio::test]
    async fn refine_solution_enqueues_a_new_round_over_http() {
        let backend = MockBackend::proposal(sample_proposal());
        let server = server_with(Arc::clone(&backend), 4);

        let (_, queued) = post(
            &server,
            bearer(),
            tools_call(SUBMIT_SOLUTION_TOOL, submit_arguments()),
        )
        .await;
        let first_task_id = queued["result"]["task_id"]
            .as_str()
            .expect("a task id comes back")
            .to_string();
        wait_for_status(&server, &first_task_id, McpJobStatus::Succeeded).await;

        let (status, refined) = post(
            &server,
            bearer(),
            tools_call(
                REFINE_SOLUTION_TOOL,
                json!({
                    "previous_task_id": first_task_id,
                    "human_feedback": "keep the SQLite WAL",
                    "conflict_constraints": ["<REPO_ROOT>/crates/panel-hub/src/db.rs:12"],
                }),
            ),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(refined["result"]["status"], json!("queued"));
        let refined_task_id = refined["result"]["task_id"]
            .as_str()
            .expect("the refinement gets its own task id");
        assert_ne!(refined_task_id, first_task_id);
        wait_for_status(&server, refined_task_id, McpJobStatus::Succeeded).await;

        let inputs = backend.inputs();
        let context = inputs[1]
            .refinement_context
            .as_ref()
            .expect("round 2 carries the refinement context");
        assert_eq!(context.previous_proposal, sample_proposal());
        assert_eq!(context.human_feedback, "keep the SQLite WAL");
        assert_eq!(
            context.conflict_constraints,
            vec!["<REPO_ROOT>/crates/panel-hub/src/db.rs:12".to_string()]
        );
    }

    #[tokio::test]
    async fn refine_solution_with_an_unknown_previous_task_is_invalid_params() {
        let (status, body) = post(
            &server(),
            bearer(),
            tools_call(
                REFINE_SOLUTION_TOOL,
                json!({
                    "previous_task_id": "task-that-never-existed",
                    "human_feedback": "tighten it",
                    "conflict_constraints": [],
                }),
            ),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["error"]["code"], json!(INVALID_PARAMS));
        assert!(body["error"]["message"]
            .as_str()
            .expect("a message string")
            .contains("task-that-never-existed"));
    }

    #[tokio::test]
    async fn get_solution_status_of_an_unknown_task_is_invalid_params() {
        let (status, body) =
            post(&server(), bearer(), status_call("task-that-never-existed")).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["error"]["code"], json!(INVALID_PARAMS));
    }

    #[tokio::test]
    async fn an_unknown_method_is_method_not_found() {
        let (status, body) = post(
            &server(),
            bearer(),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/unknown" }),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["error"]["code"], json!(METHOD_NOT_FOUND));
    }

    #[tokio::test]
    async fn an_unknown_tool_is_invalid_params() {
        let (status, body) = post(
            &server(),
            bearer(),
            tools_call("delete_everything", json!({})),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["error"]["code"], json!(INVALID_PARAMS));
        assert!(body["error"]["message"]
            .as_str()
            .expect("a message string")
            .contains("delete_everything"));
    }

    #[tokio::test]
    async fn a_body_that_is_not_json_is_a_parse_error() {
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("authorization", MCP_AUTHORIZATION)
            .body(Body::from("{not json"))
            .expect("well formed request");

        let response = server()
            .router()
            .oneshot(request)
            .await
            .expect("the router always answers");
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("the body is readable")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("the error body is JSON");

        assert_eq!(body["error"]["code"], json!(PARSE_ERROR));
    }

    /// The `tools/list` request used by the auth tests.
    fn tools_list_call() -> Value {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })
    }
}
