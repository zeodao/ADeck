# `tests/e2e` —— 工作区端到端集成测试套件

本套件启动一个或多个多模块临时 Git 仓库、一个 Hub（SQLite WAL，通过一次性 CA 提供 TLS 服务）、一个 `solution-mcp`（配合可控 runner 或桩 `agy` CLI）、一个 Worker（`panel_worker::Daemon::run`，即 crate 自身的生产主循环）通过 `127.0.0.1` IPC 驱动真实的 `pi --mode rpc` 子进程，并让控制台状态存储直接对接真实的 Hub 进程。

```text
src/support/repo.rs        真实临时仓库：三个 Rust 模块、scripts/check.sh 验证命令、worktree/合并/冲突
src/support/certs.rs       一次性 CA 与 localhost 叶子证书，确保 Worker↔Hub 走真实 TLS
src/support/gate.rs        可断开的 TCP 转发器：场景 4 用于模拟网络中断与恢复
src/support/hub.rs         通过 TLS 暴露的 panel_hub::router，并在 Worker 侧挂接报文探针
src/support/tap.rs         线缆探针：记录跨越各边界的请求与轮询响应
src/support/mcp.rs         通过 HTTP 暴露的 solution_mcp::McpServer，可控 runner + 探针
src/support/worker.rs      panel_worker::Daemon::run（WAL、IPC、worktree、PiDriver、runners）
src/support/pi_script.rs   scripted-pi 子进程执行的脚本及其留存记录
src/support/fixtures.rs    Stage 1/2 载荷：需求简报、基线事实、方案、菱形 DAG、对比报告
src/support/stack.rs       供各测试场景驱动的完整启动平台
src/bin/scripted_pi.rs     确定性 scripted-pi（pi --mode rpc）：stdin/stdout 真实 JSONL、真实 Git 操作，
                           并通过 L1 桥接扩展路由 Stage 2 / Tier 2 调用（见下文）
tests/scenario1_…          四阶段闭环、双方案对比与菱形 DAG
tests/scenario2_…          Turn 内脱敏器/校验器自修复红线
tests/scenario3_…          无人工介入的 Phase A 与 Phase B 自愈闭环
tests/scenario4_…          网络断连、离线 WAL 缓冲与重连状态对齐重放
tests/scenario5_…          纯 Rust AgyCliBackend（agy --print 桩、空 cwd、1 次重试）
tests/scenario6_…          PANEL_HUB_WEB_DIST 同源静态托管与路径穿越拦截
tests/scenario7_…          多项目 worker.toml 自动同步、并发需求、Stage 2 降级及 Stage 4 Accept & Tag 冲突恢复
tests/scenario8_…          原地阻塞式 Tier 2 审批与 InjectFeedback 实时引导
web/                       套件的 TypeScript 部分：panel-web SSE 状态库在单次不中断 SSE 会话下
                           对接真实 panel-hub；web/bridge/ 则加载 packages/pi-panel-bridge 并运行
                           Stage 2 工具（submit_stage2.ts）或 tool_call 钩子（tool_call_gate.ts）
```

**替换了什么，没有替换什么。** 仅替换了 Agent 内部的模型本身（场景 1–4、7–8 中的 `scripted-pi`，以及场景 5 中的确定性 `agy` 可执行桩）。生产路径上的其余所有组件均为真实交付代码——Hub 是基于 SQLite WAL 的 `panel_hub::router`，MCP 服务端是带有作业管理器的 `solution_mcp::McpServer`，Worker 是派生真实子进程的 `panel_worker::Daemon::run`，Stage 2 提交与 Tier 2/所有权检查均经由真实的 L1 扩展 `packages/pi-panel-bridge`，仓库也是真实的 Git 仓库。脚本化子进程替代的是 `pi` 的**模型**，而非 `pi` 的扩展宿主：它以 Node 进程运行桥接扩展（`web/bridge/submit_stage2.ts` 与 `web/bridge/tool_call_gate.ts`），携带会话自身的 `PANEL_*` 环境变量加载扩展工厂，并执行该 profile 注册的工具或 `tool_call` 钩子——其判定结果由子进程严格按 `pi` 的方式遵从。

## 现有测试框架边界与刻意取舍

此前记录的 4 项缺陷（Stage 2 指令重复投递、`project_<16 hex>` L1 误报、菱形 DAG 过早触发 Stage 4 报价、`FreezeSpec` 缺失 `attention_card_resolved`）均已在产品 crate 中修复，对应的临时绕过代码也已从 `tests/e2e` 中移除。其余测试框架设计均为有意划定的边界：

1. **场景 3 Part B 直接驱动 `VerifyLoop::run_ticket`。** `TicketDAGDraft::validate()` 本身就禁止 Hub 冻结两个 `owned_paths` 重叠的并发工票，因此通过 Hub 冻结的图不可能触及并发工票的 Phase B 合并冲突。此场景使用的验证器、合并锁、冲突诊断、引导提示词与重试预算均为生产代码，运行在相同的真实仓库与 `scripted-pi` 之上（决策依据：`docs/adr/0010-…` D14）。
2. **控制台测试腿拥有独立的沙箱。** `tests/e2e/web` 会自行拉起 `panel-hub` 进程，并在 TypeScript 中以 `fast_track` 简报模拟 Worker 侧，断言在单次不中断的 SSE 会话中完成 Stage 1–4 的实时状态更新。它会调用 `cargo build -p panel-hub`（遵循 `CARGO_TARGET_DIR`），因此运行 `pnpm -r test` 除 Node 外同样需要 Rust 工具链。
3. **L1 桥接由 Node 进程而非 `pi` 直接运行。** `web/bridge/submit_stage2.ts` 与 `web/bridge/tool_call_gate.ts` 通过 `web/bridge/host.ts` 携带会话的 `PANEL_*` 环境变量加载 `packages/pi-panel-bridge`。未在此覆盖的仅为 `pi` 自身的扩展加载器与模型循环；`packages/pi-panel-bridge` 自身的单元测试套件已覆盖加载器垫片。
4. **场景 4 直接从 SQLite 文件读取 Hub 的已应用事件账本。** “每个 `(worker_id, seq_id)` 仅被摄取一次”是针对 `worker_event_log` 表的约束，该表未暴露 HTTP 路由，因此场景 4 在重放完成后直接检查 `worker_event_log`。
