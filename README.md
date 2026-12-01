# Panel — Multi-Agent Control Plane

Panel is a two-zone control plane for orchestrating AI coding agents (`pi`) across multiple local repositories from a single web console:

- **External Zone (Public / Cloud Host)**:
  - `panel-hub`: Rust control-plane server (SQLite WAL state store, Argon2id + Cookie auth, SSE live stream, 25s Worker long-poll gateway, optional same-origin static web hosting via `PANEL_HUB_WEB_DIST`).
  - `panel-web`: TypeScript/React B/S console (Attention Inbox, Discuss & Spec Studio, Pipeline DAG & Stage 4 Acceptance, Agent Fleet Monitor).
  - `solution-mcp`: Pure Rust MCP server (`AgyCliBackend`, invoking `agy --print` in isolated empty temp directories) that generates blind external proposals from sanitized facts alone.
- **Work PC Zone (Linux / WSL, Outbound-Only)**:
  - `panel-worker`: Rust daemon managing multiple local Git repositories via `~/.panel/worker.toml`, running `Sanitizer` (3-layer outbound scrubbing), `WorktreeManager`, `PiDriver` (`pi --mode rpc`), `VerifyLoop` (Phase A + Phase B), and loopback IPC (`127.0.0.1` + `0600` `~/.panel/ipc.token`).
  - `pi-panel-bridge`: TypeScript `pi` extension providing structured Stage 2 submission tools, `owned_paths` write guards, in-place blocking Tier 2 `bash` gate checks, and unmanaged session heartbeats.

---

## Prerequisites

- **Rust**: `1.85+` (with `rustfmt` and `clippy`)
- **Node.js**: `>= 24`
- **pnpm**: `>= 12`
- **External Host**: `agy` CLI installed and authenticated on `PATH` (or via `SOLUTION_MCP_AGY_BINARY`)
- **Work PC**: `pi` CLI installed on `PATH` (or via `PANEL_PI_BINARY`)
- **Zero Python requirement**: `solution-mcp` is pure Rust (`AgyCliBackend` invokes `agy --print` directly).

---

## Local Development Quick-Start

1. **Install workspace JS dependencies & build the web bundle**:

```bash
pnpm install
pnpm --filter panel-web build
```

2. **Start `solution-mcp`** (using `mock` backend for local dev without `agy`, or `agy_cli` with `agy` installed):

```bash
# Generate a Domain C token hash: printf '%s' 'dev-mcp-token' | sha256sum
SOLUTION_MCP_ADDR=127.0.0.1:8787 \
SOLUTION_MCP_BACKEND=mock \
SOLUTION_MCP_TOKENS="local-hub:$(printf '%s' 'dev-mcp-token' | sha256sum | awk '{print $1}'):4" \
cargo run -p solution-mcp
```

3. **Start `panel-hub`** (serving the built `panel-web` SPA same-origin):

```bash
PANEL_HUB_BIND=127.0.0.1:8080 \
PANEL_HUB_DB=./panel-hub.sqlite3 \
PANEL_HUB_ADMIN_USERNAME=commander \
PANEL_HUB_ADMIN_PASSWORD=change-me-dev \
PANEL_HUB_SOLUTION_MCP_URL=http://127.0.0.1:8787/mcp \
PANEL_HUB_SOLUTION_MCP_TOKEN=dev-mcp-token \
PANEL_HUB_WEB_DIST=packages/panel-web/dist \
cargo run -p panel-hub
```

For hot-reloading UI development, run `pnpm --filter panel-web dev` (Vite proxies `/api/*` to `PANEL_HUB_URL`, default `http://127.0.0.1:8080`).

4. **Register a Worker & Project** in the `panel-web` console (`http://127.0.0.1:8080`), copy the issued `node_token` and `project_id`, configure `~/.panel/worker.toml` (see below), and start `panel-worker`:

```bash
cargo run -p panel-worker
```

---

## Production Dual-Zone Deployment

### 1. External Zone (`panel-hub` + `solution-mcp` + Caddy)

Deployment templates live under [`deploy/`](deploy/):

- [`deploy/docker-compose.yml`](deploy/docker-compose.yml): Runs `solution-mcp`, `panel-hub` (with bundled `panel-web/dist`), and `caddy` with `init: true` for PID-1 zombie reaping and `/health` checks.
- [`deploy/Caddyfile`](deploy/Caddyfile): Terminates TLS, disables buffering on `/api/v1/events/stream*` (`flush_interval -1`), sets `read_timeout 45s` (`>= 35s`) on `/api/v1/worker/poll*`, and restricts `/mcp*` to private ranges.
- [`deploy/Dockerfile.hub`](deploy/Dockerfile.hub) & [`deploy/Dockerfile.mcp`](deploy/Dockerfile.mcp): Multi-stage Rust release builds (zero Python layer).

