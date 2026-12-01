//! Three-domain authentication and authorization for `panel-hub`.
//!
//! The Hub fronts three physically separate credential domains, per the matrix in
//! `docs/architecture.md` §5:
//!
//! * **Domain A — Web user.** Argon2id password verification, a sliding-window login failure
//!   limiter, an `HttpOnly; Secure; SameSite=Lax` session cookie whose token is persisted only as
//!   `web_sessions.session_id_sha256`, and a CSRF token that must accompany every mutating
//!   request in `X-CSRF-Token`.
//! * **Domain B — Worker node.** `Authorization: Bearer <node_token>`; only the SHA-256 digest is
//!   stored (`workers.token_sha256`), so a database leak cannot be replayed and revocation is one
//!   `UPDATE`.
//! * **Domain C — MCP service.** Outbound only; `panel-hub` is a client of `solution-mcp` and
//!   never issues those tokens.
//!
//! Domains A and B are mutually exclusive *by construction*: [`require_web_session`] never reads
//! an `Authorization` header and [`require_worker_node`] never reads a cookie, so a credential
//! issued by one domain can never satisfy a route in the other.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::{self, NewSession, WorkerRow};
use crate::{now_ms, random_hex, AppState};

/// Header carrying the CSRF token on every mutating Web-domain request.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// Prefix of every issued Worker `Node Token`, so a leaked string is greppable in logs.
const NODE_TOKEN_PREFIX: &str = "node_";

/// Bytes of entropy behind a session token, a CSRF token or a `Node Token`.
const CREDENTIAL_ENTROPY_BYTES: usize = 32;

/// How often `workers.last_seen_at_ms` is allowed to be written, in milliseconds.
///
/// Liveness is a diagnostic, and every Worker request would otherwise take SQLite's single write
/// lock to record a timestamp nothing reads at millisecond resolution — with a poll per Worker every
/// 25 s that is a write per Worker per poll, contending with the ingest and outbox writes.
pub const WORKER_LIVENESS_THROTTLE_MS: i64 = 10_000;

/// The session cookie's attributes.
///
/// `Secure` is unconditional: the ticket's criterion is that a Web session cookie is always
/// `HttpOnly; Secure; SameSite=Lax`, and the Hub is deployed behind TLS termination
/// (Caddy/Nginx), so there is no configuration that can weaken it.
const COOKIE_ATTRIBUTES: &str = "Path=/; HttpOnly; SameSite=Lax; Secure";

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

/// Where the login limiter takes its per-client address from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientAddressSource {
    /// Use the TCP peer address only and ignore client-supplied headers (the default).
    ///
    /// Safe by construction: a client cannot claim someone else's address, and an address that
    /// cannot be observed simply contributes no per-address key.
    #[default]
    Peer,
    /// Behind a *single* trusted reverse proxy: read the **rightmost** `X-Forwarded-For` entry, i.e.
    /// the address that proxy reports it saw, falling back to the peer address when the header is
    /// absent.
    ///
    /// The rightmost entry is the only one a client cannot forge: the proxy appends what it observed
    /// to the end of whatever the client sent, so the leftmost entries are the client's own claim. A
    /// limiter that trusted the leftmost value would let an attacker choose its own bucket on every
    /// request. Reading the rightmost is only sound for exactly one trusted hop — behind two proxies
    /// the rightmost entry is the *inner* proxy's address, which is still unspoofable but collides
    /// every client into one bucket.
    TrustedProxy,
}

/// Domain A policy: cookie shape, session lifetime, brute-force limits and the address source the
/// limiter reads.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// Name of the session cookie.
    pub session_cookie_name: String,
    /// Absolute session lifetime in milliseconds.
    pub session_ttl_ms: i64,
    /// Failed logins tolerated per `(username, client address)` inside one window before `429`.
    pub login_failure_threshold: u32,
    /// Sliding window the failure counter is measured over, in milliseconds.
    pub login_failure_window_ms: i64,
    /// How many distinct `(username, client address)` keys the failure window may hold.
    ///
    /// Both axes are client-supplied, so an attacker can mint keys at will; the cap is what keeps the
    /// limiter's own memory bounded (the oldest key is evicted when it is reached). Sized for far more
    /// clients than one Hub serves rather than for the memory it saves.
    pub login_failure_capacity: usize,
    /// Where the per-client limiter key comes from.
    pub client_address_source: ClientAddressSource,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session_cookie_name: "panel_session".to_string(),
            session_ttl_ms: 12 * 60 * 60 * 1_000,
            login_failure_threshold: 5,
            login_failure_window_ms: 15 * 60 * 1_000,
            login_failure_capacity: 4_096,
            client_address_source: ClientAddressSource::Peer,
        }
    }
}

/// One key's attempt timestamps inside the window.
#[derive(Debug)]
struct Attempts {
    /// The sequence number the key was created with, which is its place in the eviction order.
    ///
    /// Carrying it on the entry is what keeps the order index in step with the entries: the two maps
    /// are mutated in the same statements, and [`FailureWindow::debug_assert_in_step`] checks it.
    first_seen_seq: u64,
    /// Attempt timestamps still inside the sliding window, oldest first.
    stamps: VecDeque<i64>,
}

/// The sliding-window login-failure counter shared by all requests.
///
/// Two properties make it safe under concurrency, because the check and the record used to be two
/// separate lock acquisitions with an `await` (the password verification) between them, so a burst of
/// parallel attempts all passed the check before any of them recorded a failure:
///
/// * [`FailureWindow::reserve`] performs the check **and** the record in one call, so an attempt
///   occupies its slot before the expensive verification runs and the (threshold + 1)-th attempt can
///   never reach it;
/// * both structures are bounded by `capacity`. Every key is derived from client-supplied data, so
///   without a cap an attacker grows the limiter's memory without limit — and a bound that held for
///   the counters but not for the eviction order would not bound it at all, which is why `order` is
///   inserted into and removed from in exactly the same statements as `entries`.
#[derive(Debug)]
struct FailureWindow {
    window_ms: i64,
    threshold: u32,
    capacity: usize,
    /// The live keys and their attempt timestamps.
    entries: HashMap<String, Attempts>,
    /// The eviction index: `first_seen_seq → key`, oldest first.
    ///
    /// Its key set is always exactly `entries`' key set. A key is inserted into both in
    /// [`FailureWindow::reserve`] and removed from both in [`FailureWindow::prune`],
    /// [`FailureWindow::clear`] and [`FailureWindow::evict_to_capacity`], so a successful login can
    /// leave no name behind and repeated pruning cannot accumulate stale ones.
    order: BTreeMap<u64, String>,
    /// The sequence number the next new key gets; monotonic, so `order`'s keys stay unique.
    next_seq: u64,
}

impl FailureWindow {
    fn new(window_ms: i64, threshold: u32, capacity: usize) -> Self {
        Self {
            window_ms,
            threshold,
            capacity: capacity.max(1),
            entries: HashMap::new(),
            order: BTreeMap::new(),
            next_seq: 0,
        }
    }

    /// Drop timestamps that fell out of the window, then forget empty keys — in both structures.
    fn prune(&mut self, now_ms: i64) {
        let window_ms = self.window_ms;
        let mut expired = Vec::new();
        self.entries.retain(|_, attempts| {
            while attempts
                .stamps
                .front()
                .is_some_and(|stamp| now_ms - *stamp >= window_ms)
            {
                attempts.stamps.pop_front();
            }
            if attempts.stamps.is_empty() {
                expired.push(attempts.first_seen_seq);
                false
            } else {
                true
            }
        });
        for seq in expired {
            self.order.remove(&seq);
        }
        self.debug_assert_in_step();
    }

