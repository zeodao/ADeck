# Panel — 多 Agent 控制平面

Panel 是一个双区隔离的控制平面，用于从单一 Web 控制台跨多个本地 Git 仓库编排与调度 AI 编码 Agent（`pi`）：

- **外网区（公网 / 云主机）**：
  - `panel-hub`：Rust 控制平面服务端（SQLite WAL 状态存储、Argon2id + Cookie 鉴权、SSE 实时事件流、25s Worker 长轮询网关，以及通过 `PANEL_HUB_WEB_DIST` 提供的同源静态前端托管）。
  - `panel-web`：TypeScript/React B/S 控制台（Attention Inbox 注意力收件箱、以 `RequirementBrief` 为中心的四阶段 `Brief Workspace`、Project → Brief 导航树与 hash 深链、Proposal Round 只读时间线与 Agent 舰队监控）。
  - `solution-mcp`：纯 Rust 实现的 MCP 服务端（`AgyCliBackend`，在隔离的空临时目录中调用 `agy --print`），仅基于脱敏后的项目事实独立生成外部方案。
- **工作电脑区（Linux / WSL，仅主动出站）**：
  - `panel-worker`：Rust 守护进程，通过 `~/.panel/worker.toml` 管理多个本地 Git 仓库，运行 `Sanitizer`（三层出站脱敏）、`WorktreeManager`、`ManagedSandbox`（Linux `Landlock` 统一托管沙箱）、`PiDriver`（`pi --mode rpc`）、`ImplementFlowRunner`（含 Stage 3 全局验收有界自修 `Acceptance Self-Repair`）、`unmanaged_supervisor`（非托管 `pid` 存活与长耗时工具监督、`AnonymousProject` 路由）以及本地回环 IPC（`127.0.0.1` + `0600` 权限 `~/.panel/ipc.token`），并提供 `panel-worker doctor [--json]` 与 `panel-worker install-bridges` / `bridges-status` 子命令。
  - `pi-panel-bridge` & `panel-unmanaged-bridge`：TypeScript 扩展与插件集合，为 `pi`、OpenCode 与 Antigravity（`hooks.json` + Stdio MCP）提供结构化 Stage 2/3 控制面工具、`ask_human_decision` / `notify_human`（全量 L1–L3 脱敏）、非托管终端会话全量末轮回复 `Idle` 推送与 `pi` 专属远程回复唤醒（`ADR-0019`）。

---

## 环境要求

- **Rust**：`1.85+`（包含 `rustfmt` 与 `clippy`）
- **Node.js**：`>= 24`
- **pnpm**：`>= 12`
- **外网主机**：已安装并完成认证的 `agy` CLI，位于 `PATH` 中（或通过 `SOLUTION_MCP_AGY_BINARY` 指定）
- **工作电脑**：已安装 `pi` CLI，位于 `PATH` 中（或通过 `PANEL_PI_BINARY` 指定）
- **零 Python 依赖**：`solution-mcp` 为纯 Rust 实现（`AgyCliBackend` 直接调用 `agy --print`）。

---

## 本地开发快速启动

### 方式一：使用一键启动脚本（推荐）

仓库提供了 [`scripts/dev-up.sh`](scripts/dev-up.sh)，可自动完成依赖安装、前端构建、Rust 编译与服务健康检查，并在单终端内统一管理进程生命周期（按 `Ctrl+C` 退出全部服务）：

```bash
# 默认模式：使用 mock 方案后端并由 panel-hub 同源托管前端 (http://127.0.0.1:8080)
bash scripts/dev-up.sh

# 前端热更新模式：额外启动 Vite dev server (http://127.0.0.1:4173)
bash scripts/dev-up.sh --dev

# 使用真实 agy CLI 后端，并在 ~/.panel/worker.toml 存在时同时拉起 panel-worker
bash scripts/dev-up.sh --agy --with-worker
```

默认管理员账号为 `commander` / `change-me-dev`，运行日志与临时 SQLite 数据库保存在 `.scratch/dev-up/` 下。可执行 `bash scripts/dev-up.sh --help` 查看全部参数。

### 方式二：分步手动启动

1. **安装工作区 JS 依赖并构建前端产物**：

```bash
pnpm install
pnpm --filter panel-web build
```

2. **启动 `solution-mcp`**（本地无 `agy` 时可使用 `mock` 后端，已安装 `agy` 时可切换为 `agy_cli`）：

```bash
# 生成域 C Token 哈希：printf '%s' 'dev-mcp-token' | sha256sum
SOLUTION_MCP_ADDR=127.0.0.1:8787 \
SOLUTION_MCP_BACKEND=mock \
SOLUTION_MCP_TOKENS="local-hub:$(printf '%s' 'dev-mcp-token' | sha256sum | awk '{print $1}'):4" \
cargo run -p solution-mcp
```

3. **启动 `panel-hub`**（同源托管已构建的 `panel-web` SPA）：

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

如需前端热更新开发，可额外运行 `pnpm --filter panel-web dev`（Vite 会将 `/api/*` 代理至 `PANEL_HUB_URL`，默认为 `http://127.0.0.1:8080`）。

