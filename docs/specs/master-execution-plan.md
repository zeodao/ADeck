# 全局主执行计划、跨模块工票 DAG 与全链路验收标准（Master Execution Plan）

> **关联总纲**：[architecture.md](file:///home/zd/panel/docs/architecture.md) · [GLOSSARY.md](file:///home/zd/panel/GLOSSARY.md)  
> **各模块详细实施 Spec**：
> * [M1 `panel-protocol` 实施 Spec 与工票](file:///home/zd/panel/docs/specs/m1-panel-protocol.md)
> * [M2 `panel-hub` 实施 Spec 与工票](file:///home/zd/panel/docs/specs/m2-panel-hub.md)
> * [M3 `solution-mcp` 实施 Spec 与工票](file:///home/zd/panel/docs/specs/m3-solution-mcp.md)
> * [M4 `panel-worker` 实施 Spec 与工票](file:///home/zd/panel/docs/specs/m4-panel-worker.md)
> * [M5 `panel-web` 实施 Spec 与工票](file:///home/zd/panel/docs/specs/m5-panel-web.md)
> * [M6 `agent-plugins` 实施 Spec 与工票](file:///home/zd/panel/docs/specs/m6-agent-plugins.md)
> * [Stage 2 双方案独立生成与证据化对比融合专题 Spec](file:///home/zd/panel/docs/specs/stage2-dual-proposal.md)

---

## 1. 全局最高层测试接缝汇总（`/to-spec` System-Wide Testing Seams）

遵循 `/to-spec` 的“最少、最高层测试接缝（Highest-Level Seam）”原则，全系统 6 大模块的自动化验证收敛在以下 **6 个最高层外部行为接缝**（不测私有内部函数、不写刷覆盖率的形式化断言）：

| 模块 | 最高层测试接缝（Highest-Level Seam） | 核心验证不变量（External Behavior Invariants） |
| :--- | :--- | :--- |
| **M1 `panel-protocol`** | **公共纯函数 API 与导出 JSON Schema 边界** (`can_transition_to`, `TicketDAGDraft::validate`, `ComparisonReport::validate`, `export_schemas --check`) | 状态机合法/非法迁移矩阵（含 `fast_track` 与两阶段验证必经路径）、DAG 环路与并发 `owned_paths` 冲突检测、有据驳回 `<REPO_ROOT>/...` 强制校验、Rust ↔ TS JSON Schema 100% 往返兼容。 |
| **M2 `panel-hub`** | **Axum HTTP/SSE 路由服务接缝** (`tower::ServiceExt::oneshot` + 真实临时 SQLite WAL + 桩 `solution-mcp` HTTP 服务) | 三域凭证跨界拒绝与吊销、25s Long-Poll 唤醒/超时、`(worker_id, seq_id)` 幂等去重、断线 `ReconcileSnapshot` 恢复、`BlindMcpClient` 0 字节 `WorkerProposal` 泄露、`round + 1` 旧卡片 `Superseded`、Stage 3 菱形 DAG 拓扑自动解锁与 Attention ROI 排序。 |
| **M3 `solution-mcp`** | **JSON-RPC HTTP 端点与受控子进程管道接缝** (`POST /mcp` + 真实 OS `stdin/stdout` Runner 子进程) | 独立域 C Bearer Token 与 `429` 并发配额、`deny_unknown_fields` 防锚定拒绝、异步任务超时进程组强杀（零僵尸进程）、`assumptions` 必填校验与 1 次自动 Schema 错误重试自修。 |
| **M4 `panel-worker`** | **真实临时 Git 多 Worktree + `127.0.0.1` IPC + 自定义 CA HTTPS 回路接缝** | 三层 `Sanitizer`（放行 40+ 行契约签名、100% 拦截密钥/内网 IP/`>15 行` 控制流实现代码并重写 `<REPO_ROOT>`）、只读快照 Worktree (`chmod -R a-w`) 与主工作区零干扰、Phase A 越界/单测失败自动回灌、Phase B `IntegrationMergeLock` 并发合流冲突自愈。 |
| **M5 `panel-web`** | **视图组件 + `sse_store` + Mock REST/SSE 传输接缝** | Attention Inbox 按分数降序与 Quick Batch 批处理、`Superseded` 卡片实时消除、`SpecStudio` 必选 `open_questions` 门控与 `TicketDAGDraft` 微调提交、Stage 3/4 状态联动与托管/非托管会话区分展示。 |
| **M6 `agent-plugins`** | **L2 子进程 `stdin/stdout` JSONL 管道接缝 + L1 Extension Host 对接本地 IPC HTTP 服务接缝** | L2 `Stage2ReadOnly` 物理卸载写/bash 工具（`--tools read,grep,find,ls`）、L1 `submit_stage2_*` 收到 `422` 在同一 Turn 内返回 `isError: true` 自修、L1 `tool_call` 同步阻断 `owned_paths` 越界写入、托管会话静默普通生命周期事件防双通道竞态。 |

---

## 2. 全局工票依赖拓扑图（Cross-Module Tracer-Bullet Ticket DAG）

```mermaid
flowchart TD
    subgraph Wave1["Wave 1: 契约与基础层 (M1 Protocol)"]
        M1T1["#01 M1-T1: 状态机枚举、迁移守卫与核心领域结构"]
        M1T2["#02 M1-T2: TicketDAGDraft 拓扑校验器与对比报告不变量"]
        M1T3["#03 M1-T3: 上下行通信帧、本地 IPC 契约与 TS/Schema 导出器"]
        M1T1 --> M1T2 --> M1T3
    end

    subgraph Wave2["Wave 2: 各模块核心底座并行开发 (M2 / M3 / M4 / M6)"]
        M2T1["#04 M2-T1: Hub SQLite WAL 存储与三域鉴权"]
        M2T2["#05 M2-T2: Hub 25s Long-Poll 网关、幂等事件流与 Reconcile"]
        M3T1["#08 M3-T1: MCP Bearer 鉴权、异步 JobManager 与工具端点"]
        M3T2["#09 M3-T2: SolutionBackend 抽象层与 Antigravity SDK Runner"]
        M4T1["#10 M4-T1: Worker 三层确定性 Sanitizer 与基线扫描器"]
        M4T2["#11 M4-T2: Worker 企业代理 hub_link 与 local_ipc 服务"]
        M6T1["#14 M6-T1: L2 AgentDriver Trait 与 PiDriver (--mode rpc)"]
        M6T2["#15 M6-T2: L1 pi-panel-bridge 扩展插件"]

        M1T3 --> M2T1 --> M2T2
        M1T3 --> M3T1 --> M3T2
        M1T2 --> M4T1
        M1T3 --> M4T2
        M4T1 --> M4T2
        M1T3 --> M6T1
        M4T2 --> M6T2
    end

    subgraph Wave3["Wave 3: 四阶段工作流编排与前端决策控制台合流 (M2 / M4 / M5)"]
        M2T3["#06 M2-T3: Hub Stage 2 双方案状态机与防锚定 BlindMcpClient"]
        M2T4["#07 M2-T4: Hub Stage 3 工票 DAG 调度器与 Attention Ranker"]
        M4T3["#12 M4-T3: Worker worktree_mgr 与 Stage 2 只读探索/对比执行器"]
        M4T4["#13 M4-T4: Worker Stage 3 两阶段 verify_loop 与集成分支锁"]
        M5T1["#16 M5-T1: Web 强类型 API/SSE 状态层与登录/Token 管理页"]
        M5T2["#17 M5-T2: Web Attention Inbox 首屏与 Quick Batch"]
        M5T3["#18 M5-T3: Web Discuss & Spec Studio (双方案对比与拆票微调)"]
        M5T4["#19 M5-T4: Web Stage 3 DAG 看板、Stage 4 签收台与 Fleet Monitor"]

        M2T2 --> M2T3 --> M2T4
        M4T2 --> M4T3 --> M4T4
        M6T1 --> M4T3
        M2T1 --> M5T1
        M5T1 --> M5T2
        M2T4 --> M5T2
        M5T1 --> M5T3
        M2T3 --> M5T3
        M5T1 --> M5T4
        M2T4 --> M5T4
    end

    subgraph Wave4["Wave 4: 全链路端到端集成验收"]
        E2E["#20 INT-T1: 四阶段端到端闭环、三层脱敏红线与断线/冲突自愈演练"]
        M3T2 --> E2E
        M4T4 --> E2E
        M6T2 --> E2E
        M5T2 --> E2E
        M5T3 --> E2E
        M5T4 --> E2E
    end
```

---

## 3. 全局 20 张 Tracer-Bullet 工票拆解清单（`/to-tickets` Breakdown）

> **并发隔离保证**：同一 Wave 内任意两张无依赖关系的工票，其 `owned_paths` 完全正交，可在独立 Git Worktree 中由不同 Agent 并行开发而零冲突合流。

| 序号 | 工票 ID | Title（简明标题） | Blocked by（前置阻塞工票） | What it delivers（端到端交付行为） | 独占路径 (`owned_paths`) |
| :---: | :--- | :--- | :--- | :--- | :--- |
| **01** | **M1-T1** | 状态机枚举、迁移守卫与核心领域结构 | None (can start immediately) | 交付四阶段、`Stage2SubState`（含 `fast_track` 分支）、`TicketStatus`（强制两阶段验证必经路径）纯函数迁移守卫及 Stage 1~4 核心领域数据结构。 | `crates/panel-protocol/Cargo.toml`<br>`crates/panel-protocol/src/lib.rs`<br>`crates/panel-protocol/src/state.rs`<br>`crates/panel-protocol/src/domain.rs` |
| **02** | **M1-T2** | `TicketDAGDraft` 拓扑校验器与对比报告不变量 | `M1-T1` | 交付 `TicketDAGDraft::validate()`（环路检测、悬空依赖检测、可并发工票 `owned_paths` 重叠冲突检测）与 `ComparisonReport::validate()`（Steelman 及 `<REPO_ROOT>/...` 有据驳回校验）。 | `crates/panel-protocol/src/dag.rs`<br>`crates/panel-protocol/src/validation.rs` |
| **03** | **M1-T3** | 上下行通信帧、本地 IPC 契约与 TS/Schema 导出器 | `M1-T1`, `M1-T2` | 交付 Hub↔Worker 通信信封、`ReconcileSnapshot`、防锚定 MCP 工具入参 Schema、本地 IPC `422` 违规响应结构，以及生成 `.schema.json` 和 `.d.ts` 的 `export_schemas` CLI。 | `crates/panel-protocol/src/wire.rs`<br>`crates/panel-protocol/src/ipc.rs`<br>`crates/panel-protocol/src/bin/export_schemas.rs`<br>`schemas/**` |
| **04** | **M2-T1** | Hub SQLite WAL 存储层与三域鉴权中间件 | `M1-T1`, `M1-T3` | 交付 `panel-hub` SQLite WAL 表结构、Web 用户 Argon2id 登录/速率限制/CSRF 会话中间件，以及 Worker `Node Token` SHA-256 鉴权与一键吊销。 | `crates/panel-hub/Cargo.toml`<br>`crates/panel-hub/src/lib.rs`<br>`crates/panel-hub/src/main.rs`<br>`crates/panel-hub/src/db.rs`<br>`crates/panel-hub/src/auth.rs` |
| **05** | **M2-T2** | Worker `25s` Long-Polling 网关、幂等事件流与 Reconcile | `M2-T1` | 交付持久化 `outbox_commands`、`25s` 长轮询下发、`(worker_id, seq_id)` 严格幂等事件接收与断线重连 `ReconcileSnapshot` 双向状态对齐。 | `crates/panel-hub/src/worker_gateway.rs` |
| **06** | **M2-T3** | Hub Stage 2 双方案状态机与防锚定 `BlindMcpClient` | `M2-T2`, `M1-T2` | 交付 Stage 2 双盲/快车道流转、编译期签名级隔离 `WorkerProposal` 的 `BlindMcpClient`、`FailedDegraded` 降级恢复，以及 `round + 1` 打回重跑时旧 `AttentionCard` 自动置为 `Superseded`。 | `crates/panel-hub/src/workflow_engine.rs`<br>`crates/panel-hub/src/mcp_client.rs` |
| **07** | **M2-T4** | Hub Stage 3 工票 DAG 调度器、Attention Ranker 与 Web API | `M2-T3` | 交付 `SpecFrozen` 工票图实例化、上游工票完成后自动解锁派发下游就绪工票、`AttentionCard` ROI 动态打分排序、Quick Batch 批量审批与 Web REST + SSE 接口。 | `crates/panel-hub/src/attention_ranker.rs`<br>`crates/panel-hub/src/web_api.rs` |
| **08** | **M3-T1** | MCP Bearer 鉴权、配额限流、异步 `JobManager` 与工具端点 | `M1-T1`, `M1-T3` | 交付 `solution-mcp` 独立域 C Token 鉴权、并发配额限制（`429`）、异步任务状态机，以及 `submit_solution` / `get_solution_status` / `refine_solution` JSON-RPC 端点。 | `crates/solution-mcp/Cargo.toml`<br>`crates/solution-mcp/src/lib.rs`<br>`crates/solution-mcp/src/main.rs`<br>`crates/solution-mcp/src/token_auth.rs`<br>`crates/solution-mcp/src/job_manager.rs`<br>`crates/solution-mcp/src/mcp_server.rs` |
| **09** | **M3-T2** | `SolutionBackend` 抽象层、输出自修包装器与 Antigravity SDK Runner | `M3-T1` | 交付 `SolutionBackend` Trait、强制 `assumptions` (`verified_in_repo \| inferred`) 与单次 Schema 错误自动重试的包装器、子进程超时强杀无僵尸残留的 `AntigravitySdkBackend` 与 `agy_runner.py`。 | `crates/solution-mcp/src/backend/**`<br>`crates/solution-mcp/runners/**` |
| **10** | **M4-T1** | Worker 三层确定性 `Sanitizer` 与项目基线扫描器 | `M1-T1`, `M1-T2` | 交付三层确定性脱敏引擎（密钥/高熵拦截、`<REPO_ROOT>`/`<HOME>` 路径重写与内网地址拦截、放行纯契约签名但拦截 `>15 行` 控制流实现代码）与 `RepoBaselineFacts` 扫描器。 | `crates/panel-worker/Cargo.toml`<br>`crates/panel-worker/src/lib.rs`<br>`crates/panel-worker/src/main.rs`<br>`crates/panel-worker/src/sanitizer.rs`<br>`crates/panel-worker/src/baseline_scanner.rs` |
| **11** | **M4-T2** | Worker 企业代理 `hub_link` 与 `127.0.0.1` `local_ipc` 服务 | `M1-T3`, `M4-T1` | 交付支持系统/自定义 CA 与 `HTTPS_PROXY` 的 `25s` Long-Poll 客户端、本地离线 SQLite WAL 事件缓冲队列、重连 `ReconcileSnapshot` 上报，以及 `127.0.0.1` (`0600` `ipc.token`) 同步校验 IPC 服务。 | `crates/panel-worker/src/hub_link.rs`<br>`crates/panel-worker/src/local_ipc.rs` |
| **12** | **M4-T3** | `worktree_mgr` (WSL 守卫/只读快照) 与 Stage 2 执行器 | `M4-T2`, `M6-T1` | 交付 WSL `/mnt/*` 性能检测、Stage 2 独立脱离只读快照 Worktree (`chmod -R a-w`) 生命周期管理，以及驱动只读 `pi` 完成 Stage 2.1/2.3 的 `explore_compare_runner`。 | `crates/panel-worker/src/worktree_mgr.rs`<br>`crates/panel-worker/src/explore_compare_runner.rs` |
| **13** | **M4-T4** | Stage 3 两阶段 `verify_loop`、集成分支锁与 Stage 4 验收包 | `M4-T3` | 交付 `panel/<brief_id>/integration` 集成分支管理、Phase A（`owned_paths` 越界检查 + `verify_cmds` + 3 次自动回灌自修）、Phase B（持 `IntegrationMergeLock` 合流自检与冲突回灌自愈）及 Stage 4 `AcceptanceBundle` 生成。 | `crates/panel-worker/src/verify_loop.rs` |
| **14** | **M6-T1** | L2 `AgentDriver` Trait 与 `PiDriver` (`pi --mode rpc`) | `M1-T1`, `M1-T3` | 交付 L2 `PiDriver`，按角色切换 `--tools read,grep,find,ls` 与 `PANEL_*` 环境变量，通过 `stdin/stdout` JSONL 驱动会话、回灌修复指令并在超时/中止时清理进程组。 | `crates/panel-worker/src/drivers/**` |
| **15** | **M6-T2** | L1 `pi-panel-bridge` 扩展插件 (Turn 内自修/越界阻断/手动探针) | `M1-T3`, `M4-T2` | 交付 `git_ro_query`、`submit_stage2_explore`/`compare`（收到 `422` 在当前 Turn 内返回 `isError: true` 自修）、`ask_human_decision`、`tool_call` `owned_paths` 同步阻断及非托管手动会话心跳探针。 | `packages/pi-panel-bridge/**` |
| **16** | **M5-T1** | Web 强类型 API/SSE 状态层与登录/Token 管理页 | `M1-T3`, `M2-T1` | 交付基于 M1 `.d.ts` 的 REST 客户端、SSE 实时增量状态 Store，以及登录鉴权和 Worker `Node Token` 签发/吊销视图。 | `packages/panel-web/package.json`<br>`packages/panel-web/tsconfig.json`<br>`packages/panel-web/src/index.tsx`<br>`packages/panel-web/src/App.tsx`<br>`packages/panel-web/src/api/**`<br>`packages/panel-web/src/views/AuthAndTokens.tsx` |
| **17** | **M5-T2** | Web Attention Inbox 首屏与 Quick Batch 批处理 | `M5-T1`, `M2-T4` | 交付按 `priority_score` 排序的决策卡片流、解锁下游工票数徽章、同构 Tier 1 卡片 Quick Batch 一键批处理，以及 `Superseded` 卡片 SSE 实时移除。 | `packages/panel-web/src/views/AttentionInbox.tsx` |
| **18** | **M5-T3** | Web Discuss & Spec Studio (双方案融合对比与拆票微调) | `M5-T1`, `M2-T3` | 交付 Stage 1 基线辅助拟定区与 `Fast-Track` 开关、Stage 2 结论优先双方案对比视图、必选 `open_questions` 门控、`TicketDAGDraft` 微调编辑器及批准/打回/降级交互。 | `packages/panel-web/src/views/SpecStudio.tsx` |
| **19** | **M5-T4** | Web Stage 3 工票 DAG 看板、Stage 4 签收台与 Fleet Monitor | `M5-T1`, `M2-T4` | 交付工票拓扑状态图（含 Phase A/B 与集成分支锁高亮）、Stage 4 `AcceptanceBundle` 脱敏证据链签收台，以及区分托管/手动 `pi` 会话的 `FleetMonitor`。 | `packages/panel-web/src/views/PipelineDagBoard.tsx`<br>`packages/panel-web/src/views/FleetMonitor.tsx` |
| **20** | **INT-T1** | 全链路四阶段端到端闭环、三层脱敏红线与断线/冲突自愈演练 | `M3-T2`, `M4-T4`, `M6-T2`, `M5-T2`, `M5-T3`, `M5-T4` | 在同一集成测试沙箱内串联 Hub + MCP + Worker + L1/L2 + Web Store + 临时 Git 仓库，完整跑通 Stage 1~4 闭环、脱敏拦截自修、并发合流冲突自愈与断网 Reconcile 恢复。 | `tests/e2e/**` |

---

## 4. Wave 4 全链路集成工票详细规范（`INT-T1` / Global `#20`）

### Ticket `INT-T1` (Global `#20`): End-to-End Four-Stage Closed Loop, Sanitizer Redline & Fault Self-Healing Verification

**What to build:**  
Deliver the workspace-wide end-to-end integration test suite (`tests/e2e/`) that boots `panel-hub` (SQLite WAL), `solution-mcp` (with controlled runner), `panel-worker` (connected over HTTPS with custom CA to Hub and over `127.0.0.1` IPC to L1 `pi-panel-bridge` / scripted `pi --mode rpc`), and `panel-web` state store against a real temporary multi-module Git repository, verifying the complete `Discuss → Specify → Implement → Accept` lifecycle and all fault-recovery/security redlines.

**Blocked by:** `M3-T2`, `M4-T4`, `M6-T2`, `M5-T2`, `M5-T3`, `M5-T4`  
**Blocks:** Final Release Sign-Off  
**Status:** `ready-for-agent`

**Scope & Verification Metadata:**
* `owned_paths`: `["tests/e2e/**"]`
* `verify_cmds`:
  * `cargo test --workspace`
  * `pnpm -r typecheck`
  * `pnpm -r test`

**Acceptance Criteria (验收标准):**
- [ ] **Scenario 1 (Full 4-Stage Dual-Proposal & Diamond DAG Happy Path)**:
  1. Worker scans the temp Git repo and uploads sanitized `RepoBaselineFacts` (`<REPO_ROOT>` paths);
  2. Commander freezes a `RequirementBrief` (`fast_track = false`);
  3. Worker runs Stage 2.1 in a detached read-only snapshot worktree (`chmod -R a-w`) while a dirty file exists in the main working tree;
  4. Hub calls `solution-mcp` with zero `WorkerProposal` bytes on the wire;
  5. Worker runs Stage 2.3, verifies assumptions, records `mcp_steelman_strengths` and `<REPO_ROOT>/...` `rejected_from_mcp`, and submits a diamond `TicketDAGDraft` (`T1 -> (T2, T3) -> T4`);
  6. Commander resolves `open_questions` and approves `SpecFrozen`;
  7. Worker executes `T1`, then concurrently executes `T2` and `T3` in separate worktrees, passes Phase A and Phase B into `panel/<brief_id>/integration`, unlocks and executes `T4`, uploads sanitized `AcceptanceBundle`, and merges into `main` upon Stage 4 `FinalizeAcceptance`.
- [ ] **Scenario 2 (In-Turn Sanitizer & Validator Self-Repair Redline)**:
  * During Stage 2.1/2.3, the agent's first `submit_stage2_explore` call intentionally includes a simulated secret (`sk-proj-...`), a private IP (`10.20.30.40`), and a 20-line `if/match/return` function body; `local_ipc` returns `422`, L1 `pi-panel-bridge` returns `isError: true` in-turn, the agent fixes all three violations on its second tool call in the same session, and a wire tap on `panel-hub` confirms `0` secret, private IP, raw absolute path, or `>15`-line implementation code leaks ever reached the Hub.
- [ ] **Scenario 3 (Phase A Failure & Phase B Merge Conflict Self-Healing Without Human Interruption)**:
  * In Stage 3, concurrent tickets `T2` and `T3` produce a unit test failure in Phase A and a Git merge conflict on `panel/<brief_id>/integration` in Phase B; `verify_loop` automatically feeds both failures back to the respective `pi` sessions, both self-heal within the retry budget (`<= 3`), and zero blocking `AttentionCard` items are generated in the Attention Inbox.
- [ ] **Scenario 4 (Network Disconnect, Offline WAL Buffering & Reconcile Recovery)**:
  * While the Worker is mid-execution, the Hub connection is severed; Worker buffers events in local SQLite WAL; upon reconnection, `POST /api/v1/worker/reconcile` and `POST /api/v1/worker/events` replay all buffered events idempotently by `(worker_id, seq_id)` with zero duplicate commands or lost state transitions.

---

## 5. 全链路里程碑验收门禁（Milestone Acceptance Gates）

1. **Gate 1 — 契约与三层脱敏安全底座门禁（完成 `M1-T1..T3` + `M4-T1`）**
   * `cargo run -p panel-protocol --bin export_schemas -- --check` 零差异通过；
   * `Sanitizer` 100% 放行 40+ 行纯 Trait/Struct 接口契约签名，100% 拦截密钥、内网 IP/域名及 `>15 行` 带控制流的函数实现体，并自动完成 `<REPO_ROOT>` 路径替换。
2. **Gate 2 — Stage 1 → Stage 2 双盲探索、对比融合与拆票门禁（完成 `M2-T1..T3` + `M3-T1..T2` + `M4-T2..T3` + `M6-T1..T2` + `M5-T1,T3`）**
   * 只读快照 Worktree 零写入污染；L1 `submit_stage2_*` Turn 内 `422` 打回自修闭环跑通；`BlindMcpClient` 物理隔离 `WorkerProposal`；`SpecStudio` 审批直接冻结无环 `TicketDAGDraft`。
3. **Gate 3 — Stage 3 并发 Worktree 两阶段自检与 Stage 4 验收门禁（完成 `M2-T4` + `M4-T4` + `M5-T2,T4` + `INT-T1`）**
   * 工票按 DAG 拓扑自动解锁派发；L1 `tool_call` 与 Phase A 双重阻断 `owned_paths` 越界修改；Phase A 测试失败与 Phase B 集成分支合并冲突在预算内自动回灌 `pi` 自愈；Stage 4 脱敏 `AcceptanceBundle` 签收合流全绿。
