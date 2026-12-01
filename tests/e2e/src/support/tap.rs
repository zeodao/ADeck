//! Wire taps: what actually crossed each trust boundary.
//!
//! Two boundaries matter to the redlines this suite verifies, and both are observed from the
//! receiving side rather than from the sender's own bookkeeping:
//!
//! * every request the Worker makes to the Hub (`/api/v1/worker/*`), so "no secret, private IP, raw
//!   absolute path or >15-line implementation body ever reached the Hub" is a statement about bytes
//!   on the wire;
//! * every request the Hub makes to `solution-mcp`, so "zero `WorkerProposal` bytes" is a statement
//!   about the external call.
//!
//! The tap also buffers the Hub's *answers* to the two directive-carrying Worker routes (the long
//! poll and the reconcile), because "this directive was handed out three times and executed once" is
//! a statement about what the Hub delivered, which the receiving side's own bookkeeping cannot make.
//! Only those two paths are buffered: every other answer is left untouched, so a streamed SSE frame
//! can never be collected here.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http_body_util::BodyExt;

/// One request a tap saw.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// HTTP method.
    pub method: String,
    /// Request path, without the query string.
    pub path: String,
    /// The request body, as text (empty when the request carried none).
    pub body: String,
}

/// One response a tap buffered: the Hub's answer to a directive-carrying Worker route.
#[derive(Debug, Clone)]
pub struct RecordedResponse {
    /// The path that was answered, without the query string.
    pub path: String,
    /// The answer body, as text (empty for a `204 No Content` poll).
    pub body: String,
}

/// A thread-safe recorder shared by the middleware and the test.
#[derive(Clone, Default)]
pub struct Tap {
    records: Arc<Mutex<Vec<RecordedRequest>>>,
    responses: Arc<Mutex<Vec<RecordedResponse>>>,
}

impl Tap {
    /// A fresh, empty tap.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every request this tap has seen, oldest first.
    pub fn records(&self) -> Vec<RecordedRequest> {
        self.records
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// The bodies of every request whose path starts with `prefix`.
    pub fn bodies_for(&self, prefix: &str) -> Vec<String> {
        self.records()
            .into_iter()
            .filter(|record| record.path.starts_with(prefix))
            .map(|record| record.body)
            .collect()
    }

    /// Every buffered response whose path starts with `prefix`, oldest first.
    pub fn responses_for(&self, prefix: &str) -> Vec<RecordedResponse> {
        self.responses
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .filter(|response| response.path.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// How many requests carried `needle` anywhere in their body.
    pub fn occurrences(&self, needle: &str) -> usize {
        self.records()
            .iter()
            .map(|record| record.body.matches(needle).count())
            .sum()
    }

    /// How many requests were recorded at all.
    pub fn len(&self) -> usize {
        self.records().len()
    }

    /// Whether any request was recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn push(&self, record: RecordedRequest) {
        self.records
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(record);
    }

    fn push_response(&self, response: RecordedResponse) {
        self.responses
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(response);
    }
}

/// Whether this path's answer is buffered: the two routes that carry directives to the Worker.
///
/// Deliberately a whitelist. The console's `/api/v1/events` answer is an open SSE stream, so a tap
/// that collected answers generally would block on it forever.
fn captures_response(path: &str) -> bool {
    path == "/api/v1/worker/poll" || path == "/api/v1/worker/reconcile"
}

/// Buffer a request body, record it, and hand the request on unchanged.
///
/// Buffering is what makes the record the *actual* bytes: a tap that only saw headers could not
/// answer the redline question at all, and one that re-read the body after the handler would race
/// with the handler.
pub async fn tap_requests(State(tap): State<Tap>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let bytes: Bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => Bytes::new(),
    };
    let path = parts.uri.path().to_string();
    tap.push(RecordedRequest {
        method: parts.method.as_str().to_string(),
        path: path.clone(),
        body: String::from_utf8_lossy(&bytes).into_owned(),
    });
    let response = next
        .run(Request::from_parts(parts, axum::body::Body::from(bytes)))
        .await;
    if !captures_response(&path) {
        return response;
    }
    // Buffered the same way the request body is: the record is the actual bytes the Worker received.
    let (parts, body) = response.into_parts();
    let bytes: Bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => Bytes::new(),
    };
    tap.push_response(RecordedResponse {
        path,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    });
    Response::from_parts(parts, axum::body::Body::from(bytes))
}
