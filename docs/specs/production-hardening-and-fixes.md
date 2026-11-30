# Panel 生产就绪加固与全链路验收修复 Spec（Production Hardening & Acceptance Fixes）

> **文档状态**：Ready for Execution — **All Design Decisions Confirmed via `/grill-with-docs`**（基线：`feat/panel-platform` @ `da8e97c`，衔接 Global `#01`–`#20`）  
> **目标**：清零验收审查中发现的全部 P0 阻断性缺陷、P1 安全/稳定性缺陷及高价值 P2 规范缺口，去除 `tests/e2e` 的 4 处 Harness 绕过，使 `panel-hub`、`solution-mcp`、`panel-worker`、`pi-panel-bridge` 与 `panel-web` 达到可构建、可部署、真实四阶段闭环可运行的交付标准。  
> **关联总纲**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md) · [master-execution-plan.md](file:///home/zd/panel/docs/specs/master-execution-plan.md) · `docs/adr/0001`–`0013`

---

## 1. Problem Statement（待修复的核心问题）

全仓 20 张首发工票（`#01`–`#20`）完成后，经过端到端代码与运行态验收，系统在真实生产运行层面存在五大类阻断问题：

1. **真实 Agent 与 L1 插件链路断连**：`PiDriver` 未向 `pi` 传入 `--extension`（且 `pi-panel-bridge` 缺少 `"pi"` 扩展清单）；Stage 2 的 `--tools read,grep,find,ls` 在真实 `@earendil-works/pi-coding-agent@1.7.0` 中会物理过滤掉 L1 扩展工具；Stage 2 Prompt 指示无 `bash` 权限的只读 Agent 发原始 HTTP POST 且丢弃了 6/7 的 `ProposalBody` 字段；手动终端会话无法发现 Worker 的随机端口与 `~/.panel/ipc.token`；单台工作电脑无法用单进程 `panel-worker` 同时管理多个本地项目。
2. **四阶段状态机与长轮询在真实二进制下必然中断**：
   * Hub 签发的 `project_<16 hex>` 触发 Worker L1 `high_entropy_token` 脱敏规则，导致 Stage 1 基线扫描必败；
   * `WorkerGateway::deliver_pending` 忽略 `dispatched_at_ms` 反复重发 Stage 2 指令，同时 `HubLink::flush` 拒绝发送纯 `ack_cmd_ids` 批次，真实 `Daemon::run` 会重复启动只读快照并崩溃；`HubLink::run` 丢弃 `ReconcileDirective` 且 `Daemon` 不上报 `active_sessions`；
   * 菱形/多波次 DAG 在首张工票合流后提前触发 Stage 4 并锁定 `stage4-offered`，过期 Bundle 滞留 `worker_event_log` 并在末票合流时重放导致 `SignedOffCommitMismatch`（ADR-0007 补遗）；
   * `projects.current_stage` 严格单调且终态不可回退，导致每个项目终生只能冻结执行 1 个 Brief；
   * Stage 2 `FailedDegraded -> Degrade to Single-Proposal DAG` 在 `ComparisonReport::validate()` 与 `ReportMismatch` 间死锁。
3. **`solution-mcp` 缺少可用真实推理后端与租户隔离**：默认 `sdk` 模式在 `agy_runner.py` 中执行无效的 `from antigravity import Client`；同时存在跨 Token IDOR、重启 `task_id` 冲突、已完成任务无限驻留内存、Panic 泄漏并发配额与外层超时跳过进程组强杀等问题。
4. **`panel-web` 无法构建/访问，且实时流在每个阶段转换处卡死**：无 `index.html`、无打包器（Vite）与 `build`/`dev` 脚本、全仓 0 个 CSS 文件、无静态资源托管或反向代理配置；无创建项目和发起第 2 个 Brief 的 UI 入口；`FreezeSpec` 未推送 `attention_card_resolved`，且 `SseStore` 不在阶段/轮次变更时拉取最新 Brief/Report/Tickets，导致 UI 必须反复手动刷新页面；`FleetMonitor` 按钮全禁用且无实时干预协议。
5. **安全红线、容器测试可移植性与运维交付缺口**：`git_ro_query` 可通过 `--contents=<path>` 读取宿主机任意文件；`tool-call-guard` 与 `pi@1.7.0` 路径解析不一致且漏防 `powershell` / Git 全局标志 / 大小写变体；`Sanitizer` 错用 `repo_root.parent()` 作 `home_dir` 且漏检带引号 `.env`、含 `/` 的 Base64、超长 JWT 与 JSON Key；6 项进程组测试在无 PID-1 reaper 的容器/沙箱中因检测 `/proc/{pid}` 存在而非状态非 `Z` 失败；缺少根 `README.md`、CI 工作流与部署模板。

---

## 2. Solution & Confirmed Architectural Decisions（全部已拍板冻结）

本轮修复通过 **12 张正交工票（Global `#21`–`#32`）** 按 4 个 Wave 交付，以下 8 项架构决策均已与指挥官确认冻结：

### D-H1. 协议向后兼容演进（`panel-protocol` — `#21`）
* 所有新增字段一律使用 `#[serde(default)]`，确保滚动升级与既有持久化 JSON 反序列化零破坏：
  * `brief_id: Option<String>` 加入 Stage 3 `WorkerEvent`（`TicketStatusChanged`, `TicketSucceeded`, `TicketFailed`, `HumanDecisionRequested`, `Tier2ApprovalRequested`）、`Tier2GateCheckRequest`、`Tier2ApprovalTarget`；
  * `gate_id: Option<String>`（或复用 `ask_id`）加入 `Tier2ApprovalRequestedEvent`，用于阻塞式 Tier 2 审批原路唤醒（ADR-0013）；
  * `all_ticket_ids: Vec<String>` 加入 `DispatchTicketCommand`，携带当前 Brief 冻结的完整工票 ID 列表，供 Worker 在首次派票时一次性写入 `expected/`，彻底消除 ADR-0007 补遗中的提前触发问题；
  * `degraded_single_proposal: bool` 加入 `ComparisonReport`：当 `fast_track == false && degraded_single_proposal == true && mcp_proposal.is_none()` 时，`ComparisonReport::validate()` 放行空 `reality_checks` / `mcp_steelman_strengths` / `rejected_from_mcp`；
  * 新增 `HubCommand::InjectFeedback(InjectFeedbackCommand { session_id, message })`，供 `FleetMonitor` 向运行中的托管 `pi` 会话实时注入 `steer` 反馈；
  * 新增 `WorkerEvent::ProjectSync(ProjectSyncEvent)`（或扩展 `BaselineScanned` 携带 `project_name`）用于多项目 Worker 自动声明/同步本地配置的项目（仅传 `project_id` + `name` + 脱敏基线，绝不传本地 `repo_root`）；新增 `WorkerEvent::AcceptanceFinalizeFailed`（携带冲突诊断，用于多 Brief Stage 4 合入 `main` 冲突时打开恢复卡片）；
  * `cwd: Option<String>` 加入 `AgentHeartbeatEvent` 与 `LocalIpcRequest::Heartbeat`；新增 `WorkerEvent::WslMountWarning`；
  * 导出 `panel_protocol::proposal_body_schema_json() -> String` 供 `solution-mcp` 直接传给 `agy --json-schema`；导出规范 `CARD_OPTION_*` 常量到 `schemas/typescript/`（ADR-0008 §7）。

### D-H2. 容器与沙箱兼容的进程存活性检测（`panel-process` — `#22`）
* 在 `panel-process` 导出 `is_process_alive(pid: u32) -> bool` 与 `wait_until_process_dead`（Linux 解析 `/proc/{pid}/stat` 最后一个 `')'` 后的状态字节，将 `'Z'` 与 `'X'` 判定为已终止），供 `panel-process`、`panel-worker` 与 `solution-mcp` 测试统一调用。

### D-H3. 多 Brief 并发模型与 Stage 4 严格完备性（`panel-hub` — `#23`, `#24`；ADR-0011）
* `WorkflowStage` 下沉至 `briefs.stage`；同一个 `Project` 允许多个 `RequirementBrief` 并发推进（各自拥有独立 `panel/<brief_id>/integration` 分支）。`projects.current_stage` 降为展示字段，不再阻断第 2+ 个 Brief 的 `freeze_spec` 或 `on_acceptance_bundle`。
* **Stage 4 合入 `main` 冲突策略**：若 Brief #2 执行 `FinalizeAcceptance` 合并入 `main` 时与先前合并的 Brief #1 冲突，Worker **绝不静默覆盖或改写已签收分支**，而是 fail-closed 回报 `AcceptanceFinalizeFailed`，由 Hub 打开恢复卡片供指挥官一键改选 `Accept & Tag`（`accept_and_tag`）或本地处理后重试。
* `TicketScheduler::on_acceptance_bundle` 严格校验 `bundle.ticket_reports` 覆盖该 Brief 全部工票且 `head_commit_sha` 匹配最新合流提交；残缺/过期 Bundle 拒绝并立即死信（`dead_lettered_at_ms`），永不重放。
* `WorkerGateway::deliver_pending` 仅下发 `dispatched_at_ms IS NULL AND acked_at_ms IS NULL` 的指令；`reconcile` 显式重排丢失指令；`HubLink::flush` 支持纯 `ack_cmd_ids` 批次。

### D-H4. `solution-mcp` 纯 Rust `AgyCliBackend`（`solution-mcp` — `#25`；ADR-0012）
* **彻底移除 Python Runner（`runners/agy_runner.py` 与 `AntigravitySdkBackend`）**，`solution-mcp` 成为纯 Rust 单二进制（零 Python 依赖，零新增 crates.io 外部依赖）。
* 默认后端 **`AgyCliBackend`**（`crates/solution-mcp/src/backend/agy_cli.rs`）通过 `tokio::process::Command` 在独立进程组（`process_group(0)` + RAII Drop Guard）与全新空临时目录（`tempfile::tempdir()`）中直接调用宿主机 `agy` CLI：
  * 固定参数：`--print --mode plan --disable-slash-commands --output-format text --json-schema <ProposalBody-schema>`（**不传** `--continue`/`--conversation`/`--resume`，保证每次均为全新单轮会话、零历史上下文膨胀）；
  * 专用隔离项目：`--project <SOLUTION_MCP_AGY_PROJECT>`（默认 `panel-solution-mcp`，不污染日常会话列表且保留宿主机 `agy` 登录态）；
  * 服务端固定环境变量：`SOLUTION_MCP_BACKEND=agy_cli|mock`（默认 `agy_cli`）、`SOLUTION_MCP_AGY_BINARY`（默认 `agy`）、`SOLUTION_MCP_AGY_MODEL`（可选 `--model`）、`SOLUTION_MCP_AGY_EFFORT`（可选 `--effort`）、`SOLUTION_MCP_AGY_PROJECT`（默认 `panel-solution-mcp`）。

### D-H5. `panel-web` 构建、样式与同源托管（`panel-hub` `#24` + `panel-web` `#29`, `#30`）
* `packages/panel-web` 引入 Vite + `@vitejs/plugin-react`、`index.html`、`vite.config.ts`（含 `/api` 开发代理）、`dev`/`build` 脚本与零依赖 CSS 设计系统（`src/styles.css`）。
* `panel-hub` 支持可选 `PANEL_HUB_WEB_DIST` 同源静态托管（`axum` + `tokio::fs` + canonicalize 防路径穿越 + SPA fallback），并附带 `deploy/Caddyfile` 生产 TLS 模板；Cookie **永远强制 `HttpOnly; Secure; SameSite=Lax`**（不提供降级不安全开关）。

### D-H6. 单进程多项目 Worker、`PiDriver` 扩展加载与全局并发上限（`panel-worker` `#26`, `#28` + `pi-panel-bridge` `#27`）
* **单进程多项目**：一台工作电脑跑 1 个 `panel-worker`，通过本地配置文件 `~/.panel/worker.toml`（可由 `PANEL_WORKER_CONFIG` 指定，支持 `SIGHUP` 热重载；采用零外部依赖的轻量解析器并兼容 `.json`，避免新增 `toml` crate；保留旧单项目 `PANEL_PROJECT_ID`/`PANEL_REPO_ROOT` 环境变量兼容）绑定多个项目（`project_id`, `name`, `repo_root`, `target_branch`, `acceptance_cmds`）。Worker 连接 Hub 时自动注册/同步所声明项目并上报各自脱敏基线（绝不上传本地 `repo_root`）。
* **全局并发保护**：`panel-worker` 通过信号量强制执行 `PANEL_MAX_CONCURRENT_SESSIONS`（默认 `4`，可在 `worker.toml` 配置 `max_concurrent_sessions`），超额派发在 Worker 本地排队等待。
* **`PiDriver` & L1 对齐**：`DaemonConfig` 支持 `PANEL_BRIDGE_EXTENSION` 并通过 `--extension <path>` 传入 `pi`；Stage 2 `--tools` 显式放行对应 L1 扩展工具（`read,grep,find,ls,git_ro_query,submit_stage2_explore|compare`）；`local_ipc` 写入 `0600` 的 `~/.panel/ipc.addr` 与 `~/.panel/ipc.token` 供非托管 `pi` 自动发现。

### D-H7. Tier 2 阻塞挂起原地放行 + 迟到授权兜底（`panel-protocol` `#21` + `panel-hub` `#24` + `panel-worker` `#26`/`#28` + `pi-panel-bridge` `#27`；ADR-0013）
* Stage 3 高危 Shell 命令触发 Tier 2 时，`POST /ipc/v1/tier2/gate-check` 在 Worker `DecisionInbox` 注册唯一 `gate_id` 等待器并阻塞挂起（上限 `600s`），上报 `Tier2ApprovalRequested { brief_id, gate_id, ... }`；指挥官批准/拒绝后，Hub 下发带精确 `answer_to: Some({ session_id, ask_id: Some(gate_id) })` 的 `DecisionReply`，Worker 原地唤醒并返回 `allow` / `deny`，`pi` 在原会话无缝继续，不丢上下文。
* **超时与重启兜底**：若 `600s` 超时或 Worker 重启，`gate-check` fail-closed 返回 `deny`；若指挥官此后仍批准卡片，Hub 走 Escalation Resume 并携带一次性 `(brief_id, ticket_id, normalized_command)` 授权（ADR-0009 兜底），避免决策作废。
* **`owned_paths` 越界硬拒绝**：超出 `owned_paths` 的 `write`/`edit` 永远立即硬拒绝，不进入阻塞审批；`bash` 写 Worktree 外文件的 OS 级/启发式沙箱明确不在本轮范围内（Out of Scope）。

### D-H8. `FleetMonitor` 托管会话实时干预（`#21`, `#24`, `#28`, `#30`）
* `POST /api/v1/sessions/{session_id}/feedback` 下发 `HubCommand::InjectFeedback`，Worker 找到对应运行中的托管 `PiSession` 调用 `RpcCommand::feedback`（`streamingBehavior: "steer"`）实时注入；`POST /api/v1/sessions/{session_id}/abort` 下发 `HubCommand::AbortSession` 中止并回收进程组；非托管会话仅观测不干预。

---

## 3. 最高层测试接缝（Highest-Level Testing Seams）

| 范围 | 最高层测试接缝 | 核心验证不变量 |
| :--- | :--- | :--- |
| **M1 契约 (`#21`)** | 公共纯函数校验 API + `export_schemas --check` | `brief_id`/`gate_id`/`all_ticket_ids`/`degraded_single_proposal`/`InjectFeedback`/`ProjectSync`/`AcceptanceFinalizeFailed`/`cwd`/`WslMountWarning` 向后兼容；`proposal_body_schema_json()` 与 `CARD_OPTION_*` 导出一致；空白 `ticket_id` 与无 `mcp_proposal` 非降级报告被拒。 |
| **进程组 (`#22`)** | `panel-process` Linux `/proc/{pid}/stat` 存活性探测 | 在容器/无 reaper PID namespace 中，被 `SIGKILL` 变为 `Z` 状态的孙进程被准确识别为已死，全部进程组测试全绿。 |
| **Hub (`#23`, `#24`)** | Axum HTTP/SSE 路由接缝 + 真实临时 SQLite WAL + 桩 `solution-mcp` | `deliver_pending` 不重发已派发指令；同项目双 Brief 并发冻结/执行/验收无死锁；Stage 4 合入冲突开恢复卡片；Stage 2 降级单方案成功进入 `WaitDecision`；残缺 Stage 4 Bundle 被拒并死信；`Tier2ApprovalGate` 携带 `gate_id` 精确下发 `DecisionReply`；`FreezeSpec` 推 `attention_card_resolved`；后台 MCP 驱动推 SSE 且重启恢复；静态托管阻断 `..` 穿越。 |
| **MCP (`#25`)** | `POST /mcp` JSON-RPC 端点 + 真实可执行 stub `agy` CLI 子进程管道 | 跨 Token 读写/refine 拒绝；UUID `task_id`；`AgyCliBackend` 传 `--print --mode plan --disable-slash-commands --output-format text --json-schema --project`、在空临时目录运行并完成 1 次自修；超时/Drop 必杀进程组且管道受字节上限保护；零 Python 依赖。 |
| **Worker & L1 (`#26`, `#27`, `#28`)** | 真实临时 Git 多 Worktree + `127.0.0.1` IPC + `PiDriver` 子进程 + L1 Extension Host | `project_<16 hex>` 放行基线扫描；`worker.toml` 多项目自动同步与 `SIGHUP` 重载；全局并发上限排队；Tier 2 阻塞挂起原地放行 + 超时 fail-closed + 迟到一次授权兜底；`owned_paths` 越界即时硬拒；`InjectFeedback` 实时 `steer` 注入；`git_ro_query` 防 `--contents` 与软链；`Daemon::run` 消费 `ReconcileDirective`、不重复跑 Stage 2、不提前锁死菱形 Stage 4、干净关停。 |
| **Web (`#29`, `#30`)** | `pnpm --filter panel-web build` + React Testing Library + `SseStore` | Vite 生产构建产出 `dist/index.html` + CSS；创建/查看多项目、并发多 Brief 切换与新建、全阶段 SSE 零刷新联动、`SpecStudio` 失败恢复、`PipelineDagBoard` 折叠日志 + `Accept & Tag`、`FleetMonitor` 实时 `Inject Feedback` / `Abort Session` 与 WSL 告警。 |
| **E2E (`#31`)** | 真实 `panel-hub` + `solution-mcp` + `Daemon::run` + 临时 Git + 真实 `SseStore` | 0 个 SQLite 改写、0 个预写 `expected/`、0 个自定义轮询去重循环、0 次强制断连重连 SSE；四阶段闭环、双项目 `worker.toml` 自动注册、同项目并发双 Brief（含 Stage 4 冲突恢复）、Tier 2 阻塞原地放行、`InjectFeedback`、`AgyCliBackend`（stub `agy`）与 `PANEL_HUB_WEB_DIST` 全通过。 |

---

## 4. 工票依赖拓扑图（Hardening Ticket DAG）

```mermaid
flowchart TD
    subgraph Wave1["Wave 1: 协议契约与进程存活性底座"]
        T21["#21 FIX-T1: panel-protocol 契约扩展、校验加固与常量/Schema 导出"]
        T22["#22 FIX-T2: panel-process 容器安全进程存活性检测"]
    end

    subgraph Wave2["Wave 2: 四大子系统核心并行修复 (100% 正交)"]
        T23["#23 FIX-T3: panel-hub 存储(多 Brief/会话/死信)、鉴权与网关防重发"]
        T25["#25 FIX-T5: solution-mcp 纯 Rust AgyCliBackend、删 Python Runner 与 IDOR 修复"]
        T26["#26 FIX-T6: panel-worker Sanitizer、hub_link、阻塞 Tier2 IPC 与 PiDriver"]
        T27["#27 FIX-T7: pi-panel-bridge 清单、沙箱加固、阻塞 Tier2 钩子与非托管发现"]
    end

    subgraph Wave3["Wave 3: 状态机编排、多项目 Daemon 与前端构建底座"]
        T24["#24 FIX-T4: panel-hub 并发多 Brief/降级/Stage4/Tier2回复/Fleet路由与静态托管"]
        T28["#28 FIX-T8: panel-worker 多项目 worker.toml、并发上限、Stage2 Prompt 与关停"]
        T29["#29 FIX-T9: panel-web Vite 构建、CSS 样式与 SseStore 实时全量同步"]
    end

    subgraph Wave4["Wave 4: 视图完善、E2E 去绕过验收与运维交付"]
        T30["#30 FIX-T10: panel-web 视图补齐 (项目/恢复/Accept&Tag/实时 Fleet 控制)"]
        T31["#31 FIX-T11: tests/e2e 去除 4 处绕过与全链路真实闭环验收"]
        T32["#32 FIX-T12: README、部署模板、CI 工作流与架构文档对齐"]
    end

    T21 --> T23
    T21 --> T25
    T22 --> T25
    T21 --> T26
    T22 --> T26
    T21 --> T27

    T21 --> T24
    T22 --> T24
    T23 --> T24
    T25 --> T24

    T21 --> T28
    T22 --> T28
    T26 --> T28

    T21 --> T29
    T24 --> T29

    T29 --> T30

    T24 --> T31
    T25 --> T31
    T27 --> T31
    T28 --> T31
    T29 --> T31
    T30 --> T31

    T31 --> T32
```

---

## 5. 12 张正交修复工票清单（Global `#21`–`#32`）

> **并发隔离保证**：同一 Wave 内任意无依赖边的两张工票，其 `owned_paths`（含 `Cargo.lock` 与 `pnpm-lock.yaml`）**完全正交**，可在独立 Git Worktree 中由不同 Agent 并行执行而零冲突合流。

| 序号 | 工票 ID | 标题 | Blocked by | 覆盖决策 / 问题 | 独占路径 (`owned_paths`) |
| :---: | :--- | :--- | :--- | :--- | :--- |
| **21** | **FIX-T1** | Protocol 契约扩展、阻塞 Tier2/`InjectFeedback`、校验加固与导出 | `—` | D-H1/D-H7/D-H8/P0-6/P0-8/P1-6/P2-5 | `crates/panel-protocol/**`, `schemas/**` |
| **22** | **FIX-T2** | 容器安全进程组存活性辅助函数与测试修复 | `—` | D-H2 / 6 项进程组测试失败 | `crates/panel-process/**` |
| **23** | **FIX-T3** | Hub 存储层（`briefs.stage`/会话/死信）、鉴权加固与网关防重发 | `21` | D-H3/P0-5/P0-7/P1-3/P1-7/P1-8/P2-6 | `crates/panel-hub/src/auth.rs`, `crates/panel-hub/src/db.rs`, `crates/panel-hub/src/worker_gateway.rs` |
| **24** | **FIX-T4** | Hub 并发多 Brief/降级/Stage4/阻塞 Tier2 回复/Fleet 路由与静态托管 | `21, 22, 23, 25` | D-H3/D-H5/D-H7/D-H8/P0-6..P0-12/P1-3..P1-9 | `crates/panel-hub/Cargo.toml`, `crates/panel-hub/src/lib.rs`, `crates/panel-hub/src/main.rs`, `crates/panel-hub/src/workflow_engine.rs`, `crates/panel-hub/src/mcp_client.rs`, `crates/panel-hub/src/web_api.rs`, `crates/panel-hub/src/attention_ranker.rs`, `Cargo.lock` |
| **25** | **FIX-T5** | `solution-mcp` 纯 Rust `AgyCliBackend`、删除 Python Runner 与安全加固 | `21, 22` | D-H4/ADR-0012/P0-10/P1-1/P1-2/P2-4 | `crates/solution-mcp/**`, `Cargo.lock` |
| **26** | **FIX-T6** | Worker 脱敏、`hub_link`、阻塞 Tier2 `local_ipc` 与 `PiDriver` 扩展加载 | `21, 22` | D-H6/D-H7/P0-1/P0-2/P0-4/P0-5/P0-9/P1-2..P1-10 | `crates/panel-worker/src/sanitizer.rs`, `crates/panel-worker/src/baseline_scanner.rs`, `crates/panel-worker/src/hub_link.rs`, `crates/panel-worker/src/local_ipc.rs`, `crates/panel-worker/src/drivers/**` |
| **27** | **FIX-T7** | `pi-panel-bridge` 清单、沙箱加固、阻塞 Tier2 钩子与非托管自动发现 | `21` | D-H6/D-H7/P0-1/P1-1..P1-3/P1-8/P2-8 | `packages/pi-panel-bridge/**` |
| **28** | **FIX-T8** | Worker 多项目 `worker.toml`、并发上限、Stage2 Prompt、冲突恢复与关停 | `21, 22, 26` | D-H3/D-H6/D-H7/D-H8/P0-1/P0-3/P0-5/P0-6/P0-9/P1-5..P1-12 | `crates/panel-worker/src/lib.rs`, `crates/panel-worker/src/main.rs`, `crates/panel-worker/src/daemon.rs`, `crates/panel-worker/src/worktree_mgr.rs`, `crates/panel-worker/src/explore_compare_runner.rs`, `crates/panel-worker/src/verify_loop.rs`, `crates/panel-worker/src/owned_paths.rs` |
| **29** | **FIX-T9** | `panel-web` Vite 构建体系、CSS 样式系统与 `SseStore` 实时全量同步 | `21, 24` | D-H5/P0-11/P0-12/P1-11 | `packages/panel-web/package.json`, `packages/panel-web/tsconfig.json`, `packages/panel-web/vitest.config.ts`, `packages/panel-web/index.html`, `packages/panel-web/vite.config.ts`, `packages/panel-web/src/styles.css`, `packages/panel-web/src/index.tsx`, `packages/panel-web/src/App.tsx`, `packages/panel-web/src/api/**`, `packages/panel-web/src/lib/**`, `packages/panel-web/test/App.test.tsx`, `packages/panel-web/test/AppNavigation.test.tsx`, `packages/panel-web/test/client.test.ts`, `packages/panel-web/test/events.test.ts`, `packages/panel-web/test/sse_store.test.ts`, `packages/panel-web/test/protocol_types.test.ts`, `packages/panel-web/test/support/**`, `pnpm-lock.yaml` |
| **30** | **FIX-T10** | `panel-web` 视图完善（建项目/Stage2 恢复/`Accept & Tag`/实时 Fleet 控制） | `29` | D-H8/P0-12/P1-11/P2 | `packages/panel-web/src/views/**`, `packages/panel-web/test/AttentionInbox.test.tsx`, `packages/panel-web/test/AuthAndTokens.test.tsx`, `packages/panel-web/test/FleetMonitor.test.tsx`, `packages/panel-web/test/PipelineDagBoard.test.tsx`, `packages/panel-web/test/SpecStudio.test.tsx` |
| **31** | **FIX-T11** | `tests/e2e` 去除 4 处 Harness 绕过与全链路真实闭环验收 | `24, 25, 27, 28, 29, 30` | E2E Findings 1–4 + 全部新契约闭环 | `tests/e2e/**`, `scripts/test-all.sh`, `package.json` |
| **32** | **FIX-T12** | 根目录 `README.md`、部署模板、CI 工作流与架构文档对齐 | `31` | 运维交付与文档对齐 | `README.md`, `deploy/**`, `.github/workflows/**`, `docs/architecture.md` |

---

## 6. 最终验收门禁（Hardening Release Gate）

全部 12 张工票合入后，必须一次性满足以下硬门禁方可签收发布：
1. `bash scripts/test-all.sh` 在无特权容器/沙箱及标准 Linux 主机上均 **0 失败、0 警告**（含 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`export_schemas --check`、`pnpm -r typecheck`、`pnpm -r test`、`pnpm --filter panel-web build`）。
2. `tests/e2e` 不含任何 SQLite 直写 `project_id`、不含 `Stack::expect_tickets` 预写、不含绕过 `Daemon::run` 的自定义去重循环、不含中途强制断连重连 SSE 的绕过代码。
3. 使用真实 `PANEL_HUB_WEB_DIST=packages/panel-web/dist` 启动 `panel-hub` 可在浏览器完整打开带样式的控制台，并无刷新完成「Worker `worker.toml` 自动注册多项目 → 并发双 Brief（含 Stage 2 降级与 Stage 4 冲突恢复）→ Tier 2 阻塞原地放行 → `FleetMonitor` 实时 `Inject Feedback` / `Abort Session`」全流程。
