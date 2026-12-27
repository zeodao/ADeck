# Multi-Agent Control Plane — 宏观架构与模块边界设计文档

> **文档状态**：Stage 1.6（宏观架构、四阶段闭环与六大模块边界冻结版）  
> **目标**：冻结系统拓扑、六大模块职责边界、跨模块接口契约、鉴权体系、四阶段无缝衔接机制与多 Agent 扩展模型；各模块具体开发计划、接口定义、工票拆解与高价值测试通过标准详见 `docs/specs/` 下的模块 Spec。

---

## 0. 使用人愿景与最初目标（Why We Build This）

### 0.1 使用人痛点与角色定位
本软件的使用人是一名同时推进多个研发任务、重度依赖 AI 编码 Agent（当前主力为 `pi`）的开发者。在多 Agent 并行工作时，核心痛点并非“AI 写得不够快”，而是**人的注意力被严重割裂**：
* 多个 Agent 分散在不同终端与项目目录中运行，人需要频繁切换窗口、翻看日志、回答琐碎确认；
* 缺乏跨项目的“人工介入优先级排序”，真正卡住主线的阻塞项容易被低价值提示淹没；
* 若缺乏强制流程约束，Agent 容易跳过设计直接动手改代码，导致返工率高、验收标准模糊；
* 工作电脑处于受限网络（无法直连 Google 及部分外网强模型能力），而个人外网主机拥有更强的算力与方案规划资源，双端能力割裂。

### 0.2 使用人愿景（North Star）
**把开发者从“同时伺候多个 AI 的终端操作员”，升级为“高杠杆 AI 研发团队的指挥官（Human-on-the-Loop）”。**

无论身处何处，打开一个安全的 Web 面板即可掌控所有项目与 Agent：
* AI 在工作电脑后台沿着严谨的工程流水线自主拆解、编码、合流与自检纠偏；
* 人类只把精力集中在**最值得人拍板的少数节点**（需求对齐、方案选型与工票门控、高危拦截与最终验收），并且面板已经替你排好了“当下最该先处理哪一件”。

### 0.3 最初目标（初心与 V1 底线，防止后续迭代偏航）
一切模块设计必须服务于以下 4 条不可动摇的初始目标：
1. **最大化减少人工介入**：实现阶段常规报错（编译、单测、Lint、结构校验、脱敏违规、分支合流冲突）优先由本地自检闭环自动消化，不轻易打扰人。
2. **只为真正需要人的事排序**：建立统一的 **Attention Inbox**，把阻塞待决事项按“解锁价值/紧迫度/决策成本”清晰排序。
3. **固化可预测的研发工作流**：强制贯彻 `需求讨论 → 探索/双方案对比/工票拆解门控 → 并发实现与集成分支自检 → 验收归档` 四步法；Stage 2 先由工作电脑 Worker 实地探索并出方案，再由外网 `solution-mcp` 基于脱敏事实独立出方案（或对简单需求走 Fast-Track），最后交回 Worker 依据真实代码权威判断、融合高价值设计并直接产出可执行的 `TicketDAGDraft`。
4. **率先跑通 `pi` 闭环并留出扩展底座**：以 `pi` 作为第一个完整支持的 Agent（通过 L1/L2 插件实时感知状态与结构化交互，绝不靠 Git 猜测运行态），同时在架构上为接入更多 Agent（如 Claude Code、Codex 等）预留标准接口。

---

## 1. 设计目标与核心工程约束