    /// Drop the oldest keys until the window fits inside its capacity.
    fn evict_to_capacity(&mut self) {
        while self.entries.len() > self.capacity {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.debug_assert_in_step();
    }

    /// Milliseconds until `key` may try again, valid only right after a
    /// [`FailureWindow::prune`] (it does not prune itself, so a caller checking several keys of one
    /// attempt prunes once instead of once per key).
    fn retry_after(&self, key: &str, now_ms: i64) -> Option<i64> {
        let attempts = self.entries.get(key)?;
        if attempts.stamps.len() < self.threshold as usize {
            return None;
        }
        let oldest = *attempts.stamps.front()?;
        Some((oldest + self.window_ms - now_ms).max(1))
    }

    /// Claim one attempt against every key in `keys`: `Err(retry_after_ms)` when any of them is
    /// already saturated, `Ok` when the attempt may proceed — and, in that case, the failure is
    /// *already* recorded against all of them.
    ///
    /// A caller that goes on to succeed clears its keys ([`FailureWindow::clear`]), so a successful
    /// login leaves no trace; a caller that fails has nothing left to do. Because the check and the
    /// record happen under one lock acquisition, `threshold` is a real ceiling on concurrent in-flight
    /// attempts, not a ceiling on attempts that merely reached the check first.
    fn reserve(&mut self, keys: &[String], now_ms: i64) -> std::result::Result<(), i64> {
        self.prune(now_ms);
        if let Some(retry_after_ms) = keys
            .iter()
            .filter_map(|key| self.retry_after(key, now_ms))
            .max()
        {
            return Err(retry_after_ms);
        }
        for key in keys {
            if let Some(attempts) = self.entries.get_mut(key) {
                attempts.stamps.push_back(now_ms);
                continue;
            }
            let seq = self.next_seq;
            self.next_seq += 1;
            self.order.insert(seq, key.clone());
            self.entries.insert(
                key.clone(),
                Attempts {
                    first_seen_seq: seq,
                    stamps: VecDeque::from([now_ms]),
                },
            );
        }
        self.evict_to_capacity();
        Ok(())
    }

    /// Forget everything recorded against `key`, in both structures.
    fn clear(&mut self, key: &str) {
        if let Some(attempts) = self.entries.remove(key) {
            self.order.remove(&attempts.first_seen_seq);
        }
        self.debug_assert_in_step();
    }

    /// The two maps must describe the same key set; a drift between them is precisely the leak this
    /// bookkeeping exists to prevent, so it is asserted in debug builds on every mutation.
    fn debug_assert_in_step(&self) {
        debug_assert_eq!(
            self.entries.len(),
            self.order.len(),
            "the eviction index drifted from the entries"
        );
        debug_assert!(
            self.order
                .values()
                .all(|key| self.entries.contains_key(key)),
            "the eviction index names a key the entries do not hold"
        );
    }
}

/// Domain A service: session issuance/verification policy plus the brute-force limiter.
#[derive(Debug)]
pub struct AuthService {
    config: AuthConfig,
    failures: Mutex<FailureWindow>,
}

impl AuthService {
    /// Build the service for `config`.
    pub fn new(config: AuthConfig) -> Self {
        Self {
            failures: Mutex::new(FailureWindow::new(
                config.login_failure_window_ms,
                config.login_failure_threshold,
                config.login_failure_capacity,
            )),
            config,
        }
    }

    /// The active policy.
    pub fn config(&self) -> &AuthConfig {
        &self.config
    }

    /// Count one login attempt against `keys`, or say how long the caller must wait.
    ///
    /// The attempt is counted *before* the password is verified, which is what closes the check-then-
    /// record race: with the check and the record on either side of an `await`, a burst of parallel
    /// attempts all saw an unsaturated window and all went on to spend Argon2id work.
    ///
    /// A poisoned lock is recovered rather than propagated: a panic in an unrelated handler must not
    /// turn every future login into a `500`.
    fn reserve_attempt(&self, keys: &[String], now_ms: i64) -> std::result::Result<(), i64> {
        let mut window = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        window.reserve(keys, now_ms)
    }

    /// The failure window's two sizes, `(keys, eviction-index entries)`.
    ///
    /// A test seam only: the window is private and no route reports its size, but "the limiter's
    /// memory is bounded" is a claim about *both* structures, and only a test can observe it.
    #[cfg(test)]
    fn window_sizes(&self) -> (usize, usize) {
        let window = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (window.entries.len(), window.order.len())
    }

    fn clear_failures(&self, keys: &[String]) {
        let mut window = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for key in keys {
            window.clear(key);
        }
    }

    /// The `Set-Cookie` value that installs a session token for `max_age_seconds`.
    fn set_cookie(&self, token: &str, max_age_seconds: i64) -> String {
        format!(
            "{}={token}; Max-Age={max_age_seconds}; {COOKIE_ATTRIBUTES}",
            self.config.session_cookie_name
        )
    }

    /// The `Set-Cookie` value that removes the session cookie from the browser.
    fn cleared_cookie(&self) -> String {
        format!(
            "{}=; Max-Age=0; {COOKIE_ATTRIBUTES}",
            self.config.session_cookie_name
        )
    }
}

// ---------------------------------------------------------------------------
// Password hashing (Domain A)
// ---------------------------------------------------------------------------

/// Everything the password helpers can fail with.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// The Argon2id hasher refused the input.
    #[error("password hashing failed: {0}")]
    Hash(String),
}

/// Argon2id (v19) with the `argon2` crate's default cost parameters.
fn argon2id() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::default())
}

/// A fresh 16-byte Argon2 salt, base64 encoded as the PHC format requires.
fn random_salt() -> Result<SaltString, AuthError> {
    use rand::RngCore;

    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    SaltString::encode_b64(&salt).map_err(|err| AuthError::Hash(err.to_string()))
}

/// Hash `password` into an Argon2id PHC string stored in `users.password_argon2id`.
pub fn hash_password(password: &str) -> Result<String, AuthError> {
    let salt = random_salt()?;
    argon2id()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|err| AuthError::Hash(err.to_string()))
}

/// Verify `password` against a stored Argon2id PHC string.
///
/// A malformed hash is a failed login, never a panic: the column is attacker-adjacent data.
pub fn verify_password(stored_hash: &str, password: &str) -> bool {
    match PasswordHash::new(stored_hash) {
        Ok(parsed) => argon2id()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// Verify `password` against `stored_hash` without occupying a Tokio worker thread.
///
/// Argon2id is memory-hard on purpose (`m = 19 MiB`, `t = 2`), i.e. tens of milliseconds of pure CPU
/// with no `.await` inside it. Run inline on a runtime worker it blocks every other task scheduled on
/// that thread — the 25 s long polls, the SSE fan-out, other logins — so concurrent logins would
/// serialize the whole Hub behind the hasher (`P1-7`). `spawn_blocking` hands the work to Tokio's
/// blocking pool, which exists for exactly this.
///
/// A failed or panicked blocking task is a failed login, never a panic in the route: an unverifiable
/// credential must fail closed.
async fn verify_password_off_thread(stored_hash: &str, password: &str) -> bool {
    let (stored_hash, password) = (stored_hash.to_string(), password.to_string());
    match tokio::task::spawn_blocking(move || verify_password(&stored_hash, &password)).await {
        Ok(verified) => verified,
        Err(error) => {
            eprintln!("panel-hub: the Argon2id verification task failed: {error}");
            false
        }
    }
}

/// A throwaway hash used to spend the same Argon2id work when the username does not exist, so
/// response timing does not reveal which usernames are registered.
fn dummy_password_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| hash_password(&random_hex(CREDENTIAL_ENTROPY_BYTES)).unwrap_or_default())
}

/// Compare two tokens without an early exit, so CSRF validation leaks no prefix information.
fn constant_time_eq(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Authenticated principals
// ---------------------------------------------------------------------------

/// The authenticated Web user behind a request (Domain A).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSession {
    /// SHA-256 of the cookie-borne session token.
    pub session_id_sha256: String,
    /// Owning user.
    pub user_id: String,
    /// Login name of the owning user.
    pub username: String,
    /// Token the browser must echo in [`CSRF_HEADER`].
    pub csrf_token: String,
    /// Absolute expiry in Unix milliseconds.
    pub expires_at_ms: i64,
}

impl FromRequestParts<AppState> for WebSession {
    type Rejection = ApiError;

    /// Read the principal [`require_web_session`] put in the request extensions.
    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<WebSession>()
            .cloned()
            .ok_or_else(ApiError::unauthenticated)
    }
}

/// The authenticated Worker node behind a request (Domain B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerNode {
    /// Worker identifier.
    pub worker_id: String,
    /// Human label of the worker, e.g. `work-wsl-01`.
    pub name: String,
    /// Highest `seq_id` this worker acknowledged.
    pub last_ack_seq_id: i64,
    /// The liveness the `workers` row holds after this request.
    ///
    /// Usually the timestamp this request recorded. [`require_worker_node`] throttles that write to
    /// one per [`WORKER_LIVENESS_THROTTLE_MS`], so within that window it is the value an earlier
    /// request recorded — up to ten seconds old — rather than a fresh one.
    pub last_seen_at_ms: Option<i64>,
}

