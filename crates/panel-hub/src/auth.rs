//! Three-domain authentication and authorization for `panel-hub`.
//!
//! The Hub fronts three physically separate credential domains (`docs/architecture.md` §5):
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
//! an `Authorization` header and [`require_worker_node`] never reads a cookie, so a valid
//! credential from one domain can never satisfy the other (`GLOSSARY.md` §5).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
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

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

/// Domain A policy: cookie shape, session lifetime and brute-force limits.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// Name of the session cookie.
    pub session_cookie_name: String,
    /// Absolute session lifetime in milliseconds.
    pub session_ttl_ms: i64,
    /// Failed logins tolerated per `(username, client ip)` inside one window before `429`.
    pub login_failure_threshold: u32,
    /// Sliding window the failure counter is measured over, in milliseconds.
    pub login_failure_window_ms: i64,
    /// Emit the `Secure` cookie attribute. Off only for a plain-HTTP local development Hub.
    pub secure_cookie: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session_cookie_name: "panel_session".to_string(),
            session_ttl_ms: 12 * 60 * 60 * 1_000,
            login_failure_threshold: 5,
            login_failure_window_ms: 15 * 60 * 1_000,
            secure_cookie: true,
        }
    }
}

/// The sliding-window login-failure counter shared by all requests.
#[derive(Debug)]
struct FailureWindow {
    window_ms: i64,
    threshold: u32,
    entries: HashMap<String, VecDeque<i64>>,
}

impl FailureWindow {
    fn new(window_ms: i64, threshold: u32) -> Self {
        Self {
            window_ms,
            threshold,
            entries: HashMap::new(),
        }
    }

    /// Drop timestamps that fell out of the window, then forget empty keys.
    fn prune(&mut self, now_ms: i64) {
        let window_ms = self.window_ms;
        self.entries.retain(|_, stamps| {
            while stamps
                .front()
                .is_some_and(|stamp| now_ms - *stamp >= window_ms)
            {
                stamps.pop_front();
            }
            !stamps.is_empty()
        });
    }

    /// Milliseconds until `key` may try again, when it is currently locked out.
    fn retry_after_ms(&mut self, key: &str, now_ms: i64) -> Option<i64> {
        self.prune(now_ms);
        let stamps = self.entries.get(key)?;
        if stamps.len() < self.threshold as usize {
            return None;
        }
        let oldest = *stamps.front()?;
        Some((oldest + self.window_ms - now_ms).max(1))
    }

    fn record(&mut self, key: &str, now_ms: i64) {
        self.prune(now_ms);
        self.entries
            .entry(key.to_string())
            .or_default()
            .push_back(now_ms);
    }