```bash
export PANEL_DOMAIN=panel.example.com
export PANEL_HUB_ADMIN_USERNAME=commander
export PANEL_HUB_ADMIN_PASSWORD='strong-initial-password'
export PANEL_HUB_SOLUTION_MCP_TOKEN='your-plaintext-mcp-token'
export SOLUTION_MCP_TOKENS="hub:$(printf '%s' "$PANEL_HUB_SOLUTION_MCP_TOKEN" | sha256sum | awk '{print $1}'):4"

docker compose -f deploy/docker-compose.yml up -d --build
```

Mount your host `agy` binary and auth directory into `solution-mcp` in `deploy/docker-compose.yml` when running `SOLUTION_MCP_BACKEND=agy_cli`.

### 2. Work PC Zone (`panel-worker` + `pi-panel-bridge`)

1. Build and install `panel-worker` (`cargo build --release -p panel-worker`) to `~/.local/bin/panel-worker`.
2. Copy [`deploy/worker.toml.example`](deploy/worker.toml.example) to `~/.panel/worker.toml` and fill in `hub_base_url`, `worker_id`, `node_token`, and your `[[projects]]`.
3. Install the systemd user service from [`deploy/systemd/panel-worker.service.example`](deploy/systemd/panel-worker.service.example) to `~/.config/systemd/user/panel-worker.service`:

```bash
systemctl --user daemon-reload
systemctl --user enable --now panel-worker
# Reload ~/.panel/worker.toml without dropping active sessions:
systemctl --user reload panel-worker
```

---

## Annotated `~/.panel/worker.toml` Example

```toml
# External Hub endpoint (HTTPS)
hub_base_url = "https://panel.example.com"
# Unique Worker identity registered in panel-hub
worker_id = "work-linux-01"
# Domain B Node Token issued by panel-hub
node_token = "node_replace_with_hub_issued_token"
# Path or binary name for `pi`
pi_binary_path = "pi"
# Global cap on concurrent Stage 2 + Stage 3 managed sessions across all projects (default: 4)
max_concurrent_sessions = 4

# Optional corporate TLS CA bundle and L1 bridge extension path:
# custom_ca_cert_path = "/etc/ssl/certs/corp-ca.pem"
# bridge_extension_path = "/opt/panel/packages/pi-panel-bridge/src/index.ts"

# Declare one `[[projects]]` block per local Git repository:
[[projects]]
project_id = "project_0123456789abcdef"
name = "core-backend"
repo_root = "~/src/core-backend"
target_branch = "main"
acceptance_cmds = [
  "cargo test --workspace",
  "cargo clippy --workspace --all-targets -- -D warnings",
]

[[projects]]
project_id = "project_fedcba9876543210"
name = "web-console"
repo_root = "~/src/web-console"
target_branch = "main"
acceptance_cmds = [
  "pnpm -r run typecheck",
  "pnpm -r run test",
]
```

---

## Environment Variable Reference

### `panel-hub`

| Variable | Default | Description |
| :--- | :--- | :--- |
| `PANEL_HUB_DB` | `panel-hub.sqlite3` | SQLite database path (WAL mode) |
| `PANEL_HUB_BIND` | `127.0.0.1:8080` | HTTP bind address (place behind TLS reverse proxy) |
| `PANEL_HUB_ADMIN_USERNAME` | — | Initial Commander username seeded on first boot |
| `PANEL_HUB_ADMIN_PASSWORD` | — | Initial Commander password (Argon2id-hashed on first boot) |
| `PANEL_HUB_TRUST_FORWARDED_FOR` | `0` | Set `1` only behind a trusted proxy that rewrites `X-Forwarded-For` |
| `PANEL_HUB_SOLUTION_MCP_URL` | — | `solution-mcp` endpoint URL (e.g. `http://solution-mcp:8787/mcp`) |
| `PANEL_HUB_SOLUTION_MCP_TOKEN` | — | Domain C plaintext Bearer token matching `SOLUTION_MCP_TOKENS` |
| `PANEL_HUB_TARGET_BRANCH` | `main` | Default target branch for Stage 4 sign-off merges |
| `PANEL_HUB_WEB_DIST` | — | Optional directory of built `panel-web` static assets (same-origin SPA) |

### `solution-mcp`

