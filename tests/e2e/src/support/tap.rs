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

/// A thread-safe recorder shared by the middleware and the test.
#[derive(Clone, Default)]
pub struct Tap {
    records: Arc<Mutex<Vec<RecordedRequest>>>,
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

    /// Forget everything recorded so far.
    pub fn clear(&self) {
        self.records
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }

    fn push(&self, record: RecordedRequest) {
        self.records
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(record);
    }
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
    tap.push(RecordedRequest {
        method: parts.method.as_str().to_string(),
        path: parts.uri.path().to_string(),
        body: String::from_utf8_lossy(&bytes).into_owned(),
    });
    next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
        .await
}
