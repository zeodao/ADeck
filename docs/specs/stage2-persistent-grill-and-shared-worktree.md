# Stage 2 持久单会话 `/grill-with-docs` 与共享 Gitignore 挂载工作树规范 (`stage2-persistent-grill-and-shared-worktree`)

> **状态：** Ready for Execution (`/grill-with-docs` Rounds 1–3 已确认)
> **基线分支：** `develop`
> **本地工票目录：** `.scratch/stage2-persistent-grill-and-shared-worktree/{spec.md,issues/*.md}`
> **关联 ADR：** [ADR-0014](../adr/0014-stage3-delegates-to-implement-flow-session.md) · [ADR-0016](../adr/0016-worktrees-root-and-isolated-integration-worktree-lifecycle.md) · [ADR-0019](../adr/0019-unmanaged-pi-idle-message-and-remote-reply.md) · [ADR-0020](../adr/0020-stage2-persistent-grill-session-and-shared-integration-worktree.md)
> **领域词汇与工票规范：** [GLOSSARY.md](../../GLOSSARY.md) · [docs/agents/issue-tracker.md](../agents/issue-tracker.md)

---

## 1. 问题背景

在对真实复杂仓库（如 `frame_work`）执行多轮 Stage 2.1 探索与问答时，旧版基于临时只读快照与每轮 JSON 表单提交的 Stage 2 架构暴露了四类系统性缺陷：

1. **只读无 Shell 快照制造大量环境伪问题**：
   - `Stage2ReadOnlyWorktree` 仅检出 `head_commit_sha` 的 Git tracked 文件（外加 `.scratch/` 镜像），并通过 `chmod -R a-w` 锁死目录、在 `PiDriver` 层卸载 `bash` 工具。
   - 宿主机 `repo_root` 中被 `.gitignore` 忽略的运行组件（如 `runtime/` 二进制、`.env` 配置、`.venv/`、`node_modules/`、外部投递的测试样例 `testsets/_inbox/`、历史运行产物 `runs/`）在快照中完全不可见，且无法通过命令探测，导致约一半 Grill 提问属于“环境事实不可见”引发的伪问题。
   - 同样的问题还会延续到 Stage 3 `/pi-matt-implement-flow` 内部通过 `git worktree add` 派生的子 `pi-worktree-*`（`coder` / `reviewer` 执行真实冒烟或集成测试时缺失上述 gitignored 依赖）。
2. **每轮销毁会话与清空草案导致跨轮失忆与重复提问**：
   - 旧版每轮 `continue_grill` 都会销毁 `pi` 进程和快照工作树，并在数据库将 `worker_proposal_json` 置空，下一轮冷启动全新会话从零重扫仓库，导致同一批问题换着 `question_id` 连续重复提问 5 轮以上。
   - 同时强迫模型每轮将自然语言 `/grill-with-docs` 访谈压缩进 `submit_stage2_explore` 的庞大 JSON Schema（`SanitizedRepoFacts` + 7 字段 `ProposalBody` + `OpenQuestion[]`），既破坏对话连贯性，又在收件箱（`AttentionInbox`）留下可不答问题直接盲点继续的交互陷阱。
3. **`Sanitizer` L1 高熵误报阻断正常业务载荷**：
   - `Sanitizer` L1 `CONTROLLED_ENTITY_ID` 不兼容带连字符的 `brief_<uuid>`，且 `high_entropy_token` 将 `1.case_input_fixtures_source`、`0003-real-agent-smoke.md`、`requirements.v5.1.jsonl` 等常规小写标识符与文件名误判为密钥，每轮打回 `422` 1–2 次，甚至逼迫模型篡改 `brief_id` 污染数据。
4. **双方案链路割裂且缺少全局中文约束**：
   - 在核心单仓工作流尚未跑顺前，外部盲 MCP 双方案（`McpSolving` / `ComparisonReport`）打断了同一会话直接收尾落盘 `.scratch/<brief_id>/{spec.md,issues/*.md}` 的闭环；且受管会话未在系统级强制使用简体中文与 Commander 沟通及撰写规范工票。

---

## 2. 核心架构决策 (`ADR-0020`)