    fn clear(&mut self, key: &str) {
        self.entries.remove(key);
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
            )),
            config,
        }
    }

    /// The active policy.
    pub fn config(&self) -> &AuthConfig {
        &self.config
    }

    /// Milliseconds the caller must wait, when any of `keys` is locked out.
    fn lockout_ms(&self, keys: &[String], now_ms: i64) -> Option<i64> {
        let mut window = self.failures.lock().expect("rate limiter poisoned");
        keys.iter()
            .filter_map(|key| window.retry_after_ms(key, now_ms))
            .max()
    }

    fn record_failure(&self, keys: &[String], now_ms: i64) {
        let mut window = self.failures.lock().expect("rate limiter poisoned");
        for key in keys {
            window.record(key, now_ms);
        }
    }

    fn clear_failures(&self, keys: &[String]) {
        let mut window = self.failures.lock().expect("rate limiter poisoned");
        for key in keys {
            window.clear(key);
        }
    }

    /// The `Set-Cookie` value that installs a session token for `max_age_seconds`.
    fn session_cookie(&self, token: &str, max_age_seconds: i64) -> String {
        let mut value = format!(
            "{}={token}; Path=/; Max-Age={max_age_seconds}; HttpOnly; SameSite=Lax",
            self.config.session_cookie_name
        );
        if self.config.secure_cookie {
            value.push_str("; Secure");
        }
        value
    }

    /// The `Set-Cookie` value that removes the session cookie from the browser.
    fn cleared_session_cookie(&self) -> String {
        format!(
            "{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax{}",
            self.config.session_cookie_name,
            if self.config.secure_cookie {
                "; Secure"
            } else {
                ""
            }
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
    /// Liveness timestamp recorded by this very request.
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

// ---------------------------------------------------------------------------
// Error responses
// ---------------------------------------------------------------------------

/// A JSON error with a stable machine-readable `error` code.
#[derive(Debug)]
pub enum ApiError {
    /// `401`: no session, no bearer token, or an expired/revoked credential.
    Unauthorized {
        /// Stable error code.
        code: &'static str,
        /// Human explanation.
        message: &'static str,
    },
    /// `403`: the credential is valid but this request may not use it.
    Forbidden {
        /// Stable error code.
        code: &'static str,
        /// Human explanation.
        message: &'static str,
    },
    /// `404`: the addressed resource does not exist.
    NotFound {
        /// Stable error code.
        code: &'static str,
        /// Human explanation.
        message: &'static str,
    },
    /// `429`: the login failure window is saturated.
    TooManyRequests {
        /// Whole seconds the client should wait.
        retry_after_seconds: i64,
    },
    /// `400`: the request body is unusable.
    BadRequest {
        /// Stable error code.
        code: &'static str,
        /// Human explanation.
        message: &'static str,
    },
    /// `500`: storage or crypto failure.
    Internal(String),
}

impl ApiError {
    /// `401 unauthenticated`.
    pub fn unauthenticated() -> Self {
        Self::Unauthorized {
            code: "unauthenticated",
            message: "a valid Web session or Worker Node Token is required",
        }
    }

    /// `401 invalid_credentials`.
    pub fn invalid_credentials() -> Self {
        Self::Unauthorized {
            code: "invalid_credentials",
            message: "username or password is incorrect",
        }
    }

    /// `403` for a mutating request whose CSRF token is missing or wrong.
    pub fn csrf_rejected() -> Self {
        Self::Forbidden {
            code: "csrf_token_invalid",
            message: "missing or mismatched X-CSRF-Token header",
        }
    }

    /// `404` for an unknown `worker_id`.
    pub fn unknown_worker() -> Self {
        Self::NotFound {
            code: "worker_not_found",
            message: "no worker is registered under that id",
        }
    }

    /// `400` for an unusable worker name.
    pub fn invalid_worker_name() -> Self {
        Self::BadRequest {
            code: "invalid_worker_name",
            message: "worker name must be 1-128 non-blank characters",
        }
    }

    /// `500` wrapping a storage error.
    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self::Internal(err.to_string())
    }

    fn parts(&self) -> (StatusCode, &'static str, String) {
        match self {
            Self::Unauthorized { code, message } => {
                (StatusCode::UNAUTHORIZED, code, (*message).to_string())
            }
            Self::Forbidden { code, message } => {
                (StatusCode::FORBIDDEN, code, (*message).to_string())
            }
            Self::NotFound { code, message } => {
                (StatusCode::NOT_FOUND, code, (*message).to_string())
            }
            Self::TooManyRequests { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_requests",
                "too many failed login attempts; retry later".to_string(),
            ),
            Self::BadRequest { code, message } => {
                (StatusCode::BAD_REQUEST, code, (*message).to_string())
            }
            Self::Internal(message) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                message.clone(),
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = self.parts();
        let mut response =
            (status, Json(json!({ "error": code, "message": message }))).into_response();
        if let Self::TooManyRequests {
            retry_after_seconds,
        } = self
        {
            if let Ok(value) = header::HeaderValue::from_str(&retry_after_seconds.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        if status == StatusCode::UNAUTHORIZED {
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
    let Some(token) = session_cookie(request.headers(), &config.session_cookie_name) else {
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

    let seen_at_ms = now_ms();
    if let Err(err) = state.db.touch_worker(&worker.worker_id, seen_at_ms).await {
        return ApiError::internal(err).into_response();
    }

    request.extensions_mut().insert(WorkerNode {
        worker_id: worker.worker_id,
        name: worker.name,
        last_ack_seq_id: worker.last_ack_seq_id,
        last_seen_at_ms: Some(seen_at_ms),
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
fn session_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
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

/// Best-effort client IP for the login limiter: the proxy's `X-Forwarded-For` first hop when
/// present, otherwise a constant bucket.
///
/// A deployment behind Caddy/Nginx must rewrite `X-Forwarded-For` so this cannot be spoofed.
fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(|hop| hop.trim().to_string())
        .filter(|hop| !hop.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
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
    Json(body): Json<LoginRequest>,
) -> Response {
    let config = state.auth.config().clone();
    let now = now_ms();
    let keys = vec![
        format!("username:{}", body.username.to_lowercase()),
        format!("ip:{}", client_ip(&headers)),
    ];

    if let Some(retry_after_ms) = state.auth.lockout_ms(&keys, now) {
        return ApiError::TooManyRequests {
            retry_after_seconds: (retry_after_ms + 999) / 1_000,
        }
        .into_response();
    }

    let user = match state.db.user_by_username(&body.username).await {
        Ok(user) => user,
        Err(err) => return ApiError::internal(err).into_response(),
    };

    let verified = match &user {
        Some(user) => verify_password(&user.password_argon2id, &body.password),
        None => {
            // Spend the same Argon2id work for an unknown username.
            let _ = verify_password(dummy_password_hash(), &body.password);
            false
        }
    };

    let Some(user) = user.filter(|_| verified) else {
        state.auth.record_failure(&keys, now);
        return ApiError::invalid_credentials().into_response();
    };

    state.auth.clear_failures(&keys);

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
        .session_cookie(&session_token, config.session_ttl_ms / 1_000);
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
        state.auth.cleared_session_cookie(),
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
pub async fn issue_worker_token(
    State(state): State<AppState>,
    _session: WebSession,
    Json(body): Json<IssueWorkerTokenRequest>,
) -> Result<Response, ApiError> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 128 {
        return Err(ApiError::invalid_worker_name());
    }

    let issued_at_ms = now_ms();
    let node_token = format!(
        "{NODE_TOKEN_PREFIX}{}",
        random_hex(CREDENTIAL_ENTROPY_BYTES)
    );
    let worker_id = state
        .db
        .insert_worker(name, &db::sha256_hex(&node_token), issued_at_ms)
        .await
        .map_err(ApiError::internal)?;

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
    /// Last authenticated request, in Unix milliseconds.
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

    let existing = state
        .db
        .workers()
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .find(|worker| worker.worker_id == worker_id);
    match existing.and_then(|worker| worker.revoked_at_ms) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{router, AppState, Db};
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use axum::Router;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    const USERNAME: &str = "commander";
    const PASSWORD: &str = "correct-horse-battery-staple";

    struct Harness {
        _dir: tempfile::TempDir,
        state: AppState,
        app: Router,
    }

    async fn harness() -> Harness {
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
        let state = AppState::new(db, AuthConfig::default());
        let app = router(state.clone());
        Harness {
            _dir: dir,
            state,
            app,
        }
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

    async fn login(h: &Harness, password: &str) -> (StatusCode, HeaderMap, Value) {
        send(
            &h.app,
            json_request(
                "POST",
                "/api/v1/auth/login",
                &json!({ "username": USERNAME, "password": password }),
            ),
        )
        .await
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

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    fn worker_request(uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::AUTHORIZATION, bearer(token))
            .body(Body::empty())
            .expect("request")
    }

    async fn issue_worker_token(h: &Harness, name: &str) -> (String, String) {
        let (cookie, csrf) = authenticated(h).await;
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/admin/worker-tokens")
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", &csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": name }).to_string()))
            .expect("request");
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

        // Only the SHA-256 of the cookie token is durable; the plaintext is never a row key.
        let token = session_token(&headers);
        let db = &h.state.db;
        assert!(
            db.session_by_hash(&crate::db::sha256_hex(&token), crate::now_ms())
                .await
                .expect("lookup")
                .is_some(),
            "session must be persisted under the token hash"
        );
        assert!(
            db.session_by_hash(&token, crate::now_ms())
                .await
                .expect("lookup")
                .is_none(),
            "the plaintext session token must never be stored"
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
    async fn a_request_without_a_session_cookie_is_unauthorized() {
        let h = harness().await;
        let request = Request::builder()
            .method("GET")
            .uri("/api/v1/attention-inbox")
            .body(Body::empty())
            .expect("request");
        let (status, _headers, body) = send(&h.app, request).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], json!("unauthenticated"));
    }

    #[tokio::test]
    async fn an_expired_session_is_unauthorized() {
        let h = harness().await;
        let user = h
            .state
            .db
            .user_by_username(USERNAME)
            .await
            .expect("user lookup")
            .expect("user exists");
        h.state
            .db
            .insert_session(crate::db::NewSession {
                session_id_sha256: &crate::db::sha256_hex("expired-token"),
                user_id: &user.user_id,
                csrf_token: "csrf",
                expires_at_ms: crate::now_ms() - 1_000,
                created_at_ms: crate::now_ms() - 10_000,
            })
            .await
            .expect("insert session");

        let request = Request::builder()
            .method("GET")
            .uri("/api/v1/attention-inbox")
            .header(header::COOKIE, "panel_session=expired-token")
            .body(Body::empty())
            .expect("request");
        let (status, _headers, _body) = send(&h.app, request).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn mutating_web_requests_require_the_matching_csrf_token() {
        let h = harness().await;
        let (cookie, csrf) = authenticated(&h).await;

        let without = Request::builder()
            .method("POST")
            .uri("/api/v1/admin/worker-tokens")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": "work-wsl-01" }).to_string()))
            .expect("request");
        let (status, _headers, body) = send(&h.app, without).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "missing CSRF: {body}");

        let wrong = Request::builder()
            .method("POST")
            .uri("/api/v1/admin/worker-tokens")
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", "not-the-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": "work-wsl-01" }).to_string()))
            .expect("request");
        let (status, _headers, body) = send(&h.app, wrong).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "wrong CSRF: {body}");

        let with = Request::builder()
            .method("POST")
            .uri("/api/v1/admin/worker-tokens")
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", &csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": "work-wsl-01" }).to_string()))
            .expect("request");
        let (status, _headers, body) = send(&h.app, with).await;
        assert_eq!(status, StatusCode::CREATED, "correct CSRF: {body}");
    }

    #[tokio::test]
    async fn issuing_a_worker_token_returns_the_plaintext_once_and_stores_only_its_sha256() {
        let h = harness().await;
        let (worker_id, node_token) = issue_worker_token(&h, "work-wsl-01").await;

        assert!(
            node_token.len() >= 64,
            "node token must carry real entropy: {node_token}"
        );
        let workers = h.state.db.workers().await.expect("list workers");
        assert_eq!(workers.len(), 1);
        let stored = &workers[0];
        assert_eq!(stored.worker_id, worker_id);
        assert_eq!(stored.name, "work-wsl-01");
        assert_eq!(stored.status, "active");
        assert_eq!(stored.token_sha256, crate::db::sha256_hex(&node_token));
        assert_ne!(stored.token_sha256, node_token);
        assert!(
            !format!("{stored:?}").contains(&node_token),
            "the plaintext token must not appear anywhere in the stored worker row"
        );

        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &node_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["worker_id"], json!(worker_id));

        // A worker authentication records the liveness the token console shows.
        let touched = h.state.db.workers().await.expect("list workers");
        assert!(touched[0].last_seen_at_ms.is_some());
    }

    #[tokio::test]
    async fn revoking_a_worker_token_blocks_the_very_next_request() {
        let h = harness().await;
        let (worker_id, node_token) = issue_worker_token(&h, "work-wsl-01").await;
        let (cookie, csrf) = authenticated(&h).await;

        let revoke = Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/admin/worker-tokens/{worker_id}"))
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", &csrf)
            .body(Body::empty())
            .expect("request");
        let (status, _headers, body) = send(&h.app, revoke).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["worker_id"], json!(worker_id));

        let (status, _headers, body) = send(
            &h.app,
            worker_request("/api/v1/worker/identity", &node_token),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    #[tokio::test]
    async fn revoking_an_unknown_worker_is_not_found() {
        let h = harness().await;
        let (cookie, csrf) = authenticated(&h).await;

        let revoke = Request::builder()
            .method("DELETE")
            .uri("/api/v1/admin/worker-tokens/worker_missing")
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", &csrf)
            .body(Body::empty())
            .expect("request");
        let (status, _headers, _body) = send(&h.app, revoke).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_web_session_cookie_is_rejected_on_the_worker_domain() {
        let h = harness().await;
        let (cookie, _csrf) = authenticated(&h).await;

        let request = Request::builder()
            .method("GET")
            .uri("/api/v1/worker/identity")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .expect("request");
        let (status, _headers, body) = send(&h.app, request).await;

        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a browser session must never open the worker domain: {body}"
        );
    }

    #[tokio::test]
    async fn a_worker_node_token_is_rejected_on_web_admin_and_inbox_routes() {
        let h = harness().await;
        let (_worker_id, node_token) = issue_worker_token(&h, "work-wsl-01").await;

        for uri in ["/api/v1/attention-inbox", "/api/v1/admin/worker-tokens"] {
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

        let logout = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/logout")
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", &csrf)
            .body(Body::empty())
            .expect("request");
        let (status, _headers, body) = send(&h.app, logout).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let after = Request::builder()
            .method("GET")
            .uri("/api/v1/auth/session")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .expect("request");
        let (status, _headers, _body) = send(&h.app, after).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
