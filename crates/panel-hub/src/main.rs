//! `panel-hub` binary: boot the SQLite WAL store, bootstrap the Commander account, and serve the
//! Axum router.
//!
//! Configuration comes from the environment so the same binary runs in a container, under systemd,
//! or on a laptop:
//!
//! | Variable | Default | Meaning |
//! | :--- | :--- | :--- |
//! | `PANEL_HUB_DB` | `panel-hub.sqlite3` | SQLite database file (WAL mode is applied here) |
//! | `PANEL_HUB_BIND` | `127.0.0.1:8080` | Listen address; put TLS-terminating Caddy/Nginx in front |
//! | `PANEL_HUB_ADMIN_USERNAME` | — | Commander login seeded on first boot |
//! | `PANEL_HUB_ADMIN_PASSWORD` | — | Argon2id-hashed at first boot, never rewritten |
//! | `PANEL_HUB_TRUST_FORWARDED_FOR` | `0` | `1` only when the proxy *rewrites* `X-Forwarded-For` |
//! | `PANEL_HUB_SOLUTION_MCP_URL` | — | `solution-mcp` endpoint; with the token, Stage 2 decisions are enabled |
//! | `PANEL_HUB_SOLUTION_MCP_TOKEN` | — | Domain C `MCP Bearer Token`; never logged |
//! | `PANEL_HUB_TARGET_BRANCH` | `main` | local branch a Stage 4 sign-off merges into |
//!
//! Session cookies are always `HttpOnly; Secure; SameSite=Lax`; there is no setting that relaxes
//! that. The Hub therefore has to be reached over HTTPS (Chromium and Firefox also treat
//! `http://localhost` as a secure context, so a local front-end can still log in).
//!
//! `PANEL_HUB_TRUST_FORWARDED_FOR=1` selects the login limiter's address source: by default the
//! limiter uses the TCP peer address and cannot be spoofed; behind a proxy that overwrites
//! `X-Forwarded-For`, turn it on so each real client gets its own bucket.
//!
//! At boot the Hub replays the applied-event ledger
//! (`WebRuntime::apply_pending`): an event that was acknowledged but whose state-machine effect did
//! not land is applied before the listener opens, so the ingest transaction's ack can never lose it.
//!
//! `PANEL_HUB_SOLUTION_MCP_URL` and `PANEL_HUB_SOLUTION_MCP_TOKEN` attach the
//! [`BlindMcpClient`] the Stage 2 decision cards need: without them the Hub still ranks the inbox,
//! schedules Stage 3 and signs off Stage 4, but resolving a Stage 2 decision answers
//! `503 stage2_engine_unavailable` instead of pretending the external proposal round ran.

use std::error::Error;
use std::net::SocketAddr;

use panel_hub::{
    bootstrap_admin_user, router, AppState, AuthConfig, BlindMcpClient, ClientAddressSource, Db,
    SchedulerConfig, DEFAULT_TARGET_BRANCH,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let db_path = std::env::var("PANEL_HUB_DB").unwrap_or_else(|_| "panel-hub.sqlite3".to_string());
    let bind_addr =
        std::env::var("PANEL_HUB_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());

    let db = Db::open(&db_path).await?;
    db.init().await?;
    println!("panel-hub: database ready at {db_path}");

    match (
        std::env::var("PANEL_HUB_ADMIN_USERNAME"),
        std::env::var("PANEL_HUB_ADMIN_PASSWORD"),
    ) {
        (Ok(username), Ok(password)) => {
            bootstrap_admin_user(&db, &username, &password).await?;
            println!("panel-hub: Commander account `{username}` is ready");
        }
        _ => eprintln!(
            "panel-hub: no admin bootstrapped; set PANEL_HUB_ADMIN_USERNAME and \
             PANEL_HUB_ADMIN_PASSWORD to seed the first login"
        ),
    }

    let mut config = AuthConfig::default();
    if std::env::var("PANEL_HUB_TRUST_FORWARDED_FOR").as_deref() == Ok("1") {
        println!("panel-hub: login limiter trusts X-Forwarded-For from the reverse proxy");
        config.client_address_source = ClientAddressSource::TrustedProxy;
    }

    let target_branch = std::env::var("PANEL_HUB_TARGET_BRANCH")
        .unwrap_or_else(|_| DEFAULT_TARGET_BRANCH.to_string());
    let mut state = AppState::new(db, config).with_scheduler_config(SchedulerConfig {
        target_branch,
        ..SchedulerConfig::default()
    });

    // The Stage 2 decision cards (approve/reject/refine/retry/degrade) need the blind external
    // client. It is attached only when both halves of the Domain C credential are configured: a
    // Hub with no `solution-mcp` still serves Stage 3/4, but it must not offer a Stage 2 decision it
    // cannot act on.
    match (
        std::env::var("PANEL_HUB_SOLUTION_MCP_URL"),
        std::env::var("PANEL_HUB_SOLUTION_MCP_TOKEN"),
    ) {
        (Ok(url), Ok(token)) => {
            println!("panel-hub: Stage 2 decisions call solution-mcp at {url}");
            state = state.with_stage2_engine(BlindMcpClient::new(url, token));
        }
        _ => eprintln!(
            "panel-hub: no PANEL_HUB_SOLUTION_MCP_URL/PANEL_HUB_SOLUTION_MCP_TOKEN; Stage 2 card \
             decisions will answer 503 stage2_engine_unavailable"
        ),
    }

    // Boot replay: anything the previous process ingested but never applied (a crash between the
    // ingest transaction and the workflow effect, or a Stage 2 event that arrived before its brief)
    // is applied now, so the ledger starts the boot empty rather than owing work forever.
    match state.web.apply_pending(&state.gateway).await {
        Ok(applied) if !applied.is_empty() => {
            println!(
                "panel-hub: replayed {} ingested worker event(s) from the apply ledger",
                applied.len()
            );
        }
        Ok(_) => {}
        Err(error) => eprintln!("panel-hub: boot replay left events owed: {error}"),
    }

    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    println!("panel-hub: listening on http://{}", listener.local_addr()?);
    // Connect info gives the login limiter the real peer address.
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