1. **低人为介入 + 决策优先**：将人工从“盯终端”解放为“按 ROI 处理高杠杆决策”（Spec 与工票门控、阻塞卡点、最终签收），局部报错由本地自动验证闭环消化。
2. **无缝衔接的四阶段工作流**：
   * **Stage 1 `Discuss`（基于项目基线画像的需求讨论）**：借助 Worker 预先同步的脱敏项目基线缓存（`RepoBaselineFacts`），在 `panel-web` 对齐模块边界与目标，冻结 `RequirementBrief`（可选标记 `fast_track = true/false`）。
   * **Stage 2 `Specify`（只读快照探索 + 双盲方案对比 + `/grill-with-docs` 与本地 `.scratch/` 物化）**：Worker 在受 `worktrees_dir` 托管的只读快照 Worktree（并镜像活跃 `.scratch/*/spec.md`）中探索代码并提交初稿 → 外网 `solution-mcp` 隔离初稿独立出方案（并在后续对话澄清轮次中传入脱敏 `clarified_constraints`） → Worker 结合 `grill_ledger` 与证据核查假设、融合优胜设计并产出 `TicketDAGDraft` 与 `DomainDocDraft`（`GLOSSARY.md`、`docs/adr/NNNN-*.md`）；进入 `WaitDecision` 时仅将 `.scratch/<brief_id>/{spec.md,domain-doc-draft.md,issues/*.md}` 物化到 `repo_root/.scratch/`（不提前修改受跟踪的 `GLOSSARY.md` 或 `docs/adr/`），支持无状态只读 `SpecQuery`（失败时返回明确错误文本 `SpecQueryResult.error`）与逐题 `recommended` / `allow_custom_answer` 决策后冻结 `SpecFrozen`。
   * **Stage 3 `Implement`（隔离集成 Worktree + 会话级 `/pi-matt-implement-flow` 编排）**：冻结后由 `PrepareImplementFlowBranch` 直接在 `<worktrees_dir>/<project_id>/<brief_id>-integration`（可配置 `worktrees_dir`，默认 `~/.panel/worktrees/`）基于 `refs/heads/<target_branch>` 创建隔离 `IntegrationWorktree`，无需在 `repo_root` 执行 `git checkout`，也不再因开发者未提交的工作树改动以 `PreFlightDirtyTree` 阻断；在其内部镜像 `.scratch/<brief_id>/` 并先提交 `GLOSSARY.md` 与 `docs/adr/` 到 `panel/<brief_id>/integration` 后，由 `ImplementFlowScheduler`（`DispatchImplementFlow`）与 `ImplementFlowRunner` 启动会话模式 `/pi-matt-implement-flow`（默认无超时阻塞等待，可通过 `implement_flow_timeout_secs` 配置）。**停轮 ≠ 结束（`ADR-0021`）**：以 pi `agent_settled` 为"停止"判定点，settle 时若台账未完成且 `ActiveSubagentProbe`（读 pi-subagents 生命周期工件）探得活跃 detached 子代理则保活会话、不发卡、等待原生唤醒；无活跃子代理且台账未完成才发一次性兜底卡，且暂停期间不杀会话（仅 `ProcessExited` 真退出才走死会话 `PausedForHuman`），活体空闲会话的 `DecisionReply` 经 `send_prompt` 原地注入续跑；存在在途 L1 ask 或被取消时抑制重复兜底卡；未捕获异常退出则上报 `ImplementFlowFailed`；断线重连 `reconcile` 会区分活跃与崩溃的 Stage 3 会话，崩溃恢复开出提供 `Cold Resume Stage 3` 与 `Cancel Requirement` 的 `DegradedRecovery` 卡；任意在途需求还可通过 `CancelBrief`（`POST /api/v1/briefs/{brief_id}/cancel` 或卡片删除级联）即时中止会话、清除工作树并转入 `Cancelled`（见 `docs/adr/0014-stage3-delegates-to-implement-flow-session.md`、`docs/adr/0015-stage2-domain-docs-land-locally-before-worktree-branch.md`、`docs/adr/0016-worktrees-root-and-isolated-integration-worktree-lifecycle.md`、`docs/adr/0017-unbounded-implement-flow-sessions-and-reconcile-safety.md`、`docs/adr/0021-host-session-lifetime-and-active-subagent-liveness.md`）。
   * **Stage 4 `Accept`（脱敏证据链验收、分支感知 `LocalMerge` 与返工/归档闭环）**：在进入 Stage 4 前，Stage 3 末尾先执行有界 **Acceptance Self-Repair**（`ADR-0022`）：在 `WorkflowStage::Implement` 内运行 `Stage 4 Target Preflight` 与 `global_acceptance_cmds`，通过 `AcceptanceGateStatus`（`checking` / `repairing` `k/N`）实时投影进度；若失败且未耗尽 `max_acceptance_fix_attempts`（默认 `2`）且集成分支有新提交推进，则将失败摘要回注 `ImplementFlowSession` 原地或经 Cold Resume 自修，直至通过或熔断后再发出 `ImplementFlowCompleted` 与 `AcceptanceBundle`；Worker 侧所有受管会话与 `global_acceptance_cmds` 均受统一 Linux `Landlock` **Managed Session Sandbox** 约束（全盘可读、仅白名单可写），且支持通过 `POST /api/v1/projects/{project_id}/inspect` 或 `panel-worker doctor` 运行零 LLM 确定性 **Project Health Inspection**（不产生 `AttentionCard`）；用户批签 `accept_and_merge` 后执行分支感知合并——若 `repo_root` 当前 cleanly 检出于 `target_branch` 则原地 `git merge` 同步工作区、索引与 `HEAD`（若目标检出区脏则以 `AcceptanceFinalizeFailed` 快速拒绝而不覆盖用户工作区），若处于其他分支则采用 detached CAS 更新目标分支；合入完成后自动归档 `.pi/matt-implement/<brief_id>/`、将 `.scratch/<brief_id>/spec.md` 标记为 `Merged`、移除 `stage4-offered` 并清理需求属主工作树且重扫 `target_branch` 基线；亦支持 `Reject & Rework`（`CARD_OPTION_STAGE4_REJECT_AND_REWORK` → `ReworkStage4`）带审阅意见恢复 `/pi-matt-implement-flow`。
3. **双域物理隔离与三层确定性脱敏**：
   * **外网区（Hub 侧，可公网访问）**：运行 B/S 管控面板（`panel-hub` + `panel-web`）与方案生成 MCP 服务（`solution-mcp`），具备外网与强模型访问能力，**不接触企业私有业务实现源码**。
   * **内网/工作电脑区（Worker 侧，Linux / WSL）**：运行本地执行守护进程（`panel-worker`）与编码 Agent（首发 `pi`），持有本地代码库与构建测试环境，**仅主动出站连接外网 Hub**，不开放入站端口；所有出站数据强制经过三层确定性 `sanitizer`（密钥凭证层、路径与内网指纹层、控制流实现源码块拦截层）。