impl FromRequestParts<AppState> for WorkerNode {
    type Rejection = ApiError;

    /// Read the principal [`require_worker_node`] put in the request extensions.
    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<WorkerNode>()
            .cloned()
            .ok_or_else(ApiError::unauthenticated)
    }
}

/// The TCP peer address of the request, when the server was started with connect-info support.
///
/// Absent in unit tests and when the router is mounted without connect info; the limiter then
/// simply has no per-address key and falls back to the username axis alone.
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerAddress(pub Option<SocketAddr>);

impl FromRequestParts<AppState> for PeerAddress {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|connect_info| connect_info.0),
        ))
    }
}

// ---------------------------------------------------------------------------
// Error responses
// ---------------------------------------------------------------------------

/// A JSON error with a stable machine-readable `error` code.
///
/// Internal detail never reaches the client: [`ApiError::internal`] keeps the storage/crypto
/// message server-side (logged) and answers with a fixed `internal server error`, so SQLite
/// constraint, table and column text cannot leak out of an internet-facing service.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    /// Extra context for the server log only; never serialized.
    detail: Option<String>,
    retry_after_seconds: Option<i64>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            detail: None,
            retry_after_seconds: None,
        }
    }

    /// `401 unauthenticated`: no session, no bearer token, or an expired/revoked credential.
    pub fn unauthenticated() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "a valid Web session or Worker Node Token is required",
        )
    }

    /// `401 invalid_credentials`.
    pub fn invalid_credentials() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "username or password is incorrect",
        )
    }

    /// `403` for a mutating request whose CSRF token is missing or wrong.
    pub fn csrf_rejected() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "csrf_token_invalid",
            "missing or mismatched X-CSRF-Token header",
        )
    }

    /// `404` for an unknown `worker_id`.
    pub fn unknown_worker() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "worker_not_found",
            "no worker is registered under that id",
        )
    }

    /// `409` when a live Worker already holds the requested name.
    pub fn worker_name_taken() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "worker_name_taken",
            "an active worker already uses that name; revoke it first to rotate its token",
        )
    }

    /// `400` for an unusable worker name.
    pub fn invalid_worker_name() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_worker_name",
            "worker name must be 1-128 non-blank characters",
        )
    }

    /// `429` while the login failure window is saturated.
    pub fn too_many_requests(retry_after_seconds: i64) -> Self {
        Self {
            retry_after_seconds: Some(retry_after_seconds.max(1)),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_requests",
                "too many failed login attempts; retry later",
            )
        }
    }

    /// `500` with the detail kept server-side.
    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self {
            detail: Some(err.to_string()),
            ..Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "internal server error",
            )
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Some(detail) = &self.detail {
            eprintln!(
                "panel-hub: {} {} failed: {detail}",
                self.status.as_u16(),
                self.code
            );
        }
        let mut response = (
            self.status,
            Json(json!({ "error": self.code, "message": self.message })),
        )
            .into_response();
        if let Some(seconds) = self.retry_after_seconds {
            if let Ok(value) = header::HeaderValue::from_str(&seconds.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

// ---------------------------------------------------------------------------
// Guards
// ---------------------------------------------------------------------------

/// Domain A guard: resolve the session cookie, enforce CSRF on mutations, and expose the
/// resulting [`WebSession`] to the handler.
///
/// Deliberately blind to `Authorization`, so a Worker `Node Token` can never stand in for a
/// Commander's browser session.
pub async fn require_web_session(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let config = state.auth.config();
    let Some(token) = cookie_value(request.headers(), &config.session_cookie_name) else {
        return ApiError::unauthenticated().into_response();
    };

    let session = match state
        .db
        .session_by_hash(&db::sha256_hex(&token), now_ms())
        .await
    {
        Ok(Some(session)) => session,
        Ok(None) => return ApiError::unauthenticated().into_response(),
        Err(err) => return ApiError::internal(err).into_response(),
    };

    if is_mutating(request.method()) {
        let presented = request
            .headers()
            .get(CSRF_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !constant_time_eq(presented, &session.csrf_token) {
            return ApiError::csrf_rejected().into_response();
        }
    }

    request.extensions_mut().insert(WebSession {
        session_id_sha256: session.session_id_sha256,
        user_id: session.user_id,
        username: session.username,
        csrf_token: session.csrf_token,
        expires_at_ms: session.expires_at_ms,
    });
    next.run(request).await
}

/// Domain B guard: hash the `Authorization: Bearer <node_token>` value, look it up among
/// non-revoked workers, record liveness, and expose the [`WorkerNode`] to the handler.
///
/// Deliberately blind to cookies, so a browser session can never reach `/api/v1/worker/*`.
pub async fn require_worker_node(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer_token(request.headers()) else {
        return ApiError::unauthenticated().into_response();
    };

    let worker = match state
        .db
        .active_worker_by_token_sha256(&db::sha256_hex(&token))
        .await
    {
        Ok(Some(worker)) => worker,
        Ok(None) => return ApiError::unauthenticated().into_response(),
        Err(err) => return ApiError::internal(err).into_response(),
    };

    // Liveness is throttled: recording it on every poll would take SQLite's single write lock once
    // per Worker per 25 s poll, contending with the ingest and outbox writes for a timestamp nothing
    // reads at that resolution. The principal reports the value the row actually holds.
    let seen_at_ms = now_ms();
    let last_seen_at_ms = match worker.last_seen_at_ms {
        Some(recorded) if seen_at_ms - recorded < WORKER_LIVENESS_THROTTLE_MS => recorded,
        _ => {
            if let Err(err) = state.db.touch_worker(&worker.worker_id, seen_at_ms).await {
                return ApiError::internal(err).into_response();
            }
            seen_at_ms
        }
    };

    request.extensions_mut().insert(WorkerNode {
        worker_id: worker.worker_id,
        name: worker.name,
        last_ack_seq_id: worker.last_ack_seq_id,
        last_seen_at_ms: Some(last_seen_at_ms),
    });
    next.run(request).await
}

/// Whether a method changes server state, and therefore needs a CSRF token.
fn is_mutating(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// Pull `name`'s value out of the `Cookie` header.
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

/// Pull the token out of `Authorization: Bearer <token>`.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// The client address the login limiter should count against, when one is known.
fn client_address(
    headers: &HeaderMap,
    peer: PeerAddress,
    source: ClientAddressSource,
) -> Option<String> {
    let peer_ip = peer.0.map(|addr| addr.ip().to_string());
    match source {
        ClientAddressSource::TrustedProxy => headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            // The rightmost hop: what the trusted proxy saw. Everything left of it is the client's
            // own claim and is therefore spoofable.
            .and_then(|value| value.rsplit(',').next())
            .map(|hop| hop.trim().to_string())
            .filter(|hop| !hop.is_empty())
            .or(peer_ip),
        ClientAddressSource::Peer => peer_ip,
    }
}

/// The limiter keys a login attempt counts against: the username, plus the client address when it
/// can be observed.
///
/// Both axes are recorded, so saturating one username cannot lock out a different user, and a
/// single address cannot spray many usernames.
fn login_keys(username: &str, client: Option<&str>) -> Vec<String> {
    let mut keys = vec![format!("username:{}", username.to_lowercase())];
    if let Some(client) = client {
        keys.push(format!("ip:{client}"));
    }
    keys
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// The `POST /api/v1/auth/login` request body.
#[derive(Debug, Clone, Deserialize)]
pub struct LoginRequest {
    /// Login name.
    pub username: String,
    /// Plaintext password, verified against the Argon2id hash.
    pub password: String,
}

/// What a successful login hands back besides the session cookie.
#[derive(Debug, Clone, Serialize)]
pub struct LoginResponse {
    /// Authenticated user.
    pub user_id: String,
    /// Login name.
    pub username: String,
    /// Token to echo in [`CSRF_HEADER`] on every mutating request.
    pub csrf_token: String,
    /// Absolute session expiry in Unix milliseconds.
    pub expires_at_ms: i64,
}

/// `POST /api/v1/auth/login`: verify an Argon2id password, rate limit the attempt, and issue a
/// session cookie plus CSRF token.
pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: PeerAddress,
    Json(body): Json<LoginRequest>,
) -> Response {
    let config = state.auth.config().clone();
    let now = now_ms();
    let client = client_address(&headers, peer, config.client_address_source);
    let keys = login_keys(&body.username, client.as_deref());

    if let Err(retry_after_ms) = state.auth.reserve_attempt(&keys, now) {
        return ApiError::too_many_requests((retry_after_ms + 999) / 1_000).into_response();
    }

    let user = match state.db.user_by_username(&body.username).await {
        Ok(user) => user,
        Err(err) => return ApiError::internal(err).into_response(),
    };

    let verified = match &user {
        Some(user) => verify_password_off_thread(&user.password_argon2id, &body.password).await,
        None => {
            // Spend the same Argon2id work for an unknown username.
            let _ = verify_password_off_thread(dummy_password_hash(), &body.password).await;
            false
        }
    };

    let Some(user) = user.filter(|_| verified) else {
        // The failure is already recorded: `reserve_attempt` counted this attempt up front.
        return ApiError::invalid_credentials().into_response();
    };

    state.auth.clear_failures(&keys);

    // A successful login is the one moment sessions are created, so it is also the moment the ones
    // that can no longer authenticate are swept: `web_sessions` is keyed by a hash the browser throws
    // away, so an expired row would otherwise live for ever. Best effort — a stale row is litter, not
    // a reason to refuse a valid credential.
    match state.db.prune_expired_sessions(now).await {
        Ok(0) => {}
        Ok(pruned) => eprintln!("panel-hub: swept {pruned} expired web session(s)"),
        Err(err) => eprintln!("panel-hub: could not sweep expired web sessions: {err}"),
    }

    let session_token = random_hex(CREDENTIAL_ENTROPY_BYTES);
    let csrf_token = random_hex(CREDENTIAL_ENTROPY_BYTES);
    let expires_at_ms = now + config.session_ttl_ms;
    if let Err(err) = state
        .db
        .insert_session(NewSession {
            session_id_sha256: &db::sha256_hex(&session_token),
            user_id: &user.user_id,
            csrf_token: &csrf_token,
            expires_at_ms,
            created_at_ms: now,
        })
        .await
    {
        return ApiError::internal(err).into_response();
    }

    let body = LoginResponse {
        user_id: user.user_id,
        username: user.username,
        csrf_token,
        expires_at_ms,
    };
    let cookie = state
        .auth
        .set_cookie(&session_token, config.session_ttl_ms / 1_000);
    with_cookie((StatusCode::OK, Json(body)).into_response(), cookie)
}

/// The session description returned by `GET /api/v1/auth/session`.
#[derive(Debug, Clone, Serialize)]
pub struct SessionResponse {
    /// Authenticated user.
    pub user_id: String,
    /// Login name.
    pub username: String,
    /// Token to echo in [`CSRF_HEADER`]; recoverable after a page reload.
    pub csrf_token: String,
    /// Absolute session expiry in Unix milliseconds.
    pub expires_at_ms: i64,
}

/// `GET /api/v1/auth/session`: re-expose the CSRF token to a reloaded browser tab.
///
/// The CSRF token lives in the login response and in this endpoint only; it is never placed in a
/// script-readable cookie, which would defeat its purpose.
pub async fn session_info(session: WebSession) -> Json<SessionResponse> {
    Json(SessionResponse {
        user_id: session.user_id,
        username: session.username,
        csrf_token: session.csrf_token,
        expires_at_ms: session.expires_at_ms,
    })
}

/// `POST /api/v1/auth/logout`: delete the session row so the cookie stops authenticating.
pub async fn logout(State(state): State<AppState>, session: WebSession) -> Response {
    if let Err(err) = state.db.delete_session(&session.session_id_sha256).await {
        return ApiError::internal(err).into_response();
    }
    with_cookie(
        (StatusCode::OK, Json(json!({ "status": "logged_out" }))).into_response(),
        state.auth.cleared_cookie(),
    )
}

/// The `POST /api/v1/admin/worker-tokens` request body.
#[derive(Debug, Clone, Deserialize)]
pub struct IssueWorkerTokenRequest {
    /// Human label for the workstation, e.g. `work-wsl-01`.
    pub name: String,
}

/// The one-and-only response carrying a Worker `Node Token` in plaintext.
#[derive(Debug, Clone, Serialize)]
pub struct IssueWorkerTokenResponse {
    /// Identifier the Worker and the console use afterwards.
    pub worker_id: String,
    /// Human label.
    pub name: String,
    /// Plaintext `Node Token`; never retrievable again.
    pub node_token: String,
    /// Issue timestamp in Unix milliseconds.
    pub issued_at_ms: i64,
}

/// `POST /api/v1/admin/worker-tokens`: mint a `Node Token`, persist only its SHA-256, and return
/// the plaintext exactly once.
///
/// A name may be re-used freely once its previous worker is revoked, which is the token-rotation
/// flow for a decommissioned or reimaged workstation; while a live worker holds the name the
/// request is a `409` rather than a storage error.
pub async fn issue_worker_token(
    State(state): State<AppState>,
    _session: WebSession,
    Json(body): Json<IssueWorkerTokenRequest>,
) -> Result<Response, ApiError> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 128 {
        return Err(ApiError::invalid_worker_name());
    }

    if state
        .db
        .active_worker_by_name(name)
        .await
        .map_err(ApiError::internal)?
        .is_some()
    {
        return Err(ApiError::worker_name_taken());
    }

    let issued_at_ms = now_ms();
    let node_token = format!(
        "{NODE_TOKEN_PREFIX}{}",
        random_hex(CREDENTIAL_ENTROPY_BYTES)
    );
    let worker_id = match state
        .db
        .insert_worker(name, &db::sha256_hex(&node_token))
        .await
    {
        Ok(worker_id) => worker_id,
        Err(err) if err.is_worker_name_conflict() => return Err(ApiError::worker_name_taken()),
        Err(err) => return Err(ApiError::internal(err)),
    };

    Ok((
        StatusCode::CREATED,
        Json(IssueWorkerTokenResponse {
            worker_id,
            name: name.to_string(),
            node_token,
            issued_at_ms,
        }),
    )
        .into_response())
}

/// One row of the Worker token console.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerTokenSummary {
    /// Worker identifier.
    pub worker_id: String,
    /// Human label.
    pub name: String,
    /// Last authenticated request, in Unix milliseconds; `null` until the worker connects.
    pub last_seen_at_ms: Option<i64>,
    /// Highest acknowledged `seq_id`.
    pub last_ack_seq_id: i64,
    /// `active` or `revoked`.
    pub status: String,
    /// Revocation timestamp, when revoked.
    pub revoked_at_ms: Option<i64>,
}

impl From<&WorkerRow> for WorkerTokenSummary {
    fn from(row: &WorkerRow) -> Self {
        Self {
            worker_id: row.worker_id.clone(),
            name: row.name.clone(),
            last_seen_at_ms: row.last_seen_at_ms,
            last_ack_seq_id: row.last_ack_seq_id,
            status: row.status.clone(),
            revoked_at_ms: row.revoked_at_ms,
        }
    }
}

/// The `GET /api/v1/admin/worker-tokens` response body.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerTokenList {
    /// Every registered Worker, revoked ones included.
    pub workers: Vec<WorkerTokenSummary>,
}

/// `GET /api/v1/admin/worker-tokens`: list Workers with their liveness for the token console.
pub async fn list_worker_tokens(
    State(state): State<AppState>,
    _session: WebSession,
) -> Result<Json<WorkerTokenList>, ApiError> {
    let workers = state.db.workers().await.map_err(ApiError::internal)?;
    Ok(Json(WorkerTokenList {
        workers: workers.iter().map(WorkerTokenSummary::from).collect(),
    }))
}

/// The `DELETE /api/v1/admin/worker-tokens/:worker_id` response body.
#[derive(Debug, Clone, Serialize)]
pub struct RevokedWorkerToken {
    /// Revoked worker.
    pub worker_id: String,
    /// Revocation timestamp in Unix milliseconds.
    pub revoked_at_ms: i64,
}

/// `DELETE /api/v1/admin/worker-tokens/:worker_id`: revoke immediately; the next request bearing
/// the token is rejected. Revoking twice is idempotent and still reports the first timestamp.
pub async fn revoke_worker_token(
    State(state): State<AppState>,
    _session: WebSession,
    Path(worker_id): Path<String>,
) -> Result<Json<RevokedWorkerToken>, ApiError> {
    let now = now_ms();
    if state
        .db
        .revoke_worker(&worker_id, now)
        .await
        .map_err(ApiError::internal)?
    {
        return Ok(Json(RevokedWorkerToken {
            worker_id,
            revoked_at_ms: now,
        }));
    }

    match state
        .db
        .worker_by_id(&worker_id)
        .await
        .map_err(ApiError::internal)?
        .and_then(|worker| worker.revoked_at_ms)
    {
        Some(revoked_at_ms) => Ok(Json(RevokedWorkerToken {
            worker_id,
            revoked_at_ms,
        })),
        None => Err(ApiError::unknown_worker()),
    }
}

/// What a Worker learns about itself from `GET /api/v1/worker/identity`.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerIdentityResponse {
    /// Worker identifier.
    pub worker_id: String,
    /// Human label.
    pub name: String,
    /// Highest acknowledged `seq_id`; the gateway resumes deduplication from here.
    pub last_ack_seq_id: i64,
    /// Liveness recorded by this request.
    pub last_seen_at_ms: Option<i64>,
}

