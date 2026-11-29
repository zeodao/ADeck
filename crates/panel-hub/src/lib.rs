//! `panel-hub` — the internet-facing control plane Hub.
//!
//! Module map (see `docs/specs/m2-panel-hub.md` §"Internal Architecture & Submodule Boundaries"):
//!
//! * [`db`] — SQLite WAL storage: schema plus typed row access.
//! * [`auth`] — the three credential domains: Web sessions (Argon2id + CSRF + rate limiting) and
//!   Worker `Node Token`s (SHA-256 digests with instant revocation).
//! * [`worker_gateway`] — the `25 s` long poll, the persistent `outbox_commands` delivery queue,
//!   `(worker_id, seq_id)` idempotent ingestion, and reconnect reconciliation.
//! * `workflow_engine` / `mcp_client` (M2-T3), and `attention_ranker` / `web_api` (M2-T4) build on
//!   [`router`] and [`AppState`]; [`router`] is the single composition point they extend.
//!
//! The HTTP surface is three disjoint islands — public login, the Web-session island, and the
//! Worker-token island — so a route cannot be added to a domain without naming that domain's
//! guard:
//!
//! | Route | Domain | Guard |
//! | :--- | :--- | :--- |
//! | `POST /api/v1/auth/login` | public | Argon2id + sliding-window failure limiter |
//! | `GET /api/v1/auth/session` | A (Web) | cookie; re-exposes the CSRF token after a reload |
//! | `POST /api/v1/auth/logout` | A (Web) | cookie + `X-CSRF-Token` |
//! | `POST /api/v1/admin/worker-tokens` | A (Web) | cookie + `X-CSRF-Token`; returns the token once |
//! | `GET /api/v1/admin/worker-tokens` | A (Web) | cookie; liveness for the token console |
//! | `DELETE /api/v1/admin/worker-tokens/{worker_id}` | A (Web) | cookie + `X-CSRF-Token`; instant revocation |
//! | `GET /api/v1/worker/identity` | B (Worker) | `Authorization: Bearer <node_token>` |
//! | `GET /api/v1/worker/poll` | B (Worker) | bearer; `25 s` long poll, `204` on the ceiling |
//! | `POST /api/v1/worker/events` | B (Worker) | bearer; idempotent by `(worker_id, seq_id)` |
//! | `POST /api/v1/worker/reconcile` | B (Worker) | bearer; `ReconcileSnapshot` → `ReconcileDirective` |
//!
//! Two notes on that surface. `GET /api/v1/worker/identity` is the Domain B probe the
//! cross-domain boundary is tested against; the three gateway routes beside it are
//! [`worker_gateway`]'s. The session, logout and worker-token list routes exist because
//! `panel-web` (M5-T1) owns only `packages/panel-web/**`: without a CSRF re-bootstrap, a logout and
//! a worker list it cannot implement its Auth/Tokens view. The Attention Inbox
//! (`/api/v1/attention-inbox`) and the workflow APIs arrive with M2-T3..T4, which extend
//! [`router`].

#![forbid(unsafe_code)]
// The ticket's lint bar, enforced in-source: clippy fails on any new warning whether or not the
// caller passes `-D warnings`.
#![deny(clippy::all)]

pub mod auth;
pub mod db;
pub mod worker_gateway;

pub use auth::{
    issue_worker_token, list_worker_tokens, login, logout, require_web_session,
    require_worker_node, revoke_worker_token, session_info, worker_identity, AuthConfig,
    AuthService, ClientAddressSource, LoginRequest, LoginResponse, WebSession, WorkerNode,
};
pub use db::{Db, DbError};
pub use worker_gateway::{
    clamp_timeout_secs, poll_commands, reconcile, session_binding, submit_events, EventsAccepted,
    GatewayError, PollQuery, SessionBinding, WorkerGateway, DEFAULT_POLL_TIMEOUT_SECS,
    LONG_POLL_CEILING_SECS,
};

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::routing::{delete, get, post};
use axum::{middleware, Router};