4. **L1/L2 职责分明的实时状态感知**：
   * **L2（`PiDriver` via `pi --mode rpc`）**：托管会话的**唯一生命周期与状态流权威通道**（进程管控、`stdin/stdout` JSONL 事件流）。生命周期事件新增 `agent_settled`（`SessionSettled`，"本轮 agent 不再行动"，是托管 Stage 3 保活/暂停/完成判定的依据）与驱动合成的 `ProcessExited`（仅 stdout 关闭时发出）；`agent_end`（`SessionEnded`）语义不变。JSONL 事件流本身**不携带 `seq_id`**：单调递增的 `seq_id` 属于 `panel-protocol` 的 `WorkerEventEnvelope`，由 `hub_link` 在事件持久化进本地 WAL 队列时分配，是 Hub 侧 `(worker_id, seq_id)` 幂等去重的唯一序列（见 `docs/adr/0002-event-sequence-lives-at-the-upload-boundary.md`）。
   * **L1（`pi-panel-bridge` & `panel-unmanaged-bridge`）**：在托管会话中负责**注入控制面结构化工具**（如 Stage 2 产物提交工具、人工求助工具 `ask_human_decision`），并通过 `PANEL_ORCHESTRATOR_PID` / `PI_SUBAGENT_CHILD` 识别并隔离 `pi-subagents` 子进程；在非托管手动终端会话（`pi`、OpenCode、Antigravity `hooks.json` + Stdio MCP，可通过 `panel-worker install-bridges` 一键全局安装、`PANEL_UNMANAGED=0` 退出）中提供 `ask_human_decision` / `notify_human`（经全量 L1–L3 `Sanitizer` 门控）、`AgentRunState::Idle` 轮次空闲上报（携带可选 `agent_session_id` 会话身份；worker 在探测到活跃 detached 子代理时将 `Idle` 压回活跃态，`ADR-0021`）与 `pid` 存活监督，未绑定仓库的目录自动归入每节点唯一的 `AnonymousProject`（`anon:<worker_id>`，`ADR-0018`）。
5. **企业代理友好的标准通信**：
   * 工作电脑采用 `HTTPS POST + HTTPS Long-Polling`（服务端轮询超时固定为 **`25s`**，低于企业代理 30~60s 空闲断连阈值）。（注：`WSS` 可选加速通道为 **Future Work**，当前已交付版本使用 `HTTPS POST + 25s Long-Poll` + `SSE`。）
   * TLS 客户端默认加载系统根证书库（`rustls-native-certs`）并支持配置 `custom_ca_cert_path` / `PANEL_HUB_CA_CERT` 与 `HTTPS_PROXY`，兼容企业 TLS 解密网关。
6. **三域鉴权彻底隔离**：Web 账号登录、Worker 节点通信、MCP 服务调用使用完全独立的凭证体系。

---

## 2. 系统总体拓扑

```mermaid
flowchart TB
    subgraph External["外网侧主机（暴露 HTTPS 端口）"]
        Proxy["TLS 反向代理 (Caddy / Nginx)"]
        Web["panel-web (M5: TypeScript B/S UI)"]
        Hub["panel-hub (M2: Rust 主控中心)"]
        DB[("SQLite 状态库 (WAL)")]
        MCP["solution-mcp (M3: Rust MCP Server)"]
        SolBackend["SolutionBackend 抽象层"]
        AGY["AgyCliBackend (纯 Rust: agy --print 子进程)"]
        OtherSol["其他方案后端 (MockBackend / 扩展接口)"]
        GitArc[("外部 Git 仓库 (Future Work: 可选脱敏进度归档)")]

        Proxy --> Web
        Proxy --> Hub
        Proxy --> MCP
        Hub <--> DB
        Hub -->|"Bearer Token / 内部调用"| MCP
        MCP --> SolBackend
        SolBackend --> AGY
        SolBackend -.-> OtherSol
        Hub -.->|"Future Work"| GitArc
    end

    subgraph WorkPC["工作电脑（Linux / WSL，仅主动出站）"]
        Worker["panel-worker (M4: Rust 单二进制守护进程)"]
        Sanitizer["三层确定性脱敏网关 (Sanitizer)"]
        Worktree["Worktree 预检 & ImplementFlowRunner (/pi-matt-implement-flow)"]
        L2["L2 驱动层 (M6: PiDriver --mode rpc)"]
        L1["L1 扩展插件 (M6: pi-panel-bridge 工具注入/子进程隔离/手动探针)"]
        PiManaged["托管 pi 会话 (只读探索 / SpecQuery / ImplementFlow 编排)"]
        PiManual["手动终端 pi 会话"]

        Worker --> Sanitizer
        Worker --> Worktree
        Worker --> L2
        L2 <-->|"JSONL stdin/stdout (权威状态流)"| PiManaged
        PiManaged <-->|"结构化提交工具 / Tier 2 拦截"| L1
        PiManual -->|"生命周期 Hook + 心跳"| L1
        L1 <-->|"127.0.0.1 HTTP + ipc.token"| Worker
    end

    Sanitizer -->|"HTTPS POST + 25s Long-Poll (Node Token + 系统/自定义 CA)"| Proxy
```

---

## 3. 六大模块边界与职责定义

采用 Monorepo 管理契约与代码：

