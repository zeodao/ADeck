# `panel-worker` 配置文件填写指南（`~/.panel/worker.toml`）

本文档用于指导用户或智能体正确生成、校验并维护工作电脑上的 `panel-worker` 配置文件。

---

## 1. 文件路径、格式与热重载

- **默认路径**：`~/.panel/worker.toml`
- **路径覆盖**：可通过环境变量 `PANEL_WORKER_CONFIG` 指定自定义路径。
- **支持格式**：TOML（推荐，参考模板 [`deploy/worker.toml.example`](../deploy/worker.toml.example)）或 JSON（`.json` 后缀或内容以 `{` 开头）。
- **配置热重载**：修改 `[[projects]]` 后，无需重启或中断正在进行的会话，执行以下命令即可热重载并向 Hub 同步项目列表：
  ```bash
  kill -HUP <panel-worker-pid>
  # 若使用 systemd user 服务：
  systemctl --user reload panel-worker
  ```

---

## 2. 顶层配置字段说明

| 字段名 | 兼容别名 | 必填 | 默认值 | 对应覆盖环境变量 | 获取 / 填写方式 |
| :--- | :--- | :---: | :--- | :--- | :--- |
| `hub_base_url` | `hub_url` | 是 | 无 | `PANEL_HUB_URL` | **向用户确认**。外网或局域网 `panel-hub` 的基础 URL（如 `https://panel.example.com` 或 `http://127.0.0.1:8080`）。 |
| `worker_id` | — | 是 | 无 | `PANEL_WORKER_ID` | **向用户确认（或按主机名建议）**。在 `panel-hub` 中注册的唯一 Worker 标识（如 `work-linux-01`），Hub 依赖它做消息去重。 |
| `node_token` | — | 是 | 无 | `PANEL_NODE_TOKEN` | **必须由用户从 `panel-web` 控制台注册节点后复制提供**。域 B 认证令牌（如 `node_...`），**禁止编造**。 |
| `pi_binary_path` | `pi_binary` | 是 | 无 | `PANEL_PI_BINARY` | **可自动探测**。`pi` 可执行文件路径或命令名（如 `pi` 或 `which pi` 得到的绝对路径）。代码刻意不设默认 `PATH` 回退，必须显式填写。 |
| `max_concurrent_sessions` | — | 否 | `4` | `PANEL_MAX_CONCURRENT_SESSIONS` | 所有项目共享的 Stage 2 + Stage 3 托管会话全局并发上限，必须 `>= 1`。 |
| `ipc_port` | — | 否 | `0`（随机端口） | `PANEL_IPC_PORT` | 本地回环（`127.0.0.1`）IPC 监听端口，范围 `0..=65535`，通常保持默认或省略即可。 |
| `custom_ca_cert_path` | `hub_ca_cert` | 否 | 无 | `PANEL_HUB_CA_CERT` | 仅在企业 TLS 代理/自签名证书环境下需要，填写 PEM 根证书路径（支持 `~/`）。 |
| `bridge_extension_path` | `bridge_extension` | 否 | 自动探测 `packages/pi-panel-bridge/src/index.ts` | `PANEL_BRIDGE_EXTENSION` | 可选。L1 桥接扩展入口文件绝对路径（如 `/opt/panel/packages/pi-panel-bridge/src/index.ts`）。 |
| `worktrees_dir` | `worktree_dir` | 否 | `~/.panel/worktrees` | `PANEL_WORKTREES_DIR` | 可选。集中存放 Stage 2 只读快照与 Stage 3 隔离 worktree（`<worktrees_dir>/<project_id>/...`），支持 `~/`。WSL 下严禁指向 `/mnt/<drive>`；耐久状态（`stage4-offered`、`worker-state.db`、`ipc.token`）仍留在 `~/.panel/`。`SIGHUP` 热重载仅对新启动会话生效。 |
| `worktree_exclude_symlinks` | — | 否 | `["target"]` | — | 可选。创建 worktree 时从顶层 gitignore 软链挂载中排除的条目名列表（默认排除 `target`，避免并发抢占 Rust 编译锁；`.git` 与 `.pi` 始终内置排除）。未被排除且成功挂载的工作树顶层软链目标会自动加入 Landlock 可写白名单；未挂载或被排除的外部目录如需可写，请配合 `sandbox_writable_paths` 显式放行。 |
| `implement_flow_timeout_secs` | — | 否 | 未设置 / `0`（无限制） | `PANEL_IMPLEMENT_FLOW_TIMEOUT_SECS` | 可选。Stage 3 `/pi-matt-implement-flow` 单次执行超时秒数；未设置或 `0` 表示无超时限制（支持 `>24h` 长时间编排与人工阻塞等待）。 |
| `idle_notify_min_turn_secs` | — | 否 | `30` | — | 可选。非托管会话（`pi` / OpenCode / Antigravity）从 `Running -> Idle` 触发交互空闲通知的最小回合时长（秒）；设为 `0` 表示每回合都发送通知。 |
| `long_tool_threshold_secs` | — | 否 | `3600` | — | 可选。非托管会话单次工具持续执行超过该秒数（默认 1 小时）时发出 `UnmanagedLongTool` 告警的阈值。 |
| `sandbox_mode` | — | 否 | `"auto"` | `PANEL_SANDBOX_MODE` | 可选。统一 Linux `Landlock` 托管沙箱策略：`auto`（支持则启用，否则降级告警）、`required`（不支持时 Fail-Closed）、`off`（关闭）。 |
| `sandbox_writable_paths` | — | 否 | `[]` | — | 可选。额外允许托管子进程写入的目录白名单（支持 `~/`），与 `[[projects]]` 中的同名配置取并集。工作树顶层挂载的软链目标（含二次指向 `<repo_root>` 外部的软链）会自动加入白名单，无需重复填写；仅在需要放行未挂载目录或 `worktree_exclude_symlinks` 排除的共享路径时配置。 |
| `max_acceptance_fix_attempts` | — | 否 | `2` | `PANEL_MAX_ACCEPTANCE_FIX_ATTEMPTS` | 可选。Stage 3 全局验收失败时的有界自动自修最大尝试次数。 |

