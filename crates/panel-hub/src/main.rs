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
//!
//! Session cookies are always `HttpOnly; Secure; SameSite=Lax`; there is no setting that relaxes
//! that. The Hub therefore has to be reached over HTTPS (Chromium and Firefox also treat
//! `http://localhost` as a secure context, so a local front-end can still log in).
//!
//! `PANEL_HUB_TRUST_FORWARDED_FOR=1` selects the login limiter's address source: by default the
//! limiter uses the TCP peer address and cannot be spoofed; behind a proxy that overwrites
//! `X-Forwarded-For`, turn it on so each real client gets its own bucket.

use std::error::Error;
use std::net::SocketAddr;

use panel_hub::{bootstrap_admin_user, router, AppState, AuthConfig, ClientAddressSource, Db};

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

    let state = AppState::new(db, config);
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