```text
/home/zd/panel/
├── crates/
│   ├── panel-protocol/      # M1: 跨模块共享契约、状态机枚举与 Schema 定义
│   ├── panel-hub/           # M2: 外网 B/S 主控服务端
│   ├── solution-mcp/        # M3: 外网方案生成 MCP 服务
│   └── panel-worker/        # M4: 工作电脑执行守护进程
├── packages/
│   ├── panel-web/           # M5: TypeScript B/S 管控前端
│   └── pi-panel-bridge/     # M6: pi 原生扩展插件 (TypeScript)
└── docs/
    ├── architecture.md      # 宏观架构与模块边界总纲
    └── specs/               # 各模块详细 Spec、接口定义、工票与测试标准
```

### M1：`panel-protocol`（Rust Shared Crate + JSON Schema / TypeScript 类型导出）
* **定位**：全系统的契约单一事实来源（Single Source of Truth），**零 I/O、零网络、零数据库依赖**。
* **核心职责**：
  * 定义四阶段工作流状态枚举（含 `WorkflowStage::Cancelled`、Stage 2 子状态 `WorkerExploring` / `McpSolving` / `WorkerComparing` / `WaitDecision` / `SpecFrozen` / `FailedDegraded` 与 Stage 3 工票状态 `Pending` / `Ready` / `Running` / `VerifyingTicket` / `MergingIntegration` / `Succeeded` / `Blocked` / `Failed`）。
  * 定义项目基线与 Stage 2 双方案契约：`RepoBaselineFacts`、`RequirementBrief`、`SanitizedRepoFacts`、`WorkerProposal`、`McpProposal`、`TicketDAGDraft`、`ComparisonReport`、`OpenQuestion`（含 `recommended` 与 `allow_custom_answer`）、`DomainDocDraft`、`SpecQueryResult`（含 `error` 字段）、`SubmitSolutionArgs`（含 `clarified_constraints`）。
  * 定义 Stage 3/4 执行与验收契约：`ImplementFlowLedgerSnapshot`、`AcceptanceBundle`、`VerifyReport`，以及 `CARD_OPTION_STAGE4_REJECT_AND_REWORK`、`CARD_OPTION_STAGE3_COLD_RESUME`、`CARD_OPTION_CANCEL_BRIEF`。
  * 定义 Worker 上下行指令帧（`HubCommandEnvelope` 含 `RunSpecQuery`、`PrepareImplementFlowBranch`（携带 `domain_doc_draft` 与 `base_commit_sha`）、`DispatchCompare`（携带 `grill_ledger` 与 `domain_doc_draft`）、`DispatchImplementFlow`、`ReworkStage4`、`FinalizeAcceptance`、`CancelBrief`；`WorkerEventEnvelope` 含 `SpecQueryAnswered`、`ImplementFlowLedgerUpdated`、`ImplementFlowCompleted`、`ImplementFlowFailed`、已退场的历史兼容事件 `PreFlightDirtyTree`、单调 `seq_id`、`ack_cmd_ids` 与 `ReconcileSnapshot`）。
  * 定义 `AttentionCard` 及其优先级打分输入结构、`solution-mcp` 工具入参/出参结构，并提供 JSON Schema 导出器供 Rust 与 TypeScript 双端编译期/运行期校验。