> 注意：若同名环境变量存在且非空，环境变量优先级高于配置文件中的顶层字段。

---

## 3. 多项目字段说明（`[[projects]]`）

每个本地 Git 仓库对应一个 `[[projects]]` 配置块，用于把 Hub 上的项目与本地仓库绑定：

| 字段名 | 兼容别名 | 必填 | 默认值 | 获取 / 填写方式 |
| :--- | :--- | :---: | :--- | :--- |
| `project_id` | — | 是 | 无 | **必须由用户从 `panel-web` 控制台创建/查看项目后提供**（如 `project_0123456789abcdef`）。同一配置文件内不允许重复，**禁止编造**。 |
| `name` | — | 否 | 回退为 `project_id` | 控制台展示名称，通常使用仓库目录名或 `Cargo.toml`/`package.json` 中的项目名；启动或热重载时会同步至 Hub。 |
| `repo_root` | — | 是 | 无 | **可自动探测**。本地 Git 仓库根目录路径（支持 `~/` 展开）。该路径仅在本地使用，**不会上传到 Hub**。 |
| `target_branch` | — | 否 | `"main"` | **可自动探测**。Stage 4 验收签收后默认合入的本地分支名（可通过 `git symbolic-ref --short HEAD` 或检查 `main`/`master` 确认）。 |
| `acceptance_cmds` | `global_acceptance_cmds` | 否 | `[]` | **可自动探测并由用户确认**。Stage 4 在集成分支上执行的全局验收命令数组（字符串列表）。 |
| `sandbox_writable_paths` | — | 否 | `[]` | — | 可选。项目级额外沙箱可写路径，与顶层 `sandbox_writable_paths` 取并集。 |
| `max_acceptance_fix_attempts` | — | 否 | 继承顶层 | — | 可选。覆盖该项目在 Stage 3 全局验收红灯时的最大自修次数。 |

### `acceptance_cmds` 常见技术栈推断参考

智能体在检查 `repo_root` 下的项目文件后，可按以下规则建议 `acceptance_cmds`（最终以用户确认为准）：