### D-S2-1. Stage 2/3 全程共用 `IntegrationWorktree` 与可穿透 Gitignore 软链挂载
- **废除 `Stage2ReadOnlyWorktree`**：当 `RequirementBrief` 进入 Stage 2（`WorkflowStage::Specify`）时，`panel-worker` 立即创建或挂载该需求专属的 **`IntegrationWorktree`**（路径 `<worktrees_dir>/<project_id>/<brief_id>-integration`，分支 `panel/<brief_id>/integration`，切自 `refs/heads/<target_branch>`）。同一项目下多个并发 Brief 拥有各自独立的 `IntegrationWorktree`，互不冲突，也不触碰开发者的 `repo_root` 当前检出分支。
- **用户态零拷贝 Gitignore 挂载（`symlink + per-worktree git exclude`）**：
  - `WorktreeManager` 自动确保 `repo_root/.scratch` 目录存在，并扫描 `repo_root` 下被 Git 忽略的顶层条目（如 `runtime`、`.env`、`.env.*`、`.venv`、`node_modules`、`testsets`、`runs`、`.scratch` 等）。
  - 默认内置排除 **`.git`** 与 **`.pi`**（保持每个 worktree 的 `.pi/matt-implement/` 运行态独立），并支持在 `worker.toml` 中通过 `worktree_exclude_symlinks`（默认 `["target"]`，避免多 worktree 并发抢占 Rust `target/` 编译锁）配置额外排除项。
  - 对其余每个条目在 worktree 中建立指向 `repo_root/<entry>` 的幂等符号链接（symlink），并将 `/<entry>` 与 `/<entry>/` 写入该 worktree 对应的 Git exclude 文件（防止 `.gitignore` 中以 `/` 结尾的目录规则把 symlink 识别为未跟踪文件 `?? <entry>`），确保 `git status --porcelain` 恒为空。
- **自动穿透至 Stage 3 子 `pi-worktree-*`**：
  - `WorktreeManager` 为绑定仓库安装幂等、可链式调用用户原有脚本的 Git `post-checkout` 钩子：凡是检出路径位于 `<worktrees_dir>/<project_id>/` 下的子 worktree（包括 Stage 3 `/pi-matt-implement-flow` 内部调用 `git worktree add` 创建的 `pi-worktree-*`），在检出完成时自动执行相同的 gitignored 软链挂载与 exclude 登记，使 `coder` 与 `reviewer` 子智能体拥有与主仓完全一致的运行环境。

### D-S2-2. 持久单会话 `Stage2GrillSession` 与双层防改业务代码护栏
- **持久热驻留会话 + 冷恢复兜底**：
  - 新增受管角色配置 `AgentSessionProfile::Stage2Grill`（环境变量 `PANEL_PROFILE=stage2_grill`，注入 `PANEL_BRIEF_ID=<brief_id>`、`PANEL_OWNED_PATHS="GLOSSARY.md,docs/adr/**,.scratch/<brief_id>/**"` 及 `PANEL_ORCHESTRATOR_PID`）。
  - 不传 `--tools` 裁剪参数，完整保留 `pi` 的 `read, grep, find, ls, bash, edit, write`，使模型可在 `IntegrationWorktree` 中自由读取软链环境、运行探测脚本、并在讨论或收尾时维护领域文档与 Spec/工票。
  - `Stage2GrillRunner` 在内存中按 `(project_id, brief_id, proposal_round)` 保活该 `ManagedAgentSession`：多轮对话直接通过 `RpcCommand::prompt` 注入同一 `pi` 进程上下文；仅当 `panel-worker` 重启或子进程意外退出时，携带 Hub 持久化的 `chat_history`（`Vec<Stage2ChatTurn>`）在同一 `IntegrationWorktree` 中执行冷恢复。
- **L2 原生提取 `Last Assistant Message`**：
  - 扩展 `crates/panel-worker/src/drivers/telemetry.rs`：在解析 `pi --mode rpc` 标准输出 `agent_end`（及 `turn_end` 兜底）事件时，直接提取最后一轮可见的 assistant Markdown 文本写入 `AgentTelemetryEvent::SessionEnded { session_id, will_retry, last_assistant_message }`，无需任何额外 JSON 提交工具。