| Variable | Default | Description |
| :--- | :--- | :--- |
| `SOLUTION_MCP_ADDR` | `127.0.0.1:8787` | HTTP listen address |
| `SOLUTION_MCP_TOKENS` | — | Comma-separated `token_id:sha256_hex:max_concurrent_jobs` |
| `SOLUTION_MCP_BACKEND` | `agy_cli` | `agy_cli` (stateless `agy --print`) or `mock` (deterministic) |
| `SOLUTION_MCP_AGY_BINARY` | `agy` | Path or binary name for the `agy` CLI |
| `SOLUTION_MCP_AGY_PROJECT` | `panel-solution-mcp` | Isolated `--project` name passed to `agy` |
| `SOLUTION_MCP_AGY_MODEL` | — | Optional `--model` override passed to `agy` |
| `SOLUTION_MCP_AGY_EFFORT` | — | Optional `--effort` override passed to `agy` |
| `SOLUTION_MCP_JOB_TIMEOUT_SECS` | `180` | Per-attempt timeout in seconds (`--print-timeout`) |

### `panel-worker`

| Variable | Default | Description |
| :--- | :--- | :--- |
| `PANEL_WORKER_CONFIG` | `~/.panel/worker.toml` | Multi-project TOML/JSON config path |
| `PANEL_HUB_URL` | — | Hub base URL (overrides `hub_base_url` in `worker.toml`) |
| `PANEL_WORKER_ID` | — | Worker identity (overrides `worker_id` in `worker.toml`) |
| `PANEL_NODE_TOKEN` | — | Domain B Node Token (overrides `node_token` in `worker.toml`) |
| `PANEL_PI_BINARY` | `pi` | `pi` executable path (overrides `pi_binary_path`) |
| `PANEL_BRIDGE_EXTENSION` | auto-probed | Path to `packages/pi-panel-bridge/src/index.ts` |
| `PANEL_MAX_CONCURRENT_SESSIONS` | `4` | Global concurrency cap across all projects |
| `PANEL_HUB_CA_CERT` | — | Optional corporate TLS CA PEM path |
| `HTTPS_PROXY` | — | Optional outbound HTTPS proxy URL |
| `PANEL_IPC_PORT` | `0` (ephemeral) | Optional fixed `127.0.0.1` IPC port |
| `PANEL_PROJECT_ID` | — | Single-project fallback ID (when no `worker.toml` is used) |
| `PANEL_REPO_ROOT` | — | Single-project fallback repository path |
| `PANEL_TARGET_BRANCH` | `main` | Single-project fallback target branch |
| `PANEL_ACCEPTANCE_CMDS` | — | Single-project fallback Stage 4 acceptance commands |

### `panel-web` (Vite Dev Server)

| Variable | Default | Description |
| :--- | :--- | :--- |
| `PANEL_HUB_URL` | `http://127.0.0.1:8080` | Proxy target for `/api/*` during `pnpm --filter panel-web dev` |
| `PANEL_DEV_TLS_CERT` | — | Optional TLS certificate path for Vite dev server |
| `PANEL_DEV_TLS_KEY` | — | Optional TLS private key path for Vite dev server |

### `pi-panel-bridge` (Injected by `PiDriver` / Read in Terminal)

| Variable | Default | Description |
| :--- | :--- | :--- |
| `PANEL_SESSION_ID` | — | Managed session ID (unset in unmanaged terminal sessions) |
| `PANEL_PROFILE` | — | Session profile (`stage2_explore`, `stage2_compare`, `stage3_ticket`) |
| `PANEL_BRIEF_ID` | — | Owning `brief_id` for the active session |
| `PANEL_TICKET_ID` | — | Active `ticket_id` (Stage 3 sessions) |
| `PANEL_OWNED_PATHS` | — | JSON array of `owned_paths` globs enforced on file writes |
| `PANEL_IPC_URL` | — | Worker loopback IPC URL (`http://127.0.0.1:<port>`) |
| `PANEL_IPC_TOKEN` | `~/.panel/ipc.token` | Loopback IPC token (`X-Panel-Ipc-Token`) |
| `PANEL_HEARTBEAT_INTERVAL_MS` | `15000` | Heartbeat interval for unmanaged terminal sessions |

---

## Running the Full Verification Gate

Run the entire workspace gate (formatting, Clippy `-D warnings`, Rust unit & E2E tests, TypeScript typechecking, Vitest + Playwright tests, and `panel-web` production build):

```bash
bash scripts/test-all.sh
```

To verify that generated JSON Schemas and TypeScript protocol constants are in sync:

```bash
cargo run -p panel-protocol --bin export_schemas -- --check
```