/// Shared state handed to every handler: the database, the authentication service, and the Worker
/// gateway that owns the outbox wake channels.
#[derive(Clone)]
pub struct AppState {
    /// Durable Hub state.
    pub db: Db,
    /// Session/CSRF/rate-limit policy and the sliding failure window.
    pub auth: Arc<AuthService>,
    /// Worker long-poll delivery, idempotent ingestion and reconcile. One per process, shared by
    /// every handler and by the modules that enqueue directives (M2-T3, M2-T4).
    pub gateway: Arc<WorkerGateway>,
}

impl AppState {
    /// Build the shared state for `db` under the given authentication policy.
    pub fn new(db: Db, config: AuthConfig) -> Self {
        Self {
            gateway: Arc::new(WorkerGateway::new(db.clone())),
            db,
            auth: Arc::new(AuthService::new(config)),
        }
    }
}

/// Current wall clock in Unix milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// `bytes` cryptographically random bytes, lower-case hex encoded.
///
/// Used for identifiers, session tokens and `Node Token`s; every one of them ends up stored only
/// as a SHA-256 digest.
pub fn random_hex(bytes: usize) -> String {
    use rand::RngCore;

    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    db::hex(&buf)
}

/// Everything the first-boot admin bootstrap can fail with.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// The database refused the user row.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The password could not be hashed.
    #[error(transparent)]
    Auth(#[from] auth::AuthError),
}

/// Seed the Commander account from operator-supplied credentials.
///
/// The password is hashed with Argon2id exactly once: a restart on an existing database returns
/// the existing `user_id` and leaves `users.password_argon2id` untouched, so a stale environment
/// variable can never silently reset a live credential.
pub async fn bootstrap_admin_user(
    db: &Db,
    username: &str,
    password: &str,
) -> Result<String, BootstrapError> {
    if let Some(existing) = db.user_by_username(username).await? {
        return Ok(existing.user_id);
    }
    let password_argon2id = auth::hash_password(password)?;
    Ok(db
        .ensure_user(username, &password_argon2id, now_ms())
        .await?)
}

/// Compose the Hub's HTTP router.
///
/// Three disjoint islands:
///
/// * `/api/v1/auth/login` is public.
/// * The Web-session island (`/api/v1/auth/*`, `/api/v1/admin/*`) is guarded by
///   [`auth::require_web_session`], which also enforces `X-CSRF-Token` on mutations.
/// * The Worker island (`/api/v1/worker/*`) is guarded by [`auth::require_worker_node`] and never
///   looks at cookies.
pub fn router(state: AppState) -> Router {
    let web = Router::new()
        .route("/api/v1/auth/session", get(session_info))
        .route("/api/v1/auth/logout", post(logout))
        .route(
            "/api/v1/admin/worker-tokens",
            post(issue_worker_token).get(list_worker_tokens),
        )
        .route(
            "/api/v1/admin/worker-tokens/{worker_id}",
            delete(revoke_worker_token),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_web_session,
        ));

    let worker = Router::new()
        .route("/api/v1/worker/identity", get(worker_identity))
        .route("/api/v1/worker/poll", get(poll_commands))
        .route("/api/v1/worker/events", post(submit_events))
        .route("/api/v1/worker/reconcile", post(reconcile))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_worker_node,
        ));

    let public = Router::new().route("/api/v1/auth/login", post(login));

    public.merge(web).merge(worker).with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bootstrapping_the_admin_stores_an_argon2id_hash_and_never_rewrites_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(dir.path().join("panel-hub.sqlite3"))
            .await
            .expect("open db");
        db.init().await.expect("init");

        bootstrap_admin_user(&db, "commander", "s3cret")
            .await
            .expect("bootstrap");
        let first = db
            .user_by_username("commander")
            .await
            .expect("lookup")
            .expect("user exists");
        assert!(
            first.password_argon2id.starts_with("$argon2id$"),
            "password must be stored as an Argon2id PHC string: {}",
            first.password_argon2id
        );
        assert!(auth::verify_password(&first.password_argon2id, "s3cret"));
        assert!(!auth::verify_password(&first.password_argon2id, "other"));

        // A restart with a different environment password must not rewrite the credential.
        bootstrap_admin_user(&db, "commander", "other-password")
            .await
            .expect("second bootstrap");
        let second = db
            .user_by_username("commander")
            .await
            .expect("lookup")
            .expect("user exists");
        assert_eq!(first, second);
    }
}