- **双层防改业务代码机制**：
  1. **L1 `pi-panel-bridge` 事前拦截**：当 `PANEL_PROFILE === "stage2_grill"` 时，不注册旧版 `submit_stage2_*` / `git_ro_query` 工具，而是挂载 `tool_call` 钩子：对 `write`、`edit`、`multi_edit` 等文件写工具校验目标路径（兼容相对路径与位于 `cwd` 内的绝对路径），仅放行 `GLOSSARY.md`、`docs/adr/**`、`.scratch/<brief_id>/**`；其余仓库路径直接拒绝并返回中文修正提示。
  2. **L2 `panel-worker` 事后 Git 脏检查与自动回滚**：每轮 `Stage2GrillSession` 回合结束（`SessionEnded`）后，`Stage2GrillRunner` 在 `IntegrationWorktree` 执行 `git status --porcelain -uall`。凡是不属于 `GLOSSARY.md`、`docs/adr/**`、`.scratch/**` 的被修改 tracked 文件或未忽略新增文件（例如通过 `bash` 脚本越界改动的业务源码），立即自动执行 `git checkout --` / 删除未授权新增文件，并将被回滚路径记录到 `rolled_back_paths`（若发生回滚可在下一轮提示或前端标识）。

### D-S2-3. 纯自然语言 Grill 对话、收尾落盘自动 Commit 与只读 `WaitDecision` 审阅门
- **阶段性暂停外部盲双方案**：
  - 移除主流程中的 `McpSolving`（`solution-mcp`）与 `WorkerComparing`（`ComparisonReport` / `TicketDAGDraft` JSON 提交），保留枚举兼容历史数据，待后续独立 Spec 重新设计双方案介入点。
  - Stage 2 状态流转收敛为：
    `WorkerExploring`（执行 `/grill-with-docs` 回合）⇄ `WaitGrillAnswer`（推送 `Last Assistant Message` 等待人类回复或点收尾）→ `WrappingUp`（同一会话撰写 Spec 与工票并自动 commit 领域文档）→ `WaitDecision`（人工只读审阅 `Stage2SpecSnapshot`）→ `SpecFrozen`（原地启动 Stage 3 `/pi-matt-implement-flow`）。
- **收尾（`WrapUp`）校验与自动 Commit**：
  - 当 Commander 点击 **“确认收尾（生成 Spec 与工票）”**（`CARD_OPTION_WRAP_UP_GRILL`）时，`Stage2GrillRunner` 向同一个 `Stage2GrillSession` 发送收尾指令：
    1. 按仓库既有语言或简体中文定稿 `GLOSSARY.md` 与必要的 `docs/adr/NNNN-*.md`；
    2. 用简体中文写出 `.scratch/<brief_id>/spec.md` 与 `.scratch/<brief_id>/issues/<NN>-<slug>.md`（符合 `docs/agents/issue-tracker.md` 规范，包含 `# NN: <title>`、`**Status:** ready-for-agent`、`**Blocked by:**`、`owned_paths`、`verify_cmds`、验收标准）。
  - `Stage2GrillRunner` 校验 `.scratch/<brief_id>/spec.md` 非空且 `.scratch/<brief_id>/issues/*.md` 至少存在 1 张工票；若缺失，自动在同一会话内追发最多 2 次补齐指令。
  - 校验通过并清理越界改动后，由于 `.scratch/` 通过软链保持 gitignored（不污染 Git 分支历史，且主仓与 Stage 3 立即可读），`Stage2GrillRunner` 执行 `git add -- GLOSSARY.md docs/adr`：若存在暂存变更则使用固定守护进程身份自动 `git commit` 到 `panel/<brief_id>/integration` 分支，提取该 commit SHA 与领域文档 diff，连同 `spec.md` 全文和解析后的 `issues/*.md` 列表组装为 **`Stage2SpecSnapshot`**，关闭 Stage 2 `pi` 会话并上报 `WorkerEvent::Stage2WrapUpCompleted`。