4. **注册 Worker 与项目**：打开 `panel-web` 控制台（`http://127.0.0.1:8080`），注册工作节点与项目后复制签发的 `node_token` 和 `project_id`，写入 `~/.panel/worker.toml`（示例见下文），然后启动 `panel-worker`：

```bash
cargo run -p panel-worker
```

---

## 生产环境双区部署

### 1. 外网区（`panel-hub` + `solution-mcp` + Caddy）

部署模板位于 [`deploy/`](deploy/) 目录：

- [`deploy/docker-compose.yml`](deploy/docker-compose.yml)：编排运行 `solution-mcp`、`panel-hub`（内置 `panel-web/dist`）与 `caddy`，配置了 `init: true` 用于 PID-1 僵尸进程回收以及 `/health` 健康检查。
- [`deploy/Caddyfile`](deploy/Caddyfile)：负责 TLS 终结、关闭 `/api/v1/events/stream*` 的响应缓冲（`flush_interval -1`）、为 `/api/v1/worker/poll*` 设置 `read_timeout 45s`（`>= 35s`），并将 `/mcp*` 限制在私有网段访问。
- [`deploy/Dockerfile.hub`](deploy/Dockerfile.hub) 与 [`deploy/Dockerfile.mcp`](deploy/Dockerfile.mcp)：多阶段 Rust Release 构建镜像（无 Python 运行时层）。

```bash
export PANEL_DOMAIN=panel.example.com
export PANEL_HUB_ADMIN_USERNAME=commander
export PANEL_HUB_ADMIN_PASSWORD='strong-initial-password'
export PANEL_HUB_SOLUTION_MCP_TOKEN='your-plaintext-mcp-token'
export SOLUTION_MCP_TOKENS="hub:$(printf '%s' "$PANEL_HUB_SOLUTION_MCP_TOKEN" | sha256sum | awk '{print $1}'):4"

docker compose -f deploy/docker-compose.yml up -d --build
```

当使用 `SOLUTION_MCP_BACKEND=agy_cli` 时，请在 `deploy/docker-compose.yml` 中取消注释并将宿主机的 `agy` 二进制与认证目录挂载到 `solution-mcp` 容器内。

### 2. 工作电脑区（`panel-worker` + `pi-panel-bridge`）

1. 编译并安装 `panel-worker`（`cargo build --release -p panel-worker`）到 `~/.local/bin/panel-worker`。
2. 将 [`deploy/worker.toml.example`](deploy/worker.toml.example) 复制到 `~/.panel/worker.toml`，填写 `hub_base_url`、`worker_id`、`node_token` 以及你的 `[[projects]]` 配置。
3. 将 [`deploy/systemd/panel-worker.service.example`](deploy/systemd/panel-worker.service.example) 安装至 `~/.config/systemd/user/panel-worker.service`：

```bash
systemctl --user daemon-reload
systemctl --user enable --now panel-worker
# 在不中断活动会话的前提下热重载 ~/.panel/worker.toml：
systemctl --user reload panel-worker
```

---

## `~/.panel/worker.toml` 配置示例

```toml
# 外网 Hub 地址（HTTPS）
hub_base_url = "https://panel.example.com"
# 在 panel-hub 中注册的唯一 Worker 标识
worker_id = "work-linux-01"
# 由 panel-hub 签发的域 B Node Token
node_token = "node_replace_with_hub_issued_token"
# `pi` 可执行文件路径或命令名
pi_binary_path = "pi"
# 所有项目共享的 Stage 2 + Stage 3 托管会话全局并发上限（默认：4）
max_concurrent_sessions = 4

# 可选：企业 TLS CA 证书与 L1 桥接扩展路径
# custom_ca_cert_path = "/etc/ssl/certs/corp-ca.pem"
# bridge_extension_path = "/opt/panel/packages/pi-panel-bridge/src/index.ts"

# 为每个本地 Git 仓库声明一个 `[[projects]]` 配置块：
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

## 环境变量参考

### `panel-hub`

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `PANEL_HUB_DB` | `panel-hub.sqlite3` | SQLite 数据库路径（WAL 模式） |
| `PANEL_HUB_BIND` | `127.0.0.1:8080` | HTTP 监听地址（生产环境应置于 TLS 反向代理之后） |
| `PANEL_HUB_ADMIN_USERNAME` | — | 首次启动时初始化的管理员（Commander）用户名 |
| `PANEL_HUB_ADMIN_PASSWORD` | — | 首次启动时初始化的管理员密码（启动时以 Argon2id 哈希存储） |
| `PANEL_HUB_TRUST_FORWARDED_FOR` | `0` | 仅当置于会重写 `X-Forwarded-For` 的可信代理之后时设为 `1` |
| `PANEL_HUB_SOLUTION_MCP_URL` | — | `solution-mcp` 服务端点 URL（例如 `http://solution-mcp:8787/mcp`） |
| `PANEL_HUB_SOLUTION_MCP_TOKEN` | — | 与 `SOLUTION_MCP_TOKENS` 匹配的域 C 明文 Bearer Token |
| `PANEL_HUB_TARGET_BRANCH` | `main` | Stage 4 验收合并的默认目标分支 |
| `PANEL_HUB_WEB_DIST` | — | 可选：`panel-web` 构建产物目录（用于同源 SPA 静态托管） |