- **Rust（存在 `Cargo.toml`）**：
  ```toml
  acceptance_cmds = [
    "cargo test --workspace",
    "cargo clippy --workspace --all-targets -- -D warnings",
  ]
  ```
- **Node / pnpm（存在 `pnpm-workspace.yaml` 或 `package.json`）**：
  ```toml
  acceptance_cmds = [
    "pnpm -r run typecheck",
    "pnpm -r run test",
  ]
  ```
- **Python（存在 `pyproject.toml` / `pytest.ini`）**：
  ```toml
  acceptance_cmds = [
    "pytest",
  ]
  ```
- **混合仓库 / 自定义脚本**：检查 `Makefile`、`justfile` 或 CI 配置（`.github/workflows/`）中的标准检查命令。

---

## 4. 智能体填写 SOP（标准操作流程）

当用户要求智能体填写或更新 `~/.panel/worker.toml` 时，请按以下步骤执行：

### 第 1 步：收集必须由用户提供的信息（严禁猜测）
向用户确认或索取以下信息（如已有现有配置则保留原值）：
1. `hub_base_url`（Hub 地址）
2. `worker_id`（工作节点 ID，可建议 `hostname`）
3. `node_token`（Hub 签发的 Node Token）
4. 每个要接入项目的 `project_id`（以及对应的本地仓库目录或范围）

### 第 2 步：自动探测本地环境与仓库信息
对本地环境执行只读探测：
1. 检查 `pi` 命令是否存在：`command -v pi`（确认 `pi_binary_path`）。
2. 检查目标仓库路径是否存在且为有效 Git 仓库：`git -C <repo_root> rev-parse --is-inside-work-tree`。
3. 确认默认分支：`git -C <repo_root> branch --list main master` 与当前分支 `git -C <repo_root> branch --show-current`。
4. 检查仓库根目录构建/测试配置文件（`Cargo.toml`、`package.json`、`pyproject.toml`、`Makefile` 等），生成建议的 `name` 和 `acceptance_cmds`。
5. 若工作电脑为 WSL 环境，确认仓库路径与 `worktrees_dir` **不在** `/mnt/<drive>`（9p 挂载下 Git 文件锁与 I/O 性能极差）。

### 第 3 步：生成配置文件并遵守内置 TOML 解析器约束
`panel-worker` 使用内置零依赖 TOML 解析器，生成配置时必须遵守：
- 仅使用 `#` 注释、顶层键值（或 `[worker]` / `[daemon]` 表头）以及 `[[projects]]` 数组表。
- **不要使用** TOML 内联表（如 `{ key = "val" }`）或未支持的自定义 `[section]`。
- 数组字段（如 `acceptance_cmds`）支持单行或多行字符串数组，字符串使用双引号 `"..."` 或单引号 `'...'`。

### 第 4 步：写入前校验清单
在写入 `~/.panel/worker.toml`（或用户指定路径）前逐项核对：
- [ ] `hub_base_url`、`worker_id`、`node_token`、`pi_binary_path` 均非空且非占位符。
- [ ] 所有 `[[projects]]` 的 `project_id` 非空且互不重复。
- [ ] 所有 `repo_root` 均指向真实存在的本地 Git 仓库根目录。
- [ ] `max_concurrent_sessions`（如设置）为正整数（`>= 1`）。
- [ ] 建议对 `~/.panel/worker.toml` 设置适当权限（包含 `node_token`，建议 `chmod 600 ~/.panel/worker.toml`）。

---

## 5. 完整配置模板

```toml
# ~/.panel/worker.toml
hub_base_url = "https://panel.example.com"
worker_id = "work-linux-01"
node_token = "node_replace_with_hub_issued_token"
pi_binary_path = "pi"
max_concurrent_sessions = 4

# 可选：自定义集中 Worktree 存储目录与 Stage 3 超时（0 或省略为无限制）
# worktrees_dir = "~/.panel/worktrees"
# implement_flow_timeout_secs = 0

# 可选：企业 TLS CA 证书与 L1 桥接扩展路径
# custom_ca_cert_path = "/etc/ssl/certs/corp-ca.pem"
# bridge_extension_path = "/opt/panel/packages/pi-panel-bridge/src/index.ts"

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