- **人工只读审阅门（`WaitDecision`）**：
  - `SpecifyTab` 原生渲染 `Stage2SpecSnapshot`（`spec.md` Markdown、工票依赖与内容卡片、`GLOSSARY.md` / `docs/adr/` Git diff、可折叠的 Grill 完整对话记录）。
  - 人工仅做通过与否判断：
    - **“确认冻结，启动 Stage 3 实现”**（`CARD_OPTION_APPROVE_AND_FREEZE`）：直接切入 `WorkflowStage::Implement` 并下发 `DispatchImplementFlow`（无需旧版 `PrepareImplementFlowBranch` JSON 物化步骤）；
    - **“退回智能体修改”**（`CARD_OPTION_RETURN_TO_GRILL`，必填修改意见）：转回 `WorkerExploring` 并唤醒/恢复 `Stage2GrillSession`，由智能体修改 `spec.md`、`issues/*.md` 或领域文档后重新收尾 commit，彻底取消网页端手工改 JSON 工票表单。
- **`AttentionInbox` 防盲点保护**：
  - `AttentionInbox` 中的 `stage2_grill` 与 `stage2_spec_gate` 卡片展示最新 Markdown 摘要，不再暴露可提交空答案的一键“继续/完成”按钮，统一引导进入 `BriefWorkspace -> Specify`（或在卡片内输入非空回复后发送 `reply_grill`）。

### D-S2-4. `Sanitizer` 默认全局旁路透传开关与全局受管会话强制简体中文
- **`Sanitizer` 旁路开关（默认关闭脱敏）**：
  - `SanitizerConfig` 与 `worker.toml` 新增 `sanitizer_enabled: bool`（或 `[sanitizer] enabled = false`，**默认值为 `false`**）。
  - 当 `enabled == false` 时，`Sanitizer::scrub_and_validate` 与 `Sanitizer::redact_last_assistant_message` 直接原样放行（不做 L1/L2/L3 拦截、不抛 `422`、不替换路径或代码块），彻底消除业务稳定期的误报干扰；同时完整保留 `sanitizer.rs` 三层实现与显式 `enabled = true` 的单元测试套件，供后续按阶段重新挂载。
- **全局受管会话强制简体中文**：
  - 在 `panel-worker` 构造的所有受管 Prompt（Stage 2 `/grill-with-docs` 启动/回复/收尾/修订 Prompt、`SpecQuery` Prompt、Stage 3 `build_implement_flow_prompt`）中统一注入强制中文规范：所有面向人类的分析、提问、说明、`spec.md`、`issues/*.md`、`ask_human_decision` 必须使用简体中文（代码标识符、文件路径、命令保留原始英文；编辑目标仓库已存在的 `GLOSSARY.md` / `docs/adr/` 时跟随其既有语言风格，新建时默认使用简体中文）。

---

## 3. 工票索引 (`.scratch/stage2-persistent-grill-and-shared-worktree/issues/`)

| # | 工票文件 | 状态 | 阻塞依赖 (`Blocked by`) | 独占路径 (`owned_paths`) |
| :-: | :--- | :--- | :---: | :--- |
| 01 | `01-protocol-stage2-grill-conversation-and-spec-snapshot-contracts.md` | `ready-for-agent` | — | `crates/panel-protocol/**`, `schemas/**` |
| 02 | `02-worker-shared-worktree-gitignore-mounts-grill-runner-and-sanitizer-toggle.md` | `ready-for-agent` | 01 | `crates/panel-worker/**` |
| 03 | `03-bridge-stage2-grill-doc-write-guard.md` | `ready-for-agent` | 01 | `packages/pi-panel-bridge/**` |
| 04 | `04-hub-stage2-conversational-grill-and-spec-snapshot-engine.md` | `ready-for-agent` | 01 | `crates/panel-hub/**` |
| 05 | `05-panel-web-conversational-grill-studio-and-markdown-spec-gate.md` | `ready-for-agent` | 01, 04 | `packages/panel-web/**` |
| 06 | `06-e2e-real-pi-stage2-grill-to-stage3-shared-worktree-and-docs-sync.md` | `ready-for-agent` | 02, 03, 04, 05 | `tests/e2e/**`, `docs/**`, `scripts/**` |

---

## 4. 全局验收门禁 (`Verification Gate`)

- `cargo run -p panel-protocol --bin export_schemas -- --check`
- `bash scripts/test-all.sh`