### `solution-mcp`

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `SOLUTION_MCP_ADDR` | `127.0.0.1:8787` | HTTP 监听地址 |
| `SOLUTION_MCP_TOKENS` | — | 逗号分隔的 `token_id:sha256_hex:max_concurrent_jobs` |
| `SOLUTION_MCP_BACKEND` | `agy_cli` | `agy_cli`（无状态 `agy --print`）或 `mock`（确定性模拟后端） |
| `SOLUTION_MCP_AGY_BINARY` | `agy` | `agy` CLI 的可执行文件路径或命令名 |
| `SOLUTION_MCP_AGY_PROJECT` | `panel-solution-mcp` | 传递给 `agy` 的隔离 `--project` 名称 |
| `SOLUTION_MCP_AGY_MODEL` | — | 可选：传递给 `agy` 的 `--model` 覆盖参数 |
| `SOLUTION_MCP_AGY_EFFORT` | — | 可选：传递给 `agy` 的 `--effort` 覆盖参数 |
| `SOLUTION_MCP_JOB_TIMEOUT_SECS` | `180` | 单次尝试超时时间，单位秒（`--print-timeout`） |

### `panel-worker`

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `PANEL_WORKER_CONFIG` | `~/.panel/worker.toml` | 多项目 TOML/JSON 配置文件路径 |
| `PANEL_HUB_URL` | — | Hub 基础 URL（覆盖 `worker.toml` 中的 `hub_base_url`） |
| `PANEL_WORKER_ID` | — | Worker 标识（覆盖 `worker.toml` 中的 `worker_id`） |
| `PANEL_NODE_TOKEN` | — | 域 B Node Token（覆盖 `worker.toml` 中的 `node_token`） |
| `PANEL_PI_BINARY` | `pi` | `pi` 可执行文件路径（覆盖 `pi_binary_path`） |
| `PANEL_BRIDGE_EXTENSION` | 自动探测 | `packages/pi-panel-bridge/src/index.ts` 的路径 |
| `PANEL_MAX_CONCURRENT_SESSIONS` | `4` | 所有项目共享的全局并发会话上限 |
| `PANEL_HUB_CA_CERT` | — | 可选：企业 TLS CA PEM 证书路径 |
| `HTTPS_PROXY` | — | 可选：出站 HTTPS 代理 URL |
| `PANEL_IPC_PORT` | `0`（随机端口） | 可选：固定的 `127.0.0.1` IPC 监听端口 |
| `PANEL_PROJECT_ID` | — | 单项目回退配置：项目 ID（未使用 `worker.toml` 时） |
| `PANEL_REPO_ROOT` | — | 单项目回退配置：仓库路径 |
| `PANEL_TARGET_BRANCH` | `main` | 单项目回退配置：目标分支 |
| `PANEL_ACCEPTANCE_CMDS` | — | 单项目回退配置：Stage 4 验收命令 |

### `panel-web`（Vite 开发服务器）

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `PANEL_HUB_URL` | `http://127.0.0.1:8080` | 运行 `pnpm --filter panel-web dev` 时 `/api/*` 的代理目标 |
| `PANEL_DEV_TLS_CERT` | — | 可选：Vite 开发服务器 TLS 证书路径 |
| `PANEL_DEV_TLS_KEY` | — | 可选：Vite 开发服务器 TLS 私钥路径 |

### `pi-panel-bridge`（由 `PiDriver` 注入 / 终端会话读取）

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `PANEL_SESSION_ID` | — | 托管会话 ID（手动终端非托管会话中未设置） |
| `PANEL_PROFILE` | — | 会话配置文件（`stage2_explore`、`stage2_compare`、`stage3_ticket`） |
| `PANEL_BRIEF_ID` | — | 当前活动会话所属的 `brief_id` |
| `PANEL_TICKET_ID` | — | 当前活动的 `ticket_id`（Stage 3 会话） |
| `PANEL_OWNED_PATHS` | — | 写入文件时强制校验的 `owned_paths` glob JSON 数组 |
| `PANEL_IPC_URL` | — | Worker 本地回环 IPC 地址（`http://127.0.0.1:<port>`） |
| `PANEL_IPC_TOKEN` | `~/.panel/ipc.token` | 本地回环 IPC 令牌（`X-Panel-Ipc-Token`） |
| `PANEL_HEARTBEAT_INTERVAL_MS` | `15000` | 非托管终端会话的心跳上报间隔（毫秒） |

---

## 运行全量验证门控

运行完整的工作区验证门控（代码格式化检查、Clippy `-D warnings`、Rust 单元测试与 E2E 测试、TypeScript 类型检查、Vitest + Playwright 测试以及 `panel-web` 生产构建）：

```bash
bash scripts/test-all.sh
```

验证生成的 JSON Schema 与 TypeScript 协议常量是否与 Rust 契约保持同步：

```bash
cargo run -p panel-protocol --bin export_schemas -- --check
```
