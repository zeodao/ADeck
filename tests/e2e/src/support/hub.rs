//! The real `panel-hub` composition, served over real TLS.
//!
//! [`panel_hub::router`] is the Hub's whole HTTP surface, so this harness serves *that* router rather
//! than re-implementing any of it: SQLite WAL storage, the three credential domains, the `25 s` long
//! poll, idempotent ingestion, reconcile, the Stage 2 `BlindMcpClient`, the Stage 3 ticket scheduler
//! and the SSE fan-out are all the production ones. Two things are added on top:
//!
//! * TLS. `axum-server`'s rustls acceptor terminates the connection with a leaf signed by a
//!   throwaway CA, which is the certificate the Worker is told to trust — the "HTTPS with custom CA"
//!   leg of the ticket, and the reason the Commander's REST client below also loads the same CA.
//! * A tap on every Worker-island request, because the redlines are assertions about bytes that
//!   reached the Hub.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::middleware::from_fn_with_state;
use axum::Router;
use panel_hub::{
    bootstrap_admin_user, db, router, AppState, AuthConfig, BlindMcpClient, Db, SchedulerConfig,
    DEFAULT_TARGET_BRANCH,
};
use reqwest::Certificate;
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::support::certs;
use crate::support::tap::{tap_requests, Tap};

/// The Commander's login the harness bootstraps.
pub const ADMIN_USERNAME: &str = "commander";
/// The Commander's password the harness bootstraps.
pub const ADMIN_PASSWORD: &str = "e2e-commander-password";

/// A running Hub: its router served over TLS, its database, and the Worker credential it issued.
pub struct HubServer {
    /// The Hub's durable state, for assertions that read what was persisted.
    ///
    /// The suite's pinned Hub seam is the HTTP/SSE surface, so every *behavioural* assertion goes
    /// through `base_url` (or the tap). This handle is for the two facts the routes do not expose —
    /// registering the second Worker identity the verifier's `HubLink` needs
    /// (`scenario3_self_healing.rs`) and reading the persisted ticket rows — and for nothing else.
    pub db: Db,
    /// The Worker row this Hub knows.
    pub worker_id: String,
    /// The Worker `Node Token` in plaintext (the Hub itself stores only its digest).
    pub node_token: String,
    /// `https://localhost:<port>` — the direct endpoint the Commander and the suite talk to.
    pub base_url: String,
    /// The PEM file carrying the CA the Worker must trust.
    pub ca_cert_path: PathBuf,
    /// Every request the Hub received.
    pub tap: Tap,
    port: u16,
    handle: axum_server::Handle<SocketAddr>,
    accept: JoinHandle<()>,
}

impl HubServer {
    /// Boot the Hub against `db_path`, attach the Stage 2 engine, and serve it over TLS.
    pub async fn boot(
        ca_dir: &Path,
        db_path: PathBuf,
        worker_name: &str,
        node_token: &str,
        mcp_url: &str,
        mcp_token: &str,
    ) -> Self {
        let db = Db::open(&db_path).await.expect("open the Hub database");
        db.init().await.expect("initialise the Hub schema");
        bootstrap_admin_user(&db, ADMIN_USERNAME, ADMIN_PASSWORD)
            .await
            .expect("bootstrap the Commander account");
        let worker_id = db
            .insert_worker(worker_name, &db::sha256_hex(node_token))
            .await
            .expect("register the Worker");

        let state = AppState::new(db.clone(), AuthConfig::default())
            .with_scheduler_config(SchedulerConfig {
                target_branch: DEFAULT_TARGET_BRANCH.to_string(),
                max_verify_retries: 3,
            })
            .with_stage2_engine(BlindMcpClient::new(mcp_url, mcp_token));

        let tap = Tap::new();
        let app: Router = router(state.clone())
            .layer(from_fn_with_state(tap.clone(), tap_requests))
            .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024));

        let minted = certs::mint();
        let ca_cert_path = ca_dir.join("panel-e2e-root-ca.pem");
        std::fs::write(&ca_cert_path, &minted.ca_pem).expect("write the CA file");

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind the Hub");
        let port = listener.local_addr().expect("Hub addr").port();
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
            minted.server_cert_pem.into_bytes(),
            minted.server_key_pem.into_bytes(),
        )
        .await
        .expect("build the Hub TLS config");
        let handle = axum_server::Handle::<SocketAddr>::new();
        let server = axum_server::tls_rustls::from_tcp_rustls(listener, tls)
            .expect("serve the Hub over TLS")
            .handle(handle.clone());
        let accept = tokio::spawn(async move {
            let _ = server.serve(app.into_make_service()).await;
        });

        Self {
            db,
            worker_id,
            node_token: node_token.to_string(),
            base_url: format!("https://localhost:{port}"),
            ca_cert_path,
            tap,
            port,
            handle,
            accept,
        }
    }

    /// The loopback port the TLS listener bound, so a gateway can forward to it.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// A logged-in Commander REST client over the same TLS endpoint `panel-web` would use.
    pub async fn commander(&self) -> CommanderClient {
        CommanderClient::login(self).await
    }
}

