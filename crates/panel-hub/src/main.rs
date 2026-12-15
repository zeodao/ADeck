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
//! | `PANEL_HUB_WEB_DIST` | — | optional directory of built `panel-web` static assets (same-origin SPA hosting) |
//!
//! Session cookies are always `HttpOnly; Secure; SameSite=Lax`; there is no setting that relaxes
//! that. The Hub therefore has to be reached over HTTPS (Chromium and Firefox also treat
//! `http://localhost` as a secure context, so a local front-end can still log in).
//!
//! `PANEL_HUB_TRUST_FORWARDED_FOR=1` selects the login limiter's address source: by default the
//! limiter uses the TCP peer address and cannot be spoofed; behind a proxy that overwrites
//! `X-Forwarded-For`, turn it on so each real client gets its own bucket.
//!
//! At boot the Hub replays the applied-event ledger (`WebRuntime::apply_pending`) and recovers any
//! brief left in `Stage2SubState::McpSolving` (`WebRuntime::recover_stage2_drivers`): an event that
//! was acknowledged but whose state-machine effect did not land is applied before the listener
//! opens, and any persisted `solution-mcp` job resumes background polling (or degrades cleanly if
//! `solution-mcp` is unavailable).
//!
//! `PANEL_HUB_SOLUTION_MCP_URL` and `PANEL_HUB_SOLUTION_MCP_TOKEN` attach the
//! [`BlindMcpClient`] standard-mode Stage 2 rounds need: without them Stage 1 (`BaselineScanned`),
//! `fast_track = true` briefs, Stage 3, and Stage 4 still run normally, while standard-mode MCP
//! operations answer `503 stage2_engine_unavailable`.

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;

use panel_hub::{
    bootstrap_admin_user, router_with_web_dist, AppState, AuthConfig, BlindMcpClient,
    ClientAddressSource, Db, SchedulerConfig, DEFAULT_TARGET_BRANCH,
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
    // ingest transaction and the workflow effect) is applied now, so the ledger starts the boot
    // empty rather than owing work forever.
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

    // Boot recovery (P1-5): resume background polling for any brief left in `McpSolving` with a
    // persisted `mcp_task_id`, or degrade cleanly if `solution-mcp` is unavailable.
    match state.web.recover_stage2_drivers().await {
        Ok((resumed, degraded)) if resumed > 0 || degraded > 0 => {
            println!(
                "panel-hub: Stage 2.2 boot recovery resumed {resumed} driver(s), degraded {degraded} brief(s)"
            );
        }
        Ok(_) => {}
        Err(error) => eprintln!("panel-hub: Stage 2.2 boot recovery failed: {error}"),
    }

    let web_dist = match std::env::var("PANEL_HUB_WEB_DIST") {
        Ok(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            let canonical = std::fs::canonicalize(&path).map_err(|err| {
                format!(
                    "PANEL_HUB_WEB_DIST `{}` is not a valid directory: {err}",
                    path.display()
                )
            })?;
            if !canonical.is_dir() {
                return Err(format!(
                    "PANEL_HUB_WEB_DIST `{}` is not a directory",
                    canonical.display()
                )
                .into());
            }
            println!(
                "panel-hub: serving static web console from {}",
                canonical.display()
            );
            Some(canonical)
        }
        _ => None,
    };

    let offline_threshold_secs: u64 = std::env::var("PANEL_WORKER_OFFLINE_THRESHOLD_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(panel_hub::web_api::DEFAULT_WORKER_OFFLINE_THRESHOLD_SECS);
    {
        let web = state.web.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Err(err) = web.check_worker_offline(offline_threshold_secs).await {
                    eprintln!("panel-hub: worker-offline check failed: {err}");
                }
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    println!("panel-hub: listening on http://{}", listener.local_addr()?);
    // Connect info gives the login limiter the real peer address; `shutdown_signal` handles both
    // `SIGTERM` and `Ctrl-C` cleanly.
    axum::serve(
        listener,
        router_with_web_dist(state, web_dist).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(panel_process::shutdown_signal())
    .await?;
    println!("panel-hub: shutdown complete");
    Ok(())
}