* **详细规范**：参见 [m1-panel-protocol.md](file:///home/zd/panel/docs/specs/m1-panel-protocol.md)。

### M2：`panel-hub`（Rust 主控中心，外网侧）
* **定位**：全局状态机引擎、认证中心、注意力排序器与 Worker 通信网关。
* **核心职责**：
  * `auth`：三域凭证管理（Web 用户 Argon2id + Cookie Session；Worker `Node Token`；MCP 调用端配置）。
  * `workflow_engine`：驱动每个 `RequirementBrief` 各自独立的 `WorkflowStage`（ADR-0011，支持同一项目下多需求并发推进），从 `Discuss` → `Specify`（支持标准双盲对比流、降级单方案流 `FailedDegraded -> Degrade to Single-Proposal`、`fast_track` 快车道与 `/grill-with-docs` 澄清约束注入 `clarified_constraints` / `grill_ledger`）→ `Implement` → `Accept` / `Cancelled` 的完整迁移与持久化。
  * `attention_ranker`：计算所有待决 `AttentionCard` 的动态优先级分、提供 `TicketGraph` DAG 代数（传递下游阻塞数 $N_{\text{downstream}}$ 与就绪工票计算），并按 `ADR-0025` 将 `QuickBatch` 收敛至纯知晓通知（`UnmanagedNotification` 与只读非 `pi` `UnmanagedInteractiveIdle`）。
  * `web_api`：面向 `panel-web` 提供 REST API（含同源静态托管 `PANEL_HUB_WEB_DIST`、`GET /api/v1/briefs/{brief_id}/rounds`、`GET /api/v1/briefs/{brief_id}/rounds/{round}`、`POST /api/v1/briefs/{brief_id}/spec-query`、`POST /api/v1/briefs/{brief_id}/cancel`、`DELETE /api/v1/attention-inbox/{card_id}?cancel_brief=true`、`POST /api/v1/attention-inbox/dismiss-notices` 纯通知跨项目一键清空以及 `POST /api/v1/sessions/{id}/feedback`）与 SSE 实时增量事件流；对 `Stage3BlockedQuestion` / `UnmanagedHumanQuestion` 支持 `CARD_OPTION_CUSTOM_DECISION` 自由回答（要求非空 `note`，经 `DecisionReply` 下发）；其 `ImplementFlowScheduler` 在 `SpecFrozen` 后下发 `PrepareImplementFlowBranch`（使用项目配置的 `default_target_branch` 与 `domain_doc_draft`）与 `DispatchImplementFlow`，接收 `ImplementFlowLedgerUpdated` / `ImplementFlowCompleted` / `ImplementFlowFailed` / `HumanDecisionRequested`（仅向活体会话投递 `DecisionReply`，对崩溃重建会话开出含 `stage3_cold_resume` 与 `cancel_brief` 的 `DegradedRecovery` 卡），并处理 Stage 4 签收（`accept_and_merge`、`accept_and_tag` 与 `Stage4Rework` → `ReworkStage4`）。
  * `worker_gateway`：提供 `25s` HTTPS Long-Polling 指令下发、事件批量接收（按 `(worker_id, seq_id)` 幂等去重）与断线重连 `ReconcileSnapshot` 状态对齐（包含对活跃/失联 `ImplementFlow` 会话的准确判别）。
  * `mcp_client`：调用 `solution-mcp`，**在编译期签名与运行期载荷层面强制隔离 `WorkerProposal`**。
* **详细规范**：参见 [m2-panel-hub.md](file:///home/zd/panel/docs/specs/m2-panel-hub.md)。

### M3：`solution-mcp`（Rust MCP 服务 + 可插拔方案后端，外网侧）
* **定位**：受独立 Bearer Token 保护的外网高阶方案生成 MCP 服务。
* **核心职责**：
  * `mcp_server`：暴露 `submit_solution`、`get_solution_status`、`refine_solution` 三个 MCP 工具。
  * `token_auth`：独立 Bearer Token 鉴权与配额限流。**逐次调用的持久化审计日志尚未实现**：观测手段是进程级 `stderr` 诊断输出（鉴权失败、配额拒绝、以及每次任务状态迁移，见 `crates/solution-mcp/src/diagnostics.rs`）与 `JobManager` 内的任务记录；`token_auth` 只校验摘要，不持久化 `token_id`（见 `docs/adr/0004-mcp-invocation-audit-is-not-shipped.md`）。
  * `job_manager`：异步任务队列与超时管控，防止强推理长耗时拖垮 HTTP 连接。
  * `solution_backend`：定义 `SolutionBackend` Trait；首发实现 `AgyCliBackend`（纯 Rust 无 Python 依赖，每次任务在隔离空临时目录与独立进程组中执行 `agy --print --mode plan --disable-slash-commands --output-format text --json-schema ... --project ...`，无历史会话标志，经 `ValidatingBackendWrapper` 校验并支持 1 次 Schema 自修重试；见 `docs/adr/0012-solution-mcp-uses-pure-rust-agy-cli-backend.md`），并内置 `MockSolutionBackend` 用于确定性测试。
* **详细规范**：参见 [m3-solution-mcp.md](file:///home/zd/panel/docs/specs/m3-solution-mcp.md)。

### M4：`panel-worker`（Rust 守护进程，工作电脑 Linux / WSL）
* **定位**：工作电脑上的本地调度器、Worktree 隔离沙盒、两阶段验证执行器与出站脱敏网关。
* **核心职责**：
  * `hub_link`：支持系统 CA / 自定义 CA / `HTTPS_PROXY` 的出站客户端，内置本地 SQLite/WAL 离线事件缓冲队列与 `25s` Long-Polling 循环；支持通过 `worker.toml` / `PANEL_WORKTREES_DIR` / `PANEL_IMPLEMENT_FLOW_TIMEOUT_SECS` 管理多项目（启动时发送 `ProjectSync` 含 `target_branch`，在 `SIGHUP` 时热重载并在新任务生效）与全局并发会话上限（`max_concurrent_sessions`，默认 `4`，见 `docs/adr/0011-multi-project-worker-and-concurrent-briefs.md`）。
  * `baseline_scanner`：通过 `scan_branch(repo_root, target_branch)` 扫描配置目标分支 `refs/heads/<target_branch>` 提取脱敏 `RepoBaselineFacts` 供 Stage 1 与 Stage 2 复用，并在 `LocalMerge` 成功后自动触发基线重扫。
  * `explore_compare_runner` & `spec_materializer`：在 `<worktrees_dir>/<project_id>/` 下创建独立只读快照 Worktree（自动镜像活跃 `.scratch/*/spec.md` 与相对 `<REPO_ROOT>`/`<WORKTREES_DIR>` 路径脱敏），启动禁用写工具与 `bash` 的 `pi`（`--tools read,grep,find,ls`），配合 L1 提交工具在 Turn 内完成 Schema 校验与脱敏自修，执行 Stage 2.1 探索与 Stage 2.3 证据化对比融合（结合 `grill_ledger`）；进入 `WaitDecision` 时仅将 `.scratch/<brief_id>/{spec.md,domain-doc-draft.md,issues/*.md}` 物化到 `repo_root/.scratch/`，并支持无状态只读 `RunSpecQuery` 会话（失败时回传带 `error` 的 `SpecQueryAnswered`）。
  * `worktree_mgr` & `implement_flow_runner`（详见 `ADR-0016` / `ADR-0017` / `ADR-0024`）：收到 `PrepareImplementFlowBranch` 时直接在 `<worktrees_dir>/<project_id>/<brief_id>-integration` 基于 `refs/heads/<target_branch>` 创建隔离 `IntegrationWorktree`（重入时驱逐异地同分支占用），同步在 `<worktrees_dir>/<project_id>/<brief_id>-subagents` 创建 `Subagent Worktree Container` 并以 `$HOME/worktrees/<brief_id>-integration` 受管软链桥接 `pi-subagents` 子检出，镜像 `.scratch/<brief_id>/` 并提交 `GLOSSARY.md` 与 `docs/adr/` 到 `panel/<brief_id>/integration`（完全不触碰开发者在 `repo_root` 中未提交的改动）；随后以 `PANEL_PROFILE=implement_flow_orchestrator` 启动无默认超时的 `/pi-matt-implement-flow`，以 pi `agent_settled` 为停止判定点：settle 且 `ActiveSubagentProbe` 探得活跃 detached 子代理时保活会话等待原生唤醒，无活跃子代理且台账未完成才发一次性兜底卡（暂停期间不杀会话，仅 `ProcessExited` 真退出走死会话 `PausedForHuman`；存在未决 L1 `ask_human_decision` 或被取消时抑制并标记已处理，活体空闲会话的 `DecisionReply` 经 `send_prompt` 原地注入续跑；非预期失败上报 `ImplementFlowFailed`），增量 tail `events.jsonl`/`ledger.md` 上报 `ImplementFlowLedgerUpdated`；完成后运行 `global_acceptance_cmds` 上报 `AcceptanceBundle`，执行分支感知 `FinalizeAcceptance`（`LocalMerge` 标 `Merged` 并删集成分支，`TagArchive` 标 `Accepted (Tagged)` 保留 tag，二者均经排空+统一强删流水线回收全部 worktrees 与 `pi-subagents/*` 分支并上报 `AcceptanceFinalized` 触发 Hub 自动归档）；响应 `ArchiveBrief` / `CancelBrief` 强杀父会话与 detached 子代理进程组、清理全部 worktrees 与未合入集成分支并标 `Closed (Archived)`；若强删失败（含 `.stale-*` move-aside 残余）则上报 `WorktreeCleanupFailed` 触发归档豁免告警卡与 `RetryWorktreeCleanup` 闭环；重连 `Reconcile` 基于 `retained_briefs_by_project` 执行 Mark-and-Sweep 孤儿 GC（保护真实存在的非受管手动工作树），并在 `doctor` / `ScanBaseline` 输出 `WorktreeHygiene` 巡检明细。
  * `sanitizer`：三层确定性脱敏引擎（密钥/高熵 Token 擦除、`repo_root` / `worktrees_dir` / `home_dir` 最长路径优先脱敏及内网地址规范化、`>15 行` 控制流业务实现代码块拦截）。
  * `local_ipc`：监听 `127.0.0.1`（校验 `~/.panel/ipc.token`），接收 L1 插件的结构化产物提交、人工求助、Tier 2 拦截审批与手动终端 `pi` 状态。
* **详细规范**：参见 [m4-panel-worker.md](file:///home/zd/panel/docs/specs/m4-panel-worker.md)。

### M5：`panel-web`（TypeScript B/S 控制台，外网侧）
* **定位**：面向人类的低认知负荷决策面板与全局态势感知台。
* **核心职责**：
  * **Attention Inbox（默认首屏 `#/inbox`）**：按 `ADR-0025` 划为 `spec`（定界与规格）/ `reply`（提问与回复）/ `accept`（审阅与合入）/ `notice`（通知与告警）四卡台（不再以 `card.tier` 分流或触发无差别弹窗）；全顶牌支持整卡左滑压底与右滑主动作，多选项与审阅卡统一在 `DeckContextDrawer` 中呈现完整选项与互斥 `custom_decision` 自由回答；`notice` 列头提供仅清空纯通知、保留全部告警的「一键清空通知」动作。
  * **Brief Workspace（`#/p/{project_id}/b/{brief_id}/{discuss|specify|implement|accept}`）**：以 `RequirementBrief` 为中心的四阶段工作台，配合侧栏 Project → Brief 两层导航树与公共「取消需求」头部（支持 `cancelled` 只读终态）。`Discuss` 承担 Stage 1 基线拟定或只读回看；`Specify` 提供 `Stage2Stepper`、`RoundTimeline`（只读查看 `?round={n}` 历史轮次）、结论优先重排的 `ReportPanel` 与按轮分组的 `GrillLedgerPanel`；`Implement` 展示 Stage 3 DAG 泳道/画布与 `ImplementFlowLedgerPanel`；`Accept` 展示 `Stage4Review` 验收包与签收/返工操作。
  * **Fleet Monitor（`#/fleet`）& Worker Tokens（`#/tokens`）**：实时展示托管/手动 Agent 实例与干预入口，以及 Worker Node Token 与项目绑定管理。
* **详细规范**：参见 [m5-panel-web.md](file:///home/zd/panel/docs/specs/m5-panel-web.md)。

### M6：`agent-plugins`（双层 Agent 接入层：L2 `PiDriver` + L1 `pi-panel-bridge`）
* **定位**：工作电脑编码 Agent 的标准化控制与探针适配层。
* **核心职责**：
  * **L2 `PiDriver`（内置于 `panel-worker`）**：实现通用 `AgentDriver` Trait，通过 `pi --mode rpc` 的 `stdin/stdout` JSONL 协议驱动托管会话，支持角色级工具白名单（`Stage2ReadOnly` 物理卸载写工具 vs `ImplementFlowOrchestrator` 注入 `PANEL_PROFILE=implement_flow_orchestrator` 与 `PANEL_ORCHESTRATOR_PID`）、`get_state` 会话身份（`sessionFile` 路径与裸 `sessionId` 双形态）、`agent_settled`（`SessionSettled`）与 `ProcessExited` 生命周期事件（`ADR-0021`）、实时引导注入（`HubCommand::InjectFeedback` → `streamingBehavior: "steer"`）、优雅中断与僵尸进程回收。对于非托管 `pi` 会话（`ADR-0019`），`panel-worker` 对 `Idle` 末轮回复（`turn_summary`）执行原地不拒收脱敏与 `16 KB` 尾部截断，并以心跳携带的 `agent_session_id` 经共享 `ActiveSubagentProbe` 门控 `Idle` 上报（存在活跃 detached 子代理时压回活跃态，`ADR-0021`），通过 `/ipc/v1/unmanaged/poll-input` 与 `CARD_OPTION_REPLY_UNMANAGED_PI` 支持远程回复唤醒。
  * **L1 `pi-panel-bridge`（TypeScript Extension）**：
    * 向 `pi` 编排器注入控制面专用工具：`submit_stage2_explore`、`submit_stage2_compare`、`ask_human_decision`、`git_ro_query`；在工具 `execute()` 内部同步调用 Worker `local_ipc` 执行 Schema + Sanitizer 校验，违规时直接将错误返回给 `pi` 在当前 Turn 内原地修正。
    * 通过 `PI_SUBAGENT_CHILD=1` 与 `process.pid !== PANEL_ORCHESTRATOR_PID` 识别 `pi-subagents` 子进程（`coder`/`reviewer`/`final-reviewer`），禁止子进程注册 `ask_human_decision` 或接管编排器生命周期。
    * 当检测到无 `PANEL_SESSION_ID`（开发者手动在终端运行 `pi`）时，自动开启生命周期与心跳上报（心跳携带从 `ctx.sessionManager` 捕获的 `agent_session_id`，`ADR-0021`），纳入面板统一观测。
* **详细规范**：参见 [m6-agent-plugins.md](file:///home/zd/panel/docs/specs/m6-agent-plugins.md)。

---

## 4. 四阶段端到端交互契约

```mermaid
sequenceDiagram
    participant U as 用户 (panel-web)
    participant H as panel-hub
    participant M as solution-mcp
    participant W as panel-worker (Work PC)
    participant A as pi (L2 RPC + L1 Bridge)

    Note over W,H: 前置基线同步 (项目绑定或 HEAD 变更时)
    W-->>H: 扫描并上报脱敏 RepoBaselineFacts (带 head_commit_sha)

    Note over U,H: Stage 1: 需求讨论 (Discuss)
    U->>H: 基于 RepoBaselineFacts 拟定并冻结 RequirementBrief (含 fast_track 标志)

    Note over H,A: Stage 2.1: Worker 只读快照探索 (WorkerExploring)
    H-->>W: 25s Long-Poll 下发 DispatchExplore
    W->>W: 创建只读快照 Worktree
    W->>A: 启动 pi --mode rpc --tools read,grep,find,ls (+ L1 git_ro_query/submit_stage2_explore)
    A->>W: 调用 submit_stage2_explore -> Turn 内 Schema & Sanitizer 校验通过
    W-->>H: HTTPS POST 回传 SanitizedRepoFacts + WorkerProposal

    alt 标准双方案模式 (fast_track == false)
        Note over H,M: Stage 2.2: solution-mcp 盲出方案 (McpSolving)
        H->>M: submit_solution(RequirementBrief, SanitizedRepoFacts) [硬隔离 WorkerProposal]
        M-->>H: 异步生成显式标注 assumptions 的 McpProposal

        Note over H,A: Stage 2.3: Worker 证据化对比融合与拆票 (WorkerComparing)
        H-->>W: Long-Poll 下发 DispatchCompare(WorkerProposal, McpProposal)
        W->>A: 只读快照 Worktree 中核查假设、Steelman 采纳优胜设计、拆解 TicketDAGDraft
        A->>W: 调用 submit_stage2_compare -> Turn 内 Schema & Sanitizer 校验通过
        W-->>H: HTTPS POST 回传 ComparisonReport (含 TicketDAGDraft)
    else 快车道模式 (fast_track == true)
        Note over H,W: 直接由 Worker 生成含 TicketDAGDraft 的单方案报告
    end

    W->>W: 将 .scratch/<brief_id>/{spec.md,domain-doc-draft.md,issues/*.md} 物化到 repo_root/.scratch/ (repo_root 保持干净)
    H->>U: 推入 Attention Inbox 等待拍板 (可选触发 SpecQuery 只读问答或 CancelBrief)
    U->>H: 审阅融合方案、编辑 TicketDAGDraft、回答 open_questions -> 批准冻结 (SpecFrozen)

    Note over H,A: Stage 3: 隔离 IntegrationWorktree + 会话级 /pi-matt-implement-flow 编排 (Implement)
    H-->>W: 下发 PrepareImplementFlowBranch (携带 domain_doc_draft 与 base_commit_sha)
    W->>W: 在 <worktrees_dir>/<project_id>/<brief_id>-integration 切出 panel/<brief_id>/integration 并提交 GLOSSARY.md + docs/adr/
    H-->>W: 下发 DispatchImplementFlow
    W->>A: 启动 pi (PANEL_PROFILE=implement_flow_orchestrator, 默认无界超时) 运行 /pi-matt-implement-flow
    W-->>H: 增量 tail events.jsonl / ledger.md 上报 ImplementFlowLedgerUpdated
    opt 人工提问、settle 后无活跃子代理的暂停、保活等待或异常失败
        A->>W: ask_human_decision 或 settle（无活跃 detached 子代理且台账未完成）-> 上报 HumanDecisionRequested（保活期不杀会话；真退出上报 ImplementFlowFailed / 走死会话暂停）
        U->>H: Attention Inbox 原地回复 -> 活体会话经 send_prompt 原地注入决策续跑，失联恢复触发 Cold Resume
    end

    Note over U,W: Stage 4: 脱敏证据链验收、分支感知 LocalMerge 与归档/清理 (Accept)
    W->>W: ledger 达 state=complete 后在 IntegrationWorktree 跑 global_acceptance_cmds
    W-->>H: 上报脱敏 AcceptanceBundle (文件统计 + 契约签名 diff + 测试证据)
    alt 用户批签通过
        U->>H: Sign-off & Merge -> 下发 FinalizeAcceptance (Clean LocalMerge / Dirty Reject / Detached CAS)
        W->>W: 归档 .pi/matt-implement/、标记 .scratch/spec.md Merged、清理工作树并重扫目标分支基线
    else 用户点击 Reject & Rework
        U->>H: 提交 Git 审阅反馈 -> 下发 ReworkStage4 恢复 /pi-matt-implement-flow
    else 任意时间点取消需求 (CancelBrief)
        U->>H: CancelBrief -> 终止会话、标记 .scratch/spec.md Cancelled 并清理全部属主工作树
    end
```

---

## 5. 三域鉴权边界矩阵

| 鉴权域 | 适用交互路径 | 凭证载体 | 生命周期与安全策略 |
| :--- | :--- | :--- | :--- |
| **域 A：Web 用户态** | `panel-web` ↔ `panel-hub` | `HttpOnly; Secure; SameSite=Lax` Cookie + CSRF Token | Argon2id 密码哈希、登录失败速率限制、登出即失效 |
| **域 B：Worker 节点态** | `panel-worker` ↔ `panel-hub` | HTTP Header `Authorization: Bearer <node_token>` | 按工作电脑签发（如 `work-wsl-01`），仅存 SHA-256 哈希，面板可一键吊销 |
| **域 C：MCP 服务态** | `panel-hub` / 外部 Caller → `solution-mcp` | HTTP Header `Authorization: Bearer <mcp_token>` | 独立签发、支持配额限流，与前两域完全隔离（逐次调用的审计日志见 ADR-0004，尚未随首发交付） |
| **本地附加域：Worker IPC** | `pi-panel-bridge` (L1) ↔ `panel-worker` | `127.0.0.1` + Header `X-Panel-Ipc-Token` | 守护进程启动时生成 `0600` 权限 `~/.panel/ipc.token`，防本地其他进程伪造 |

---

## 6. 测试质量原则（高信噪比行为测试准则）

全系统所有模块的工票验收与自动化测试必须遵守以下准则：
1. **禁止无意义的形式化测试**：严禁编写“校验目录下有几个文件”、“检查某常量字符串字面量等于自身”、“对纯 Getter/Setter 或未承载逻辑的样板代码刷覆盖率”等低价值测试。
2. **聚焦契约不变量与状态机行为**：
   * 协议层（M1）只测**跨语言 Schema 兼容性、非法载荷拒绝、状态机合法/非法迁移不变量**；
   * 服务端与客户端（M2/M3/M4）重点测**幂等去重、断线重连 Reconcile 恢复、防锚定物理隔离、三层脱敏拦截准确率、只读沙箱零写入保证、两阶段集成分支合并冲突自愈闭环**；
   * 前端与插件（M5/M6）重点测**核心决策流状态同步、Turn 内工具校验打回自修、高危工具阻塞拦截**。

---

## 7. 模块 Spec 与全局开发计划索引

1. [Stage 2 双方案独立生成与 Worker 权威对比融合 Spec](file:///home/zd/panel/docs/specs/stage2-dual-proposal.md)
2. [M1 `panel-protocol` 模块开发 Spec 与工票](file:///home/zd/panel/docs/specs/m1-panel-protocol.md)
3. [M2 `panel-hub` 模块开发 Spec 与工票](file:///home/zd/panel/docs/specs/m2-panel-hub.md)
4. [M3 `solution-mcp` 模块开发 Spec 与工票](file:///home/zd/panel/docs/specs/m3-solution-mcp.md)
5. [M4 `panel-worker` 模块开发 Spec 与工票](file:///home/zd/panel/docs/specs/m4-panel-worker.md)
6. [M5 `panel-web` 模块开发 Spec 与工票](file:///home/zd/panel/docs/specs/m5-panel-web.md)
7. [M6 `agent-plugins` (`PiDriver` & `pi-panel-bridge`) 模块开发 Spec 与工票](file:///home/zd/panel/docs/specs/m6-agent-plugins.md)
8. [全局主开发计划与跨模块工票 DAG (Master Execution Plan)](file:///home/zd/panel/docs/specs/master-execution-plan.md)
