//! Scenario 6 — the same-origin Web bundle, served by the shipped `panel-hub` binary.
//!
//! The real `panel-hub` executable (built by `cargo`, located through `--message-format=json` so
//! `CARGO_TARGET_DIR` and the profile are honoured) is booted with
//! `PANEL_HUB_WEB_DIST=packages/panel-web/dist`, exactly as the deployment templates run it. The
//! scenario proves:
//!
//! * `GET /` answers `200 OK` HTML carrying the `#root` mount point;
//! * every JS/CSS asset `index.html` references resolves with `200 OK` and a matching MIME type;
//! * an unknown client-side route falls back to the SPA shell, while `/api/*` stays the API;
//! * path traversal (`/../Cargo.toml`, its percent-encoded spellings) is rejected (`400`/`403`/`404`)
//!   and never leaks a byte of a file outside the bundle.
//!
//! The bundle is produced by `pnpm --filter panel-web build` (a step of `scripts/test-all.sh`); when
//! it is missing, the scenario builds it itself so `cargo test` alone stays self-sufficient.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace root")
}

/// The `panel-hub` executable `cargo` produced.
fn build_hub(root: &Path) -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let output = Command::new(cargo)
        .args([
            "build",
            "-p",
            "panel-hub",
            "--bin",
            "panel-hub",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .expect("run cargo build");
    assert!(output.status.success(), "cargo build -p panel-hub failed");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact")
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .expect("cargo reported the panel-hub executable")
}

/// `packages/panel-web/dist`, building it when absent.
fn web_dist(root: &Path) -> PathBuf {
    let dist = root.join("packages/panel-web/dist");
    if !dist.join("index.html").is_file() {
        let status = Command::new("pnpm")
            .args(["--filter", "panel-web", "build"])
            .current_dir(root)
            .status()
            .expect("run pnpm --filter panel-web build");
        assert!(status.success(), "pnpm --filter panel-web build failed");
    }
    assert!(
        dist.join("index.html").is_file(),
        "the bundle has an index.html"
    );
    dist
}

/// A running `panel-hub` child, killed on drop.
struct HubProcess {
    child: Child,
    addr: String,
    _dir: tempfile::TempDir,
}

impl Drop for HubProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn boot_hub(binary: &Path, dist: &Path) -> HubProcess {
    let dir = tempfile::tempdir().expect("hub dir");
    let mut child = Command::new(binary)
        .current_dir(dir.path())
        .env("PANEL_HUB_DB", dir.path().join("panel-hub.sqlite3"))
        .env("PANEL_HUB_BIND", "127.0.0.1:0")
        .env("PANEL_HUB_ADMIN_USERNAME", "commander")
        .env("PANEL_HUB_ADMIN_PASSWORD", "web-dist-e2e-password")
        .env("PANEL_HUB_TARGET_BRANCH", "main")
        .env("PANEL_HUB_WEB_DIST", dist)
        .env_remove("PANEL_HUB_SOLUTION_MCP_URL")
        .env_remove("PANEL_HUB_SOLUTION_MCP_TOKEN")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn panel-hub");

    let stdout = child.stdout.take().expect("hub stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut serving = false;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("serving static web console from") {
                serving = true;
            }
            if let Some(addr) = line.strip_prefix("panel-hub: listening on http://") {
                let _ = tx.send((addr.trim().to_string(), serving));
            }
        }
    });
    let (addr, serving) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("panel-hub announced its listen address");
    assert!(
        serving,
        "panel-hub must announce it is serving PANEL_HUB_WEB_DIST"
    );
    HubProcess {
        child,
        addr,
        _dir: dir,
    }
}

/// One raw HTTP/1.1 request with the request-target sent byte for byte (no client-side
/// normalisation of `..`), answering `(status, content-type, body)`.
fn raw_get(addr: &str, target: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to panel-hub");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: */*\r\n\r\n"
    )
    .expect("send request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("an HTTP status line");
    let content_type = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-type")
                .then(|| value.trim().to_ascii_lowercase())
        })
        .unwrap_or_default();
    (status, content_type, body.to_string())
}

/// Every `src="/…"` / `href="/…"` asset reference in `index.html`.
fn asset_refs(html: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for attr in ["src=\"", "href=\""] {
        let mut rest = html;
        while let Some(start) = rest.find(attr) {
            rest = &rest[start + attr.len()..];
            let Some(end) = rest.find('"') else { break };
            let value = &rest[..end];
            if value.starts_with('/') && (value.ends_with(".js") || value.ends_with(".css")) {
                refs.push(value.to_string());
            }
            rest = &rest[end..];
        }
    }
    refs
}

#[test]
fn panel_hub_serves_the_web_bundle_same_origin_and_refuses_traversal() {
    let root = repo_root();
    let dist = web_dist(&root);
    let binary = build_hub(&root);
    let hub = boot_hub(&binary, &dist);

    // `GET /` is the SPA shell.
    let (status, content_type, html) = raw_get(&hub.addr, "/");
    assert_eq!(status, 200, "GET / answers 200: {html}");
    assert!(
        content_type.starts_with("text/html"),
        "GET / is HTML: {content_type}"
    );
    assert!(
        html.contains("id=\"root\""),
        "the shell carries the #root mount point"
    );

    // Every referenced JS/CSS asset resolves.
    let assets = asset_refs(&html);
    assert!(
        assets.iter().any(|asset| asset.ends_with(".js")),
        "index.html references a JS bundle: {assets:?}"
    );
    assert!(
        assets.iter().any(|asset| asset.ends_with(".css")),
        "index.html references a CSS bundle: {assets:?}"
    );
    for asset in &assets {
        let (status, content_type, body) = raw_get(&hub.addr, asset);
        assert_eq!(status, 200, "{asset} answers 200");
        assert!(!body.is_empty(), "{asset} has a body");
        let expected = if asset.ends_with(".js") {
            "javascript"
        } else {
            "text/css"
        };
        assert!(
            content_type.contains(expected),
            "{asset} is served as {expected}, got {content_type}"
        );
    }

    // A client-side route falls back to the shell; the API stays the API.
    let (status, _, body) = raw_get(&hub.addr, "/projects/some-client-route");
    assert_eq!(status, 200, "an SPA route falls back to index.html");
    assert!(body.contains("id=\"root\""));
    let (status, _, _) = raw_get(&hub.addr, "/health");
    assert_eq!(status, 200, "/health is the Hub's own route");
    let (status, _, body) = raw_get(&hub.addr, "/api/v1/projects");
    assert_eq!(
        status, 401,
        "an API route without a session is the API's 401, not the shell"
    );
    assert!(!body.contains("id=\"root\""));

    // Traversal is refused and leaks nothing.
    for target in [
        "/../Cargo.toml",
        "/assets/../../Cargo.toml",
        "/%2e%2e/Cargo.toml",
        "/..%2fCargo.toml",
        "/assets/%2e%2e/%2e%2e/Cargo.toml",
    ] {
        let (status, _, body) = raw_get(&hub.addr, target);
        // `panel-hub` answers `403 Forbidden` for a detected traversal and `400` for an undecodable
        // path; the ticket's "400/404" wording names the intent (rejected, never served), so any of
        // the three rejection codes passes and the no-leak assertion below carries the guarantee.
        assert!(
            matches!(status, 400 | 403 | 404),
            "{target} must be rejected with 400/403/404, got {status}"
        );
        assert!(
            !body.contains("[workspace]") && !body.contains("[package]"),
            "{target} must not leak a file outside the bundle"
        );
    }
}