/// `GET /api/v1/worker/identity`: Domain B authentication probe.
pub async fn worker_identity(node: WorkerNode) -> Json<WorkerIdentityResponse> {
    Json(WorkerIdentityResponse {
        worker_id: node.worker_id,
        name: node.name,
        last_ack_seq_id: node.last_ack_seq_id,
        last_seen_at_ms: node.last_seen_at_ms,
    })
}

/// Attach a `Set-Cookie` value to `response`.
fn with_cookie(mut response: Response, cookie: String) -> Response {
    match header::HeaderValue::from_str(&cookie) {
        Ok(value) => {
            response.headers_mut().append(header::SET_COOKIE, value);
            response
        }
        Err(err) => ApiError::internal(err).into_response(),
    }
}

/// Authentication behaviour is exercised through the Axum router seam
/// (`docs/specs/m2-panel-hub.md` Testing Decisions §1), not by calling internal helpers.
///
/// Two tests deliberately step behind that seam, and only for invariants no endpoint can expose:
/// `the_plaintext_session_token_is_never_persisted` and `only_the_node_token_hash_is_persisted`
/// assert what reached disk, which is the whole point of hashing credentials.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{router, AppState, Db};
    use axum::body::Body;
    use axum::extract::connect_info::ConnectInfo;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use axum::Router;
    use serde_json::{json, Value};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    const USERNAME: &str = "commander";
    const PASSWORD: &str = "correct-horse-battery-staple";

    struct Harness {
        _dir: tempfile::TempDir,
        state: AppState,
        app: Router,
    }

    async fn harness_with(config: AuthConfig) -> Harness {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open db");
        db.init().await.expect("init");
        db.create_user(
            USERNAME,
            &hash_password(PASSWORD).expect("hash"),
            crate::now_ms(),
        )
        .await
        .expect("create user");
        let state = AppState::new(db, config);
        let app = router(state.clone());
        Harness {
            _dir: dir,
            state,
            app,
        }
    }

    async fn harness() -> Harness {
        harness_with(AuthConfig::default()).await
    }

    async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let response = app.clone().oneshot(request).await.expect("route");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, headers, body)
    }

    fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request")
    }

    fn empty_request(method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    fn with_session(mut request: Request<Body>, cookie: &str) -> Request<Body> {
        request.headers_mut().insert(
            header::COOKIE,
            header::HeaderValue::from_str(cookie).expect("cookie"),
        );
        request
    }

    fn with_csrf(mut request: Request<Body>, csrf: &str) -> Request<Body> {
        request.headers_mut().insert(
            header::HeaderName::from_static(CSRF_HEADER),
            header::HeaderValue::from_str(csrf).expect("csrf"),
        );
        request
    }

    async fn login_from(
        h: &Harness,
        username: &str,
        password: &str,
        peer: Option<&str>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = json_request(
            "POST",
            "/api/v1/auth/login",
            &json!({ "username": username, "password": password }),
        );
        if let Some(peer) = peer {
            request.extensions_mut().insert(ConnectInfo(
                peer.parse::<SocketAddr>().expect("socket address"),
            ));
        }
        send(&h.app, request).await
    }

    async fn login(h: &Harness, password: &str) -> (StatusCode, HeaderMap, Value) {
        login_from(h, USERNAME, password, None).await
    }

    /// Log in as `username` from the reverse proxy at `peer`, which set
    /// `X-Forwarded-For: <forwarded_for>`.
    ///
    /// The peer is the proxy's own address — real traffic always has one — so the limiter is
    /// exercised with the address axis present, not only with the forwarded header.
    async fn login_forwarded(
        h: &Harness,
        username: &str,
        password: &str,
        forwarded_for: &str,
        peer: &str,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = json_request(
            "POST",
            "/api/v1/auth/login",
            &json!({ "username": username, "password": password }),
        );
        request.extensions_mut().insert(ConnectInfo(
            peer.parse::<SocketAddr>().expect("socket address"),
        ));
        request.headers_mut().insert(
            "x-forwarded-for",
            header::HeaderValue::from_str(forwarded_for).expect("forwarded header"),
        );
        send(&h.app, request).await
    }

    /// Extract `panel_session=<token>` from a `Set-Cookie` header.
    fn session_token(headers: &HeaderMap) -> String {
        let raw = headers
            .get(header::SET_COOKIE)
            .expect("set-cookie header")
            .to_str()
            .expect("ascii cookie");
        let pair = raw.split(';').next().expect("cookie pair");
        let (name, value) = pair.split_once('=').expect("name=value");
        assert_eq!(name, "panel_session");
        value.to_string()
    }

    /// Log in and return `(cookie_header_value, csrf_token)`.
    async fn authenticated(h: &Harness) -> (String, String) {
        let (status, headers, body) = login(h, PASSWORD).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let token = session_token(&headers);
        let csrf = body["csrf_token"].as_str().expect("csrf token").to_string();
        (format!("panel_session={token}"), csrf)
    }

    fn worker_request(uri: &str, token: &str) -> Request<Body> {
        let mut request = empty_request("GET", uri);
        request.headers_mut().insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer"),
        );
        request
    }

    async fn issue_worker_token(h: &Harness, name: &str) -> (String, String) {
        let (cookie, csrf) = authenticated(h).await;
        let request = with_csrf(
            with_session(
                json_request(
                    "POST",
                    "/api/v1/admin/worker-tokens",
                    &json!({ "name": name }),
                ),
                &cookie,
            ),
            &csrf,
        );
        let (status, _headers, body) = send(&h.app, request).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        (
            body["worker_id"].as_str().expect("worker id").to_string(),
            body["node_token"].as_str().expect("node token").to_string(),
        )
    }

    #[tokio::test]
    async fn login_sets_an_httponly_secure_lax_cookie_and_returns_a_csrf_token() {
        let h = harness().await;
        let (status, headers, body) = login(&h, PASSWORD).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let raw_cookie = headers
            .get(header::SET_COOKIE)
            .expect("set-cookie")
            .to_str()
            .expect("ascii")
            .to_string();
        assert!(raw_cookie.contains("HttpOnly"), "{raw_cookie}");
        assert!(raw_cookie.contains("Secure"), "{raw_cookie}");
        assert!(raw_cookie.contains("SameSite=Lax"), "{raw_cookie}");
        assert!(raw_cookie.contains("Path=/"), "{raw_cookie}");

        let csrf = body["csrf_token"].as_str().expect("csrf_token");
        assert_eq!(csrf.len(), 64, "csrf token is 32 random bytes as hex");
        assert_eq!(body["username"], json!(USERNAME));

        // The cookie round-trips into the session description.
        let cookie = format!("panel_session={}", session_token(&headers));
        let (status, _headers, session) = send(
            &h.app,
            with_session(empty_request("GET", "/api/v1/auth/session"), &cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{session}");
        assert_eq!(session["csrf_token"], json!(csrf));
    }

    #[tokio::test]
    async fn the_plaintext_session_token_is_never_persisted() {
        let h = harness().await;
        let (status, headers, _body) = login(&h, PASSWORD).await;
        assert_eq!(status, StatusCode::OK);
        let token = session_token(&headers);

        assert!(
            h.state
                .db
                .session_by_hash(&db::sha256_hex(&token), crate::now_ms())
                .await
                .expect("lookup")
                .is_some(),
            "the session must be persisted under the token hash"
        );
        assert!(
            h.state
                .db
                .session_by_hash(&token, crate::now_ms())
                .await
                .expect("lookup")
                .is_none(),
            "the plaintext session token must never be a row key"
        );
    }

    /// Argon2id is deliberately expensive (tens of milliseconds of pure CPU). Run inline on a Tokio
    /// worker it stalls everything else on that thread — the 25 s long polls, the SSE fan-out, the
    /// next login — so verification is moved to the blocking pool.
    ///
    /// The probe measures runtime *progress* rather than one wall-clock sample: on a
    /// `current_thread` runtime it counts how many 1 ms timer ticks a login leaves room for, and
    /// requires the best of several attempts to cover a quarter of one verification. That shape is
    /// what makes it robust in both directions. A descheduled or loaded machine can only *lower* an
    /// attempt's tick count, so the maximum over several attempts absorbs the noise; and an inline
    /// verification cannot produce a high count at all, however lucky the scheduling, because the
    /// single runtime thread is inside the hash for the whole run — while an attempt that has not
    /// reached the verification yet leaves the tick count to its own awaits, far short of a quarter
    /// of an Argon2id run.
    #[tokio::test(flavor = "current_thread")]
    async fn login_verifies_the_password_off_the_async_thread() {
        const PROBES: usize = 5;

        let h = harness().await;

        let hash = hash_password(PASSWORD).expect("hash");
        let started = Instant::now();
        let verified = tokio::task::spawn_blocking({
            let hash = hash.clone();
            move || verify_password(&hash, PASSWORD)
        })
        .await
        .expect("the blocking task runs");
        assert!(verified, "the fixture hash must verify");
        let argon = started.elapsed();
        assert!(
            argon >= Duration::from_millis(5),
            "one Argon2id verification is too cheap to measure ({argon:?}); the test cannot tell a \
             free runtime from a blocked one"
        );

        let mut best_ticks = 0u32;
        for _ in 0..PROBES {
            let app = h.app.clone();
            let mut pending = tokio::spawn(async move {
                send(
                    &app,
                    json_request(
                        "POST",
                        "/api/v1/auth/login",
                        &json!({ "username": USERNAME, "password": PASSWORD }),
                    ),
                )
                .await
            });
            // Let the login task start before the probe begins counting.
            tokio::task::yield_now().await;

            let mut ticks = 0u32;
            let (status, _headers, body) = loop {
                tokio::select! {
                    done = &mut pending => break done.expect("the login task finishes"),
                    _ = tokio::time::sleep(Duration::from_millis(1)) => ticks += 1,
                }
            };
            assert_eq!(status, StatusCode::OK, "{body}");
            best_ticks = best_ticks.max(ticks);
        }

        let needed = (argon.as_millis() / 4) as u32;
        assert!(
            best_ticks >= needed,
            "the runtime served {best_ticks} timer tick(s) while a login was in flight, but one \
             Argon2id verification of {argon:?} leaves room for at least {needed}: the password was \
             verified on the async thread"
        );
    }

    #[tokio::test]
    async fn login_rejects_a_wrong_password_without_issuing_a_cookie() {
        let h = harness().await;
        let (status, headers, body) = login(&h, "not-the-password").await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(headers.get(header::SET_COOKIE).is_none());
        assert_eq!(body["error"], json!("invalid_credentials"));
    }

    #[tokio::test]
    async fn login_is_rate_limited_after_the_failure_threshold() {
        let h = harness().await;
        let threshold = AuthConfig::default().login_failure_threshold;

        for attempt in 1..=threshold {
            let (status, _headers, body) = login(&h, "bad-password").await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "attempt {attempt} should be a credential rejection: {body}"
            );
        }

        // The correct password is refused while the window is saturated.
        let (status, headers, body) = login(&h, PASSWORD).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["error"], json!("too_many_requests"));
        assert!(
            headers.get(header::RETRY_AFTER).is_some(),
            "429 must tell the client when to retry"
        );
        assert!(headers.get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn a_rate_limited_username_does_not_lock_out_another_user() {
        let h = harness().await;
        h.state
            .db
            .create_user("observer", &hash_password(PASSWORD).expect("hash"), 0)
            .await
            .expect("second user");
        let threshold = AuthConfig::default().login_failure_threshold;

        for _ in 0..threshold {
            let (status, _headers, _body) = login(&h, "bad-password").await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, _headers, _body) = login(&h, PASSWORD).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

        // A different account, with no failures of its own, still logs in.
        let (status, _headers, body) = login_from(&h, "observer", PASSWORD, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn the_limiter_counts_each_peer_address_separately() {
        let h = harness().await;
        let threshold = AuthConfig::default().login_failure_threshold;
        let (sprayer, victim) = ("203.0.113.7:5000", "198.51.100.9:5000");

        // One address sprays distinct usernames, saturating the address axis only.
        for attempt in 0..threshold {
            let (status, _headers, _body) = login_from(
                &h,
                &format!("ghost-{attempt}"),
                "bad-password",
                Some(sprayer),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        let (status, _headers, body) = login_from(&h, USERNAME, PASSWORD, Some(sprayer)).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "the spraying address must be locked out: {body}"
        );

        let (status, _headers, body) = login_from(&h, USERNAME, PASSWORD, Some(victim)).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "another address must still log in: {body}"
        );
    }

    /// Both of the window's structures are bounded, and a *successful* login leaves no trace in
    /// either of them.
    ///
    /// This is the regression the eviction index had: `reserve` added a key name to the order every
    /// time a key was absent from the counters, and `clear_failures` removed the counters only — so
    /// every successful login left two names behind for ever, and the documented memory cap held for
    /// one of the two maps only.
    #[tokio::test]
    async fn the_failure_window_holds_its_cap_across_successes_and_failures() {
        const CAPACITY: usize = 4;
        let h = harness_with(AuthConfig {
            login_failure_capacity: CAPACITY,
            ..AuthConfig::default()
        })
        .await;

        // Ten logins are enough to expose the leak: the old bookkeeping left two names behind per
        // success, so the eviction index would already be five times its capacity here.
        for attempt in 0..10 {
            let (status, _headers, body) = login(&h, PASSWORD).await;
            assert_eq!(status, StatusCode::OK, "login {attempt}: {body}");
        }
        assert_eq!(
            h.state.auth.window_sizes(),
            (0, 0),
            "a successful login must leave neither a counter nor an eviction-index entry"
        );

        // Failures from distinct clients fill both structures — a real attempt holds two keys, its
        // username and its address — so the cap has to be enforced on the indexed side as well.
        for attempt in 0..12u16 {
            let peer = format!("203.0.113.{}:5000", attempt + 1);
            let (status, _headers, body) =
                login_from(&h, &format!("ghost-{attempt}"), "bad-password", Some(&peer)).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "attempt {attempt}: {body}"
            );
        }
        let (keys, index) = h.state.auth.window_sizes();
        assert_eq!(
            keys, index,
            "the counters and the eviction index must describe the same key set"
        );
        assert!(
            keys <= CAPACITY,
            "the window holds at most {CAPACITY} keys, not {keys}"
        );
        assert!(
            index <= CAPACITY,
            "and its eviction index is bounded by the same cap, not {index}"
        );
    }

    /// The failure window is keyed by `(username, client address)` and both axes are
    /// attacker-controlled, so it is bounded: the oldest key is evicted rather than letting a spray of
    /// usernames grow the limiter without limit.
    ///
    /// Every attempt here carries a real peer address, because that is the configuration a Hub runs:
    /// [`login_keys`] then records *two* keys per attempt, the username and the shared `ip:` bucket,
    /// and the capacity has to bound both. Without a peer there is only one key per attempt, which
    /// would let the eviction claim pass without ever exercising the shared bucket.
    #[tokio::test]
    async fn the_failure_window_is_bounded_and_evicts_the_oldest_key() {
        const THRESHOLD: u32 = 2;
        const CAPACITY: usize = 4;
        let h = harness_with(AuthConfig {
            login_failure_threshold: THRESHOLD,
            login_failure_capacity: CAPACITY,
            ..AuthConfig::default()
        })
        .await;
        let (client_a, client_b, client_c) = (
            "203.0.113.10:5000",
            "203.0.113.11:5000",
            "203.0.113.12:5000",
        );

        for _ in 0..THRESHOLD {
            let (status, _headers, body) =
                login_from(&h, "ghost-a", "bad-password", Some(client_a)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        }
        let (status, _headers, body) =
            login_from(&h, "ghost-a", "bad-password", Some(client_a)).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "both of that client's keys are saturated: {body}"
        );
        // The address bucket is a key of its own: a *fresh* username from the same client is refused
        // without ever being recorded, which is the axis a no-peer harness cannot exercise.
        let (status, _headers, body) =
            login_from(&h, "ghost-z", "bad-password", Some(client_a)).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "one saturated address cannot be used to spray usernames: {body}"
        );

        // Two more clients fill the window past its capacity (each contributes two keys), which
        // evicts the oldest pair — `ghost-a` and its address.
        for (ghost, client) in [("ghost-b", client_b), ("ghost-c", client_c)] {
            let (status, _headers, body) =
                login_from(&h, ghost, "bad-password", Some(client)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        }
        let (keys, index) = h.state.auth.window_sizes();
        assert_eq!(keys, index, "the counters and the index stay in step");
        assert!(
            keys <= CAPACITY,
            "the window holds {keys} keys of {CAPACITY}"
        );

        let (status, _headers, body) =
            login_from(&h, "ghost-a", "bad-password", Some(client_a)).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the evicted pair starts over instead of being locked out for the window's lifetime: \
             {body}"
        );
    }

    /// Checking the window and recording the failure used to be two separate lock acquisitions with
    /// an `await` between them, so a burst of parallel attempts all passed the check before any of
    /// them recorded one. The attempt is now reserved *before* the password is verified, which caps
    /// how many attempts can ever reach Argon2id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_burst_of_failed_logins_cannot_outrun_the_limiter() {
        const THRESHOLD: u32 = 3;
        const ATTEMPTS: i32 = 12;
        let h = harness_with(AuthConfig {
            login_failure_threshold: THRESHOLD,
            ..AuthConfig::default()
        })
        .await;

        let mut attempts = Vec::new();
        for _ in 0..ATTEMPTS {
            let app = h.app.clone();
            attempts.push(tokio::spawn(async move {
                send(
                    &app,
                    json_request(
                        "POST",
                        "/api/v1/auth/login",
                        &json!({ "username": USERNAME, "password": "bad-password" }),
                    ),
                )
                .await
                .0
            }));
        }
        let mut rejected = 0;
        let mut verified = 0;
        for attempt in attempts {
            match attempt.await.expect("the login attempt finishes") {
                StatusCode::UNAUTHORIZED => verified += 1,
                StatusCode::TOO_MANY_REQUESTS => rejected += 1,
                other => panic!("unexpected status {other}"),
            }
        }

        assert_eq!(
            verified, THRESHOLD as i32,
            "exactly the threshold's worth of attempts may reach the password check"
        );
        assert_eq!(
            rejected,
            ATTEMPTS - THRESHOLD as i32,
            "every other attempt is refused up front"
        );
    }

    /// A panic while the limiter's mutex is held poisons it. The login route must survive that: a
    /// poisoned lock is an outage of the *rate limiter*, not of the Hub.
    #[tokio::test]
    async fn a_poisoned_rate_limiter_does_not_take_the_login_route_down() {
        let h = harness().await;
        let auth = Arc::clone(&h.state.auth);
        let poisoned = std::thread::spawn(move || {
            let _held = auth
                .failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            panic!("poison the rate limiter");
        })
        .join();
        assert!(poisoned.is_err(), "the helper thread must poison the lock");

        let (status, _headers, body) = login(&h, PASSWORD).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a poisoned limiter must not fail the whole login route: {body}"
        );
    }

    /// `web_sessions` only ever grows: a session row outlives the cookie it was issued for, so a
    /// successful login sweeps the ones that can no longer authenticate.
    #[tokio::test]
    async fn a_login_prunes_the_sessions_that_already_expired() {
        let h = harness().await;
        let user = h
            .state
            .db
            .user_by_username(USERNAME)
            .await
            .expect("lookup")
            .expect("the commander exists");
        let now = crate::now_ms();
        for (hash, expires_at_ms) in [("stale-1", now - 1), ("live-1", now + 60_000)] {
            h.state
                .db
                .insert_session(NewSession {
                    session_id_sha256: hash,
                    user_id: &user.user_id,
                    csrf_token: "csrf",
                    expires_at_ms,
                    created_at_ms: now,
                })
                .await
                .expect("seed a session");
        }

        let (status, _headers, body) = login(&h, PASSWORD).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        assert_eq!(
            h.state.db.session_count().await.expect("count"),
            2,
            "the expired row is swept and the live one plus the new session remain"
        );
        assert!(
            h.state
                .db
                .session_by_hash("live-1", now)
                .await
                .expect("lookup")
                .is_some(),
            "a session that can still authenticate is never pruned"
        );
        assert!(h
            .state
            .db
            .session_by_hash("stale-1", now)
            .await
            .expect("lookup")
            .is_none());
    }

    /// Behind a reverse proxy the *rightmost* `X-Forwarded-For` entry is the one the trusted proxy
    /// appended — the address it actually saw. Everything to its left was written by the client and
    /// is trivially spoofable, so reading it would let an attacker pick their own limiter bucket.
    #[tokio::test]
    async fn a_trusted_proxy_counts_the_rightmost_forwarded_hop() {
        let h = harness_with(AuthConfig {
            login_failure_threshold: 2,
            client_address_source: ClientAddressSource::TrustedProxy,
            ..AuthConfig::default()
        })
        .await;

        // The proxy appends the real peer; the client-supplied prefix is a decoy. `proxy` is the
        // proxy's own address, which real traffic always carries.
        let proxy = "10.0.0.1:443";
        let (status, _headers, body) =
            login_forwarded(&h, "ghost-a", "bad-password", "1.2.3.4, 203.0.113.7", proxy).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, _headers, body) =
            login_forwarded(&h, "ghost-b", "bad-password", "203.0.113.7", proxy).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        let (status, _headers, body) =
            login_forwarded(&h, USERNAME, PASSWORD, "9.9.9.9, 203.0.113.7", proxy).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "both attempts counted against the rightmost hop, so a fresh decoy prefix cannot \
             escape the limit: {body}"
        );

        // A genuinely different client address is still served.
        let (status, _headers, body) =
            login_forwarded(&h, USERNAME, PASSWORD, "198.51.100.9", proxy).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// `last_seen_at_ms` is a write, and every poll would otherwise take SQLite's single write lock to
    /// record a timestamp nothing reads at that resolution.
    #[tokio::test]
    async fn worker_liveness_writes_are_throttled() {
        let h = harness().await;
        let (worker_id, node_token) = issue_worker_token(&h, "work-wsl-01").await;
        let stored = || {
            let db = h.state.db.clone();
            let worker_id = worker_id.clone();
            async move {
                db.worker_by_id(&worker_id)
                    .await
                    .expect("lookup")
                    .expect("the worker exists")
                    .last_seen_at_ms
                    .expect("the worker has connected")
            }
        };

        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &node_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let first = stored().await;

        // Rewind the recorded liveness to inside the throttle window: the next request must not write.
        let inside = first - WORKER_LIVENESS_THROTTLE_MS / 2;
        h.state
            .db
            .touch_worker(&worker_id, inside)
            .await
            .expect("rewind");
        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &node_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            stored().await,
            inside,
            "a poll inside the throttle window must not rewrite `workers.last_seen_at_ms`"
        );

        // Once the recorded value is older than the throttle, the write happens again.
        let stale = first - WORKER_LIVENESS_THROTTLE_MS - 1;
        h.state
            .db
            .touch_worker(&worker_id, stale)
            .await
            .expect("age the liveness");
        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &node_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            stored().await > stale,
            "a stale liveness must be refreshed by the next authenticated request"
        );
    }

    #[tokio::test]
    async fn a_request_without_a_session_cookie_is_unauthorized() {
        let h = harness().await;
        let (status, _headers, body) =
            send(&h.app, empty_request("GET", "/api/v1/auth/session")).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], json!("unauthenticated"));
    }

    #[tokio::test]
    async fn a_session_that_expired_is_unauthorized() {
        let h = harness_with(AuthConfig {
            session_ttl_ms: 0,
            ..AuthConfig::default()
        })
        .await;
        let (cookie, _csrf) = authenticated(&h).await;

        let (status, _headers, _body) = send(
            &h.app,
            with_session(empty_request("GET", "/api/v1/auth/session"), &cookie),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn mutating_web_requests_require_the_matching_csrf_token() {
        let h = harness().await;
        let (cookie, csrf) = authenticated(&h).await;
        let body = json!({ "name": "work-wsl-01" });

        let without = with_session(
            json_request("POST", "/api/v1/admin/worker-tokens", &body),
            &cookie,
        );
        let (status, _headers, response) = send(&h.app, without).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "missing CSRF: {response}");

        let wrong = with_csrf(
            with_session(
                json_request("POST", "/api/v1/admin/worker-tokens", &body),
                &cookie,
            ),
            "not-the-token",
        );
        let (status, _headers, response) = send(&h.app, wrong).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "wrong CSRF: {response}");

        let correct = with_csrf(
            with_session(
                json_request("POST", "/api/v1/admin/worker-tokens", &body),
                &cookie,
            ),
            &csrf,
        );
        let (status, _headers, response) = send(&h.app, correct).await;
        assert_eq!(status, StatusCode::CREATED, "correct CSRF: {response}");
    }

    #[tokio::test]
    async fn issuing_a_worker_token_returns_the_plaintext_once() {
        let h = harness().await;
        let (worker_id, node_token) = issue_worker_token(&h, "work-wsl-01").await;
        assert!(
            node_token.starts_with("node_") && node_token.len() >= 64,
            "node token must carry real entropy: {node_token}"
        );

        // A freshly issued token must not claim the workstation is already connected.
        let (cookie, _csrf) = authenticated(&h).await;
        let (status, _headers, list) = send(
            &h.app,
            with_session(empty_request("GET", "/api/v1/admin/worker-tokens"), &cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["workers"][0]["worker_id"], json!(worker_id));
        assert_eq!(list["workers"][0]["status"], json!("active"));
        assert!(
            list["workers"][0]["last_seen_at_ms"].is_null(),
            "an unconnected worker must report no liveness: {list}"
        );

        let (status, _headers, identity) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &node_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{identity}");
        assert_eq!(identity["worker_id"], json!(worker_id));

        let (status, _headers, list) = send(
            &h.app,
            with_session(empty_request("GET", "/api/v1/admin/worker-tokens"), &cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(
            list["workers"][0]["last_seen_at_ms"].is_number(),
            "an authenticated worker must report liveness: {list}"
        );
    }

    #[tokio::test]
    async fn only_the_node_token_hash_is_persisted() {
        let h = harness().await;
        let (worker_id, node_token) = issue_worker_token(&h, "work-wsl-01").await;

        let workers = h.state.db.workers().await.expect("list workers");
        let stored = workers
            .iter()
            .find(|worker| worker.worker_id == worker_id)
            .expect("stored worker");
        assert_eq!(stored.token_sha256, db::sha256_hex(&node_token));
        assert_ne!(stored.token_sha256, node_token);
        assert!(
            !format!("{stored:?}").contains(&node_token),
            "the plaintext token must not appear in the stored worker row"
        );
    }

    #[tokio::test]
    async fn a_revoked_token_is_rejected_and_the_name_can_be_issued_again() {
        let h = harness().await;
        let (first_worker, first_token) = issue_worker_token(&h, "work-wsl-01").await;
        let (cookie, csrf) = authenticated(&h).await;

        let revoke = with_csrf(
            with_session(
                empty_request(
                    "DELETE",
                    &format!("/api/v1/admin/worker-tokens/{first_worker}"),
                ),
                &cookie,
            ),
            &csrf,
        );
        let (status, _headers, body) = send(&h.app, revoke).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["worker_id"], json!(first_worker));

        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &first_token),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        // Rotation: the same workstation name gets a fresh token after revocation.
        let (second_worker, second_token) = issue_worker_token(&h, "work-wsl-01").await;
        assert_ne!(second_worker, first_worker);
        assert_ne!(second_token, first_token);
        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &second_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["worker_id"], json!(second_worker));

        // Both rows stay visible to the console: one revoked, one active.
        let (status, _headers, list) = send(
            &h.app,
            with_session(empty_request("GET", "/api/v1/admin/worker-tokens"), &cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let named: Vec<&Value> = list["workers"]
            .as_array()
            .expect("workers array")
            .iter()
            .filter(|worker| worker["name"] == json!("work-wsl-01"))
            .collect();
        assert_eq!(named.len(), 2, "{list}");
        assert!(named
            .iter()
            .any(|worker| worker["status"] == json!("active")));
        assert!(named
            .iter()
            .any(|worker| worker["status"] == json!("revoked")));
    }

    #[tokio::test]
    async fn issuing_a_second_token_for_a_live_worker_name_conflicts() {
        let h = harness().await;
        let (cookie, csrf) = authenticated(&h).await;
        let _ = issue_worker_token(&h, "work-wsl-01").await;

        let request = with_csrf(
            with_session(
                json_request(
                    "POST",
                    "/api/v1/admin/worker-tokens",
                    &json!({ "name": "work-wsl-01" }),
                ),
                &cookie,
            ),
            &csrf,
        );
        let (status, _headers, body) = send(&h.app, request).await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], json!("worker_name_taken"));
    }

    #[tokio::test]
    async fn revoking_an_unknown_worker_is_not_found() {
        let h = harness().await;
        let (cookie, csrf) = authenticated(&h).await;

        let revoke = with_csrf(
            with_session(
                empty_request("DELETE", "/api/v1/admin/worker-tokens/worker_missing"),
                &cookie,
            ),
            &csrf,
        );
        let (status, _headers, _body) = send(&h.app, revoke).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn revoking_twice_is_idempotent() {
        let h = harness().await;
        let (worker_id, _token) = issue_worker_token(&h, "work-wsl-01").await;
        let (cookie, csrf) = authenticated(&h).await;
        let uri = format!("/api/v1/admin/worker-tokens/{worker_id}");

        let first = with_csrf(with_session(empty_request("DELETE", &uri), &cookie), &csrf);
        let (status, _headers, first_body) = send(&h.app, first).await;
        assert_eq!(status, StatusCode::OK, "{first_body}");

        let second = with_csrf(with_session(empty_request("DELETE", &uri), &cookie), &csrf);
        let (status, _headers, second_body) = send(&h.app, second).await;
        assert_eq!(status, StatusCode::OK, "{second_body}");
        assert_eq!(second_body["revoked_at_ms"], first_body["revoked_at_ms"]);
    }

    #[tokio::test]
    async fn a_web_session_cookie_is_rejected_on_the_worker_domain() {
        let h = harness().await;
        let (cookie, _csrf) = authenticated(&h).await;

        let (status, _headers, body) = send(
            &h.app,
            with_session(empty_request("GET", "/api/v1/worker/identity"), &cookie),
        )
        .await;

        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a browser session must never open the worker domain: {body}"
        );
    }

    #[tokio::test]
    async fn a_worker_node_token_is_rejected_on_web_routes() {
        let h = harness().await;
        let (_worker_id, node_token) = issue_worker_token(&h, "work-wsl-01").await;

        for uri in ["/api/v1/admin/worker-tokens", "/api/v1/auth/session"] {
            let (status, _headers, body) = send(&h.app, worker_request(uri, &node_token)).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "worker token must not authenticate `{uri}`: {body}"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_node_token_is_rejected_on_the_worker_domain() {
        let h = harness().await;
        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", "node_not_a_real_token"),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    #[tokio::test]
    async fn logout_deletes_the_session_immediately() {
        let h = harness().await;
        let (cookie, csrf) = authenticated(&h).await;

        let logout = with_csrf(
            with_session(empty_request("POST", "/api/v1/auth/logout"), &cookie),
            &csrf,
        );
        let (status, headers, body) = send(&h.app, logout).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let cleared = headers
            .get(header::SET_COOKIE)
            .expect("set-cookie")
            .to_str()
            .expect("ascii");
        assert!(cleared.contains("Max-Age=0"), "{cleared}");

        let (status, _headers, _body) = send(
            &h.app,
            with_session(empty_request("GET", "/api/v1/auth/session"), &cookie),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn internal_errors_do_not_leak_storage_details() {
        let response = ApiError::internal("UNIQUE constraint failed: workers.name").into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        let body = String::from_utf8(bytes.to_vec()).expect("utf8");

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.contains("internal server error"), "{body}");
        assert!(
            !body.contains("workers.name") && !body.contains("UNIQUE"),
            "storage detail must stay server-side: {body}"
        );
    }
}
