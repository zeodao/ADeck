//! `panel-hub` binary: boot the SQLite WAL store, bootstrap the Commander account, and serve the
//! Axum router.
//!
//! Configuration comes from the environment so the same binary runs in a container, under systemd,
//! or on a laptop:
//!
//! | Variable | Default | Meaning |
//! | :--- | :--- | :--- |
//! | `PANEL_HUB_DB` | `panel-hub.sqlite3` | SQLite database file (WAL mode is applied here) |
//! | `PANEL_HUB_BIND` | `127.0.0.1:8080` | Listen address; put Caddy/Nginx in front for TLS |
//! | `PANEL_HUB_ADMIN_USERNAME` | — | Commander login seeded on first boot |
//! | `PANEL_HUB_ADMIN_PASSWORD` | — | Argon2id-hashed at first boot, never rewritten |
//! | `PANEL_HUB_INSECURE_COOKIES` | `0` | `1` drops the `Secure` cookie attribute (plain-HTTP dev) |

use std::error::Error;

use panel_hub::{bootstrap_admin_user, router, AppState, AuthConfig, Db};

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
    if std::env::var("PANEL_HUB_INSECURE_COOKIES").as_deref() == Ok("1") {
        eprintln!("panel-hub: WARNING insecure session cookies are enabled");
        config.secure_cookie = false;
    }

    let state = AppState::new(db, config);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    println!("panel-hub: listening on http://{}", listener.local_addr()?);
    axum::serve(listener, router(state)).await?;
    Ok(())
}