impl Drop for HubServer {
    fn drop(&mut self) {
        self.handle.shutdown();
        self.accept.abort();
    }
}

/// A Worker-island client: the same TLS endpoint and CA the daemon uses, authenticated by the
/// `Node Token` in an `Authorization: Bearer` header.
pub struct WorkerClient {
    client: reqwest::Client,
    base_url: String,
    node_token: String,
}

impl WorkerClient {
    /// A client for `hub` presenting `node_token`.
    pub fn new(hub: &HubServer) -> Self {
        let ca_pem = std::fs::read(&hub.ca_cert_path).expect("read the CA");
        let client = reqwest::Client::builder()
            .add_root_certificate(Certificate::from_pem(&ca_pem).expect("parse the CA"))
            .build()
            .expect("build the Worker REST client");
        Self {
            client,
            base_url: hub.base_url.clone(),
            node_token: hub.node_token.clone(),
        }
    }

    /// `POST path` as the Worker.
    pub async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(&self.node_token)
            .json(&body)
            .send()
            .await
            .expect("the Hub answers the Worker island");
        read(response).await
    }
}

/// The console's REST client: login, cookie, CSRF header — the same three steps `panel-web` performs,
/// over the same TLS endpoint, so a decision asserted here is one the console could have made.
pub struct CommanderClient {
    client: reqwest::Client,
    base_url: String,
    cookie: String,
    csrf: String,
}

impl CommanderClient {
    /// Log in as the bootstrapped Commander and keep the session cookie and CSRF token.
    pub async fn login(hub: &HubServer) -> Self {
        let ca_pem = std::fs::read(&hub.ca_cert_path).expect("read the CA");
        let client = reqwest::Client::builder()
            .add_root_certificate(Certificate::from_pem(&ca_pem).expect("parse the CA"))
            .build()
            .expect("build the REST client");

        let response = client
            .post(format!("{}/api/v1/auth/login", hub.base_url))
            .json(&serde_json::json!({
                "username": ADMIN_USERNAME,
                "password": ADMIN_PASSWORD,
            }))
            .send()
            .await
            .expect("the login route answers");
        assert_eq!(
            response.status(),
            200,
            "the Commander must be able to log in"
        );
        let cookie = response
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|value| value.split(';').next().map(str::to_string))
            .expect("the login response sets a session cookie");
        let body: Value = response.json().await.expect("login answers JSON");
        let csrf = body["csrf_token"]
            .as_str()
            .expect("login answers a CSRF token")
            .to_string();

        Self {
            client,
            base_url: hub.base_url.clone(),
            cookie,
            csrf,
        }
    }

    /// `GET path` with the session cookie.
    pub async fn get(&self, path: &str) -> (u16, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.base_url))
            .header(reqwest::header::COOKIE, &self.cookie)
            .send()
            .await
            .expect("the Hub answers");
        read(response).await
    }

    /// `POST path` with the session cookie and the CSRF header.
    pub async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.base_url))
            .header(reqwest::header::COOKIE, &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .json(&body)
            .send()
            .await
            .expect("the Hub answers");
        read(response).await
    }

    /// `GET /api/v1/briefs/{brief_id}`.
    pub async fn brief(&self, brief_id: &str) -> Value {
        let (status, body) = self.get(&format!("/api/v1/briefs/{brief_id}")).await;
        assert_eq!(status, 200, "the brief read model must answer: {body}");
        body
    }

    /// `GET /api/v1/attention-inbox`.
    pub async fn inbox(&self) -> Value {
        let (status, body) = self.get("/api/v1/attention-inbox").await;
        assert_eq!(status, 200, "the inbox must answer: {body}");
        body
    }

    /// Open `GET /api/v1/events/stream` as the authenticated Commander for live SSE assertions.
    pub async fn event_stream(&self) -> reqwest::Response {
        let response = self
            .client
            .get(format!("{}/api/v1/events/stream", self.base_url))
            .header(reqwest::header::COOKIE, &self.cookie)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .expect("the SSE endpoint answers");
        assert_eq!(
            response.status(),
            200,
            "the SSE stream must open with HTTP 200"
        );
        response
    }
}

async fn read(response: reqwest::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    (status, body)
}
