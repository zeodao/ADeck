//! Stage 2 persistent single-session `/grill-with-docs` runner (`ADR-0020` D-S2-2, D-S2-3, D-S2-4).
//!
//! Keeps one live `ManagedAgentSession` (`AgentSessionProfile::Stage2Grill`) warm per
//! `(brief_id, proposal_round)` inside `IntegrationWorktree`, reuses it across `Initial`,
//! `CommanderReply`, `ReviseFromDecision`, and `WrapUp` turns, falls back to cold recovery with
//! `chat_history` if the Worker restarted, rolls back any unauthorized business-code edits after
//! each turn, and commits finalized `GLOSSARY.md` / `docs/adr/` updates on `WrapUp`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use panel_protocol::{
    DispatchStage2GrillCommand, RequirementBrief, Stage2ChatRole, Stage2ChatTurn,
    Stage2GrillDispatchMode, Stage2GrillTurnCompletedEvent, Stage2SpecSnapshot,
    Stage2TicketSummary, Stage2WrapUpCompletedEvent, WorkerEvent,
};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::drivers::{
    AgentDriver, AgentSessionProfile, AgentTelemetryEvent, DriverError, ManagedAgentSession,
    SpawnConfig,
};
use crate::hub_link::OutboundEventSink;
use crate::sanitizer::Sanitizer;
use crate::worktree_mgr::{WorktreeError, WorktreeManager};

/// Mandatory Simplified Chinese output rule injected into all managed Stage 2/3 prompts (`ADR-0020` D-S2-4).
pub const MANDATORY_ZH_CN_PROMPT_RULE: &str = "【强制语言规范】\n\
所有面向人类指挥官（Commander）的分析、提问、说明、总结、`.scratch/<brief_id>/spec.md`、`.scratch/<brief_id>/issues/*.md` 以及 `ask_human_decision` 内容必须使用**简体中文**撰写。\n\
代码标识符、文件路径、命令、环境变量保持原始英文不变。\n\
编辑目标仓库既有 `GLOSSARY.md` 或 `docs/adr/` 时跟随其既有语言风格；新建文件时默认使用简体中文。";

/// The explicit pi skill command that loads the Stage 2 `grill-with-docs` workflow.
///
/// pi's `_expandSkillCommand` only recognises `/skill:<name>` at byte 0 and splits the skill name
/// from its arguments strictly on an ASCII space (`text.indexOf(" ")`), NOT on newlines. Passing
/// `"/skill:grill-with-docs\n\n..."` silently passes through unexpanded. Once expanded with a
/// trailing ASCII space, pi loads `grill-with-docs/SKILL.md` and follows its instructions via
/// `read` to load both `grilling` and `domain-modeling` (verified on local `pi 1.0.0`).
const STAGE2_GRILL_SKILL_COMMAND: &str = "/skill:grill-with-docs";

const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(1800);
const MAX_WRAP_UP_RETRIES: usize = 2;

/// Canonical `PANEL_SESSION_ID` for a Stage 2 persistent grill session.
pub fn stage2_grill_session_id(brief_id: &str, proposal_round: u32) -> String {
    format!("stage2-grill-{brief_id}-r{proposal_round}")
}

/// Errors produced by [`Stage2GrillRunner`].
#[derive(Debug, thiserror::Error)]
pub enum Stage2GrillError {
    /// Worktree or git operation failed.
    #[error("worktree/git error: {0}")]
    Worktree(#[from] WorktreeError),
    /// Driver spawn or prompt failed.
    #[error("agent driver error: {0}")]
    Driver(#[from] DriverError),
    /// Agent command was rejected by `pi`.
    #[error("agent rejected command: {0}")]
    CommandRejected(String),
    /// Session ended before producing a final turn response or timed out.
    #[error("stage2 grill session failed: {0}")]
    Session(String),
    /// Wrap-up failed to produce valid `.scratch/<brief_id>/spec.md` + `issues/*.md`.
    #[error("stage2 wrap-up artifacts missing: {0}")]
    WrapUpMissingArtifacts(String),
    /// Filesystem or git subprocess I/O failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

struct ActiveGrillSession {
    session: Box<dyn ManagedAgentSession>,
    turn_counter: u32,
    worktree_path: PathBuf,
}

type SessionPool = Arc<Mutex<HashMap<(String, u32), Arc<Mutex<ActiveGrillSession>>>>>;

/// Manages persistent `Stage2GrillSession` instances for one bound project.
#[derive(Clone)]
pub struct Stage2GrillRunner {
    project_id: String,
    worktrees: WorktreeManager,
    driver: Arc<dyn AgentDriver>,
    pi_binary_path: PathBuf,
    extension_paths: Vec<PathBuf>,
    ipc_url: String,
    ipc_token: String,
    sanitizer: Sanitizer,
    outbound: Arc<dyn OutboundEventSink>,
    sessions: SessionPool,
    turn_timeout: Duration,
    sandbox_mode: crate::sandbox::SandboxMode,
    sandbox_writable_paths: Vec<PathBuf>,
}

impl Stage2GrillRunner {
    /// Construct a runner for one bound project.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        project_id: impl Into<String>,
        worktrees: WorktreeManager,
        driver: Arc<dyn AgentDriver>,
        pi_binary_path: impl Into<PathBuf>,
        extension_paths: Vec<PathBuf>,
        ipc_url: impl Into<String>,
        ipc_token: impl Into<String>,
        sanitizer: Sanitizer,
        outbound: Arc<dyn OutboundEventSink>,
    ) -> Self {
        Self {
            project_id: project_id.into(),
            worktrees,
            driver,
            pi_binary_path: pi_binary_path.into(),
            extension_paths,
            ipc_url: ipc_url.into(),
            ipc_token: ipc_token.into(),
            sanitizer,
            outbound,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            sandbox_mode: crate::sandbox::SandboxMode::Off,
            sandbox_writable_paths: Vec::new(),
        }
    }

    /// Override per-turn timeout (primarily for tests).
    pub fn with_turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn_timeout = timeout;
        self
    }

    /// Configures the Landlock sandbox mode for spawned Stage 2 Grill sessions.
    pub fn with_sandbox_mode(mut self, mode: crate::sandbox::SandboxMode) -> Self {
        self.sandbox_mode = mode;
        self
    }

    /// Configures extra writable paths for the Landlock sandbox.
    pub fn with_sandbox_writable_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.sandbox_writable_paths = paths;
        self
    }

    /// Returns the currently live `stage2-grill-*` session IDs.
    pub async fn active_session_ids(&self) -> Vec<String> {
        let guard = self.sessions.lock().await;
        guard
            .keys()
            .map(|(brief_id, round)| stage2_grill_session_id(brief_id, *round))
            .collect()
    }

    /// Abort and remove a specific `stage2-grill-*` session if present.
    pub async fn abort_session(&self, session_id: &str) -> bool {
        let target_key = {
            let guard = self.sessions.lock().await;
            guard
                .keys()
                .find(|(brief_id, round)| stage2_grill_session_id(brief_id, *round) == session_id)
                .cloned()
        };
        if let Some(key) = target_key {
            let entry = {
                let mut guard = self.sessions.lock().await;
                guard.remove(&key)
            };
            if let Some(active) = entry {
                let mut locked = active.lock().await;
                let _ = locked.session.abort().await;
                return true;
            }
        }
        false
    }

    /// Abort and remove all `stage2-grill-*` sessions belonging to `brief_id`.
    pub async fn abort_brief(&self, brief_id: &str) {
        let keys: Vec<(String, u32)> = {
            let guard = self.sessions.lock().await;
            guard
                .keys()
                .filter(|(b, _)| b == brief_id)
                .cloned()
                .collect()
        };
        for key in keys {
            let entry = {
                let mut guard = self.sessions.lock().await;
                guard.remove(&key)
            };
            if let Some(active) = entry {
                let mut locked = active.lock().await;
                let _ = locked.session.abort().await;
            }
        }
    }

    /// Execute one [`DispatchStage2GrillCommand`] turn and emit the resulting [`WorkerEvent`].
    pub async fn handle(&self, cmd: DispatchStage2GrillCommand) -> Result<(), Stage2GrillError> {
        let brief_id = cmd.brief.brief_id.clone();
        let round = cmd.proposal_round;
        let session_id = stage2_grill_session_id(&brief_id, round);

        let wt_path = self
            .worktrees
            .ensure_integration_worktree(&self.project_id, &brief_id, &cmd.target_branch, None)
            .await?;

        let (session_arc, was_cold_started) = self
            .get_or_spawn_session(&cmd, &wt_path, &session_id)
            .await?;

        let is_wrap_up = matches!(cmd.mode, Stage2GrillDispatchMode::WrapUp { .. });
        let prompt = build_prompt(&cmd, was_cold_started);

        let mut locked = session_arc.lock().await;
        let turn_result = run_prompt_and_collect_reply(
            locked.session.as_mut(),
            &session_id,
            &prompt,
            self.turn_timeout,
        )
        .await;

        let assistant_message = match turn_result {
            Ok(msg) => msg,
            Err(err) => {
                // Drop dead/broken session from pool so next attempt cold-recovers cleanly.
                drop(locked);
                self.sessions
                    .lock()
                    .await
                    .remove(&(brief_id.clone(), round));
                return Err(err);
            }
        };

        if !is_wrap_up {
            let rolled_back_paths =
                rollback_unauthorized_changes(&locked.worktree_path, self.worktrees.git_program())
                    .await?;
            locked.turn_counter = locked.turn_counter.saturating_add(1);
            let turn_index = locked.turn_counter;
            drop(locked);

            let scrubbed_msg = self
                .sanitizer
                .redact_last_assistant_message(&assistant_message);
            let _ = self
                .outbound
                .enqueue_event(WorkerEvent::Stage2GrillTurnCompleted(
                    Stage2GrillTurnCompletedEvent {
                        brief_id,
                        proposal_round: round,
                        turn_index,
                        assistant_message: scrubbed_msg,
                        rolled_back_paths,
                    },
                ));
            return Ok(());
        }

        // WrapUp path: validate `.scratch/<brief_id>/spec.md` and `issues/*.md`, retry up to 2x.
        let mut attempt = 0usize;
        while let Err(missing_reason) = validate_wrap_up_artifacts(&locked.worktree_path, &brief_id)
        {
            if attempt >= MAX_WRAP_UP_RETRIES {
                let _ = rollback_unauthorized_changes(
                    &locked.worktree_path,
                    self.worktrees.git_program(),
                )
                .await;
                drop(locked);
                self.sessions
                    .lock()
                    .await
                    .remove(&(brief_id.clone(), round));
                return Err(Stage2GrillError::WrapUpMissingArtifacts(missing_reason));
            }
            attempt += 1;
            let retry_prompt = format!(
                "收尾产物校验未通过：{missing_reason}\n\
                请立即在同一工作树内补齐缺失文件（`.scratch/{brief_id}/spec.md` 必须非空，且 `.scratch/{brief_id}/issues/` 下至少存在 1 个符合 `docs/agents/issue-tracker.md` 格式的 `.md` 工票文件），完成后简要回复确认。"
            );
            run_prompt_and_collect_reply(
                locked.session.as_mut(),
                &session_id,
                &retry_prompt,
                self.turn_timeout,
            )
            .await?;
        }

        let _rolled_back =
            rollback_unauthorized_changes(&locked.worktree_path, self.worktrees.git_program())
                .await?;
        let snapshot = build_and_commit_snapshot(
            &locked.worktree_path,
            self.worktrees.git_program(),
            &brief_id,
            round,
            &self.worktrees.integration_branch(&brief_id)?,
        )
        .await?;

        // Close Stage 2 `pi` session gracefully while preserving IntegrationWorktree for Stage 3.
        let _ = locked.session.abort().await;
        drop(locked);
        self.sessions
            .lock()
            .await
            .remove(&(brief_id.clone(), round));

        let _ = self
            .outbound
            .enqueue_event(WorkerEvent::Stage2WrapUpCompleted(
                Stage2WrapUpCompletedEvent {
                    brief_id,
                    proposal_round: round,
                    snapshot,
                },
            ));
        Ok(())
    }

    async fn get_or_spawn_session(
        &self,
        cmd: &DispatchStage2GrillCommand,
        wt_path: &Path,
        session_id: &str,
    ) -> Result<(Arc<Mutex<ActiveGrillSession>>, bool), Stage2GrillError> {
        let key = (cmd.brief.brief_id.clone(), cmd.proposal_round);
        {
            let guard = self.sessions.lock().await;
            if let Some(existing) = guard.get(&key) {
                return Ok((Arc::clone(existing), false));
            }
        }

        let mut sandbox_spec = crate::sandbox::ManagedSandboxSpec::new(
            self.sandbox_mode,
            self.worktrees.repo_root().to_path_buf(),
            self.worktrees.worktrees_dir().to_path_buf(),
            self.project_id.clone(),
            Some(cmd.brief.brief_id.clone()),
        )
        .with_worktree_path(wt_path);
        sandbox_spec.extra_writable_paths = self.sandbox_writable_paths.clone();

        let spawn_cfg = SpawnConfig {
            pi_binary_path: self.pi_binary_path.clone(),
            cwd: wt_path.to_path_buf(),
            session_id: session_id.to_string(),
            profile: AgentSessionProfile::Stage2Grill {
                brief_id: cmd.brief.brief_id.clone(),
            },
            ipc_url: self.ipc_url.clone(),
            ipc_token: self.ipc_token.clone(),
            extension_paths: self.extension_paths.clone(),
            brief_id: Some(cmd.brief.brief_id.clone()),
            sandbox: Some(sandbox_spec),
        };

        let session = self.driver.spawn(spawn_cfg).await?;
        let initial_turns = cmd
            .chat_history
            .iter()
            .map(|t| t.turn_index)
            .max()
            .unwrap_or(0);
        let active = Arc::new(Mutex::new(ActiveGrillSession {
            session,
            turn_counter: initial_turns,
            worktree_path: wt_path.to_path_buf(),
        }));

        let mut guard = self.sessions.lock().await;
        let entry = guard.entry(key).or_insert_with(|| Arc::clone(&active));
        Ok((Arc::clone(entry), true))
    }
}

fn stage2_safety_boundary(brief_id: &str) -> String {
    format!(
        "安全边界：严禁修改任何业务源码，仅允许编辑 `GLOSSARY.md`、`docs/adr/**` 与 `.scratch/{brief_id}/**`。"
    )
}

fn stage2_clarification_contract(brief_id: &str) -> String {
    format!(
        "【阶段定位与硬约束】\n\
        - 当前处于 **Stage 2（需求澄清与领域建模阶段）**。**严禁编写、修改或重构任何业务源码**——所有业务代码实现均在后续 **Stage 3** 由独立执行流完成。\n\
        - {}\n\
        - 产出时机：在需求尚未完全讨论清楚、Commander 点击“确认收尾（Wrap Up）”之前，**不要提前生成** `.scratch/{brief_id}/spec.md` 与 `.scratch/{brief_id}/issues/*.md`（避免讨论未定型前反复修改）。\n\
        - 探测与提问：先使用 `read`、`grep`、`find`、`ls` 和只读 `bash` 充分探测仓库与已挂载的运行环境（切勿向 Commander 询问你自己能从代码库查到的事实），然后按以下格式一次性提出当前所有前置条件已确定的待决策问题，并等待 Commander 回复：\n\
          - `❓ **Q1** - **<问题标题>**: <问题说明与可选方案>`\n\
          - `➡️ <你的推荐答案与理由>`\n\
        - 领域建模（`domain-modeling` 内联规则）：在讨论过程中，如发现术语冲突或敲定了新的核心概念/关键架构取舍，可同步维护 `GLOSSARY.md`（仅记录领域术语定义，不写实现细节）与 `docs/adr/NNNN-*.md`（仅对难以逆转且存在真实权衡的架构决策记录 ADR）。\n\
        - 收敛提示：若所有关键决策均已明确，清晰总结共识并告知 Commander 可点击“确认收尾”以生成 Spec 与工票。",
        stage2_safety_boundary(brief_id)
    )
}

fn build_prompt(cmd: &DispatchStage2GrillCommand, was_cold_started: bool) -> String {
    let brief = &cmd.brief;
    let brief_context = format_brief_context(brief);
    let history_block = if was_cold_started && !cmd.chat_history.is_empty() {
        format!(
            "\n\n【历史对话上下文（Worker 重启冷恢复）】\n{}\n",
            format_chat_history(&cmd.chat_history)
        )
    } else {
        String::new()
    };

    let body = match &cmd.mode {
        Stage2GrillDispatchMode::Initial => {
            let contract = stage2_clarification_contract(&brief.brief_id);
            format!(
                "你正在需求 `{}` 的专属 `IntegrationWorktree` 中执行 Stage 2 持久单会话需求澄清与领域建模。\n\
                注意：本工作树已通过符号链接挂载了仓库的 `.gitignore` 运行依赖（如 `runtime`、`.env`、`testsets`、`.scratch` 等），你可以直接使用 `read`、`grep`、`find`、`ls` 和只读 `bash` 探测真实环境与代码。\n\n\
                {contract}\n\n\
                {brief_context}{history_block}\n\
                请先充分探测仓库与运行环境，整理关键发现与领域约束，然后按上述格式向 Commander 提出当前最需要澄清的设计与边界问题。",
                brief.brief_id
            )
        }
        Stage2GrillDispatchMode::CommanderReply { message } => {
            if was_cold_started {
                let contract = stage2_clarification_contract(&brief.brief_id);
                format!(
                    "{contract}\n\n\
                    {brief_context}{history_block}\n\
                    Commander 最新回复：\n{message}\n\n\
                    请基于上述上下文与 Commander 回复继续需求澄清或按规定格式提出下一轮问题；若已无未决问题，请清晰总结共识并明确告知 Commander 可点击“确认收尾”。"
                )
            } else {
                let boundary = stage2_safety_boundary(&brief.brief_id);
                format!(
                    "Commander 回复：\n{message}\n\n\
                    请继续需求澄清；{boundary}在 Commander 点击“确认收尾”前不要提前生成 `.scratch/{0}/spec.md` 与 `.scratch/{0}/issues/*.md`。若已无未决问题，请清晰总结共识并告知 Commander 可确认收尾。",
                    brief.brief_id
                )
            }
        }
        Stage2GrillDispatchMode::ReviseFromDecision { feedback } => {
            let boundary = stage2_safety_boundary(&brief.brief_id);
            format!(
                "{boundary}\n\n\
                {brief_context}{history_block}\n\
                Commander 在 Spec 审阅门（`WaitDecision`）退回了本轮方案，并给出以下修改意见：\n{feedback}\n\n\
                请直接修订 `.scratch/{0}/spec.md`、`.scratch/{0}/issues/*.md` 以及必要的 `GLOSSARY.md` / `docs/adr/**`，然后向 Commander 汇报修改内容（或提出需要进一步确认的问题）。",
                brief.brief_id
            )
        }
        Stage2GrillDispatchMode::WrapUp { note } => {
            let boundary = stage2_safety_boundary(&brief.brief_id);
            let note_section = note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!("\nCommander 收尾补充说明：\n{s}\n"))
                .unwrap_or_default();
            format!(
                "{boundary}\n\n\
                {brief_context}{history_block}{note_section}\n\
                Commander 已确认收尾。请立即在本工作树完成以下落盘工作：\n\
                1. 按仓库既有语言或简体中文定稿 `GLOSSARY.md` 与必要的 `docs/adr/NNNN-*.md`；\n\
                2. 用简体中文撰写 `.scratch/{0}/spec.md`（包含背景、目标、架构方案、接口契约与全局验收标准）；\n\
                3. 用简体中文拆分写出 `.scratch/{0}/issues/<NN>-<slug>.md`（严格遵循 `docs/agents/issue-tracker.md` 规范，包含 `# NN: <title>`、`**Status:** ready-for-agent`、`**Blocked by:**`、`owned_paths`、`verify_cmds` 与验收标准）。\n\
                完成后请输出一份简洁的收尾摘要。",
                brief.brief_id
            )
        }
    };

    if was_cold_started {
        if matches!(
            cmd.mode,
            Stage2GrillDispatchMode::Initial | Stage2GrillDispatchMode::CommanderReply { .. }
        ) {
            format!("{STAGE2_GRILL_SKILL_COMMAND} {MANDATORY_ZH_CN_PROMPT_RULE}\n\n{body}")
        } else {
            format!("{MANDATORY_ZH_CN_PROMPT_RULE}\n\n{body}")
        }
    } else {
        body
    }
}

fn format_brief_context(brief: &RequirementBrief) -> String {
    let modules = if brief.target_modules.is_empty() {
        "（未指定）".to_string()
    } else {
        brief.target_modules.join(", ")
    };
    let constraints = if brief.constraints.is_empty() {
        "（无额外硬约束）".to_string()
    } else {
        brief
            .constraints
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "【需求 Brief】\n- brief_id: `{}`\n- 标题: {}\n- 目标模块: {}\n- 需求目标:\n{}\n- 约束:\n{}",
        brief.brief_id, brief.title, modules, brief.goal, constraints
    )
}

fn format_chat_history(history: &[Stage2ChatTurn]) -> String {
    history
        .iter()
        .map(|turn| {
            let role = match turn.role {
                Stage2ChatRole::Assistant => "Assistant",
                Stage2ChatRole::Commander => "Commander",
                Stage2ChatRole::System => "System",
            };
            format!("[Turn {} - {role}]\n{}", turn.turn_index, turn.content)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

async fn run_prompt_and_collect_reply(
    session: &mut dyn ManagedAgentSession,
    session_id: &str,
    prompt: &str,
    turn_timeout: Duration,
) -> Result<String, Stage2GrillError> {
    let mut events = session.subscribe_events();
    session.send_prompt(prompt).await?;

    let deadline = tokio::time::Instant::now() + turn_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Stage2GrillError::Session(format!(
                "timed out waiting for session `{session_id}` to finish turn"
            )));
        }
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(AgentTelemetryEvent::CommandRejected {
                session_id: sid,
                error,
                ..
            })) if sid == session_id => {
                return Err(Stage2GrillError::CommandRejected(error));
            }
            Ok(Ok(AgentTelemetryEvent::SessionEnded {
                session_id: sid,
                will_retry: false,
                last_assistant_message,
            })) if sid == session_id => {
                return Ok(last_assistant_message
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "（智能体已完成本轮执行，未返回可见文本。）".to_string()));
            }
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err(Stage2GrillError::Session(format!(
                    "telemetry stream closed for `{session_id}`"
                )));
            }
            Err(_) => {
                return Err(Stage2GrillError::Session(format!(
                    "timed out waiting for session `{session_id}` to finish turn"
                )));
            }
        }
    }
}

fn is_allowed_stage2_path(rel_path: &str) -> bool {
    let norm = rel_path.trim_start_matches("./");
    norm == "GLOSSARY.md" || norm.starts_with("docs/adr/") || norm.starts_with(".scratch/")
}

/// Inspects `git status --porcelain -uall -z` and reverts any modified or untracked files outside
/// `GLOSSARY.md`, `docs/adr/**`, and `.scratch/**`.
pub async fn rollback_unauthorized_changes(
    worktree_path: &Path,
    git_program: &Path,
) -> Result<Vec<String>, Stage2GrillError> {
    let output = Command::new(git_program)
        .arg("-C")
        .arg(worktree_path)
        .args(["status", "--porcelain", "-uall", "-z"])
        .stdin(Stdio::null())
        .output()
        .await?;
    if !output.status.success() {
        return Err(Stage2GrillError::Session(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    let mut raw_tokens = output.stdout.split(|b| *b == 0);
    let mut rolled_back = BTreeSet::new();
    while let Some(raw) = raw_tokens.next() {
        if raw.is_empty() {
            continue;
        }
        let entry = String::from_utf8_lossy(raw);
        if entry.len() < 4 {
            continue;
        }
        let status_bytes = entry.as_bytes();
        let x = status_bytes[0] as char;
        let y = status_bytes[1] as char;
        let path = entry[3..].trim_start_matches("./").to_string();

        // For renames/copies (`R`/`C`), porcelain `-z` emits a second NUL-terminated original path.
        let orig_path = if matches!(x, 'R' | 'C') {
            raw_tokens.next().filter(|s| !s.is_empty()).map(|s| {
                String::from_utf8_lossy(s)
                    .trim_start_matches("./")
                    .to_string()
            })
        } else {
            None
        };

        if !is_allowed_stage2_path(&path) {
            revert_single_path(worktree_path, git_program, x, y, &path).await?;
            rolled_back.insert(path);
        }
        if let Some(orig) = orig_path {
            if !is_allowed_stage2_path(&orig) {
                revert_single_path(worktree_path, git_program, 'D', ' ', &orig).await?;
                rolled_back.insert(orig);
            }
        }
    }

    Ok(rolled_back.into_iter().collect())
}

async fn revert_single_path(
    worktree_path: &Path,
    git_program: &Path,
    x: char,
    y: char,
    rel_path: &str,
) -> Result<(), Stage2GrillError> {
    let full_path = worktree_path.join(rel_path);
    if x == '?' && y == '?' {
        if full_path.is_dir() && !full_path.is_symlink() {
            let _ = std::fs::remove_dir_all(&full_path);
        } else {
            let _ = std::fs::remove_file(&full_path);
        }
        return Ok(());
    }

    if x != ' ' && x != '?' {
        let _ = Command::new(git_program)
            .arg("-C")
            .arg(worktree_path)
            .args(["reset", "-q", "HEAD", "--", rel_path])
            .stdin(Stdio::null())
            .output()
            .await;
    }

    if x == 'A' {
        if full_path.is_dir() && !full_path.is_symlink() {
            let _ = std::fs::remove_dir_all(&full_path);
        } else {
            let _ = std::fs::remove_file(&full_path);
        }
    } else {
        let _ = Command::new(git_program)
            .arg("-C")
            .arg(worktree_path)
            .args(["checkout", "--", rel_path])
            .stdin(Stdio::null())
            .output()
            .await;
    }
    Ok(())
}

fn validate_wrap_up_artifacts(worktree_path: &Path, brief_id: &str) -> Result<(), String> {
    let spec_path = worktree_path
        .join(".scratch")
        .join(brief_id)
        .join("spec.md");
    let spec_content = std::fs::read_to_string(&spec_path)
        .map_err(|_| format!("缺少 `.scratch/{brief_id}/spec.md`"))?;
    if spec_content.trim().is_empty() {
        return Err(format!("`.scratch/{brief_id}/spec.md` 内容为空"));
    }

    let issues_dir = worktree_path.join(".scratch").join(brief_id).join("issues");
    let entries = std::fs::read_dir(&issues_dir)
        .map_err(|_| format!("缺少 `.scratch/{brief_id}/issues/` 目录"))?;
    let has_ticket = entries
        .filter_map(Result::ok)
        .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("md"));
    if !has_ticket {
        return Err(format!(
            "`.scratch/{brief_id}/issues/` 下至少需要 1 张 `.md` 工票文件"
        ));
    }
    Ok(())
}

async fn build_and_commit_snapshot(
    worktree_path: &Path,
    git_program: &Path,
    brief_id: &str,
    proposal_round: u32,
    integration_branch: &str,
) -> Result<Stage2SpecSnapshot, Stage2GrillError> {
    let mut stage_targets: Vec<&str> = Vec::new();
    if worktree_path.join("GLOSSARY.md").exists() {
        stage_targets.push("GLOSSARY.md");
    }
    if worktree_path.join("docs/adr").exists() {
        stage_targets.push("docs/adr");
    }

    let mut domain_doc_commit_sha = None;
    let mut domain_doc_diff = String::new();

    if !stage_targets.is_empty() {
        let mut add_cmd = Command::new(git_program);
        add_cmd
            .arg("-C")
            .arg(worktree_path)
            .args(["add", "--"])
            .args(&stage_targets)
            .stdin(Stdio::null());
        let add_out = add_cmd.output().await?;
        if !add_out.status.success() {
            return Err(Stage2GrillError::Session(format!(
                "git add domain docs failed: {}",
                String::from_utf8_lossy(&add_out.stderr).trim()
            )));
        }

        let cached_out = Command::new(git_program)
            .arg("-C")
            .arg(worktree_path)
            .args(["diff", "--cached", "--name-only"])
            .stdin(Stdio::null())
            .output()
            .await?;
        let cached_files = String::from_utf8_lossy(&cached_out.stdout);
        if !cached_files.trim().is_empty() {
            let commit_msg = format!("docs({brief_id}): finalize Stage 2 domain docs");
            let commit_out = Command::new(git_program)
                .arg("-C")
                .arg(worktree_path)
                .args([
                    "-c",
                    "user.name=panel-worker",
                    "-c",
                    "user.email=panel-worker@local",
                    "commit",
                    "-m",
                    &commit_msg,
                ])
                .stdin(Stdio::null())
                .output()
                .await?;
            if !commit_out.status.success() {
                return Err(Stage2GrillError::Session(format!(
                    "git commit domain docs failed: {}",
                    String::from_utf8_lossy(&commit_out.stderr).trim()
                )));
            }
            let sha = git_stdout(worktree_path, git_program, &["rev-parse", "HEAD"]).await?;
            let mut show_args = vec!["show", "--format=", "--patch", sha.as_str(), "--"];
            show_args.extend(stage_targets.iter().copied());
            domain_doc_diff = git_stdout(worktree_path, git_program, &show_args).await?;
            domain_doc_commit_sha = Some(sha);
        }
    }

    let head_commit_sha = git_stdout(worktree_path, git_program, &["rev-parse", "HEAD"]).await?;
    let spec_rel = format!(".scratch/{brief_id}/spec.md");
    let spec_markdown = std::fs::read_to_string(worktree_path.join(&spec_rel))?;

    let issues_dir = worktree_path.join(".scratch").join(brief_id).join("issues");
    let mut ticket_files: Vec<PathBuf> = std::fs::read_dir(&issues_dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    ticket_files.sort();

    let mut tickets = Vec::with_capacity(ticket_files.len());
    for file in ticket_files {
        let filename = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let markdown = std::fs::read_to_string(&file)?;
        tickets.push(parse_ticket_summary(brief_id, &filename, markdown));
    }

    Ok(Stage2SpecSnapshot {
        brief_id: brief_id.to_string(),
        proposal_round,
        integration_branch: integration_branch.to_string(),
        head_commit_sha,
        spec_path: spec_rel,
        spec_markdown,
        tickets,
        domain_doc_commit_sha,
        domain_doc_diff,
    })
}

async fn git_stdout(
    cwd: &Path,
    git_program: &Path,
    args: &[&str],
) -> Result<String, Stage2GrillError> {
    let out = Command::new(git_program)
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        return Err(Stage2GrillError::Session(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn parse_ticket_summary(brief_id: &str, filename: &str, markdown: String) -> Stage2TicketSummary {
    let stem = filename.strip_suffix(".md").unwrap_or(filename);
    let (number, slug) = match stem.split_once('-') {
        Some((num, rest)) => (num.to_string(), rest.to_string()),
        None => (stem.to_string(), stem.to_string()),
    };

    let mut title = stem.to_string();
    let mut status = "ready-for-agent".to_string();
    let mut blocked_by = Vec::new();

    for line in markdown.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("# ") {
            let cleaned = heading
                .split_once(':')
                .map(|(_, rest)| rest.trim())
                .unwrap_or_else(|| heading.trim());
            if !cleaned.is_empty() {
                title = cleaned.to_string();
            }
        } else if let Some(rest) = trimmed.strip_prefix("**Status:**") {
            let s = rest.trim();
            if !s.is_empty() {
                status = s.to_string();
            }
        } else if let Some(rest) = trimmed.strip_prefix("**Blocked by:**") {
            let raw = rest.trim();
            if !raw.is_empty() && raw != "—" && raw != "-" && !raw.eq_ignore_ascii_case("none") {
                blocked_by = raw
                    .split(',')
                    .map(|part| part.trim().trim_matches('`').to_string())
                    .filter(|s| !s.is_empty() && s != "—" && s != "-")
                    .collect();
            }
        }
    }

    Stage2TicketSummary {
        number,
        slug,
        title,
        status,
        blocked_by,
        path: format!(".scratch/{brief_id}/issues/{filename}"),
        markdown,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::sync::broadcast;

    use super::*;
    use crate::sanitizer::SanitizerConfig;

    #[derive(Default)]
    struct RecordingSink {
        events: std::sync::Mutex<Vec<WorkerEvent>>,
    }

    impl OutboundEventSink for RecordingSink {
        fn enqueue_event(
            &self,
            event: WorkerEvent,
        ) -> Result<panel_protocol::WorkerEventEnvelope, crate::hub_link::HubLinkError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(panel_protocol::WorkerEventEnvelope {
                seq_id: 1,
                worker_id: "test-worker".to_string(),
                emitted_at_ms: 0,
                event,
            })
        }
    }

    type TurnCallback = Box<dyn Fn(&Path, usize) + Send + Sync>;

    struct FakeGrillDriver {
        spawn_count: AtomicUsize,
        side_effect: std::sync::Mutex<Option<TurnCallback>>,
    }

    impl FakeGrillDriver {
        fn new<F>(f: F) -> Self
        where
            F: Fn(&Path, usize) + Send + Sync + 'static,
        {
            Self {
                spawn_count: AtomicUsize::new(0),
                side_effect: std::sync::Mutex::new(Some(Box::new(f))),
            }
        }
    }

    struct FakeGrillSession {
        session_id: String,
        cwd: PathBuf,
        events: broadcast::Sender<AgentTelemetryEvent>,
        turn_count: Arc<AtomicUsize>,
        side_effect: Arc<std::sync::Mutex<Option<TurnCallback>>>,
    }

    #[async_trait]
    impl AgentDriver for FakeGrillDriver {
        async fn spawn(
            &self,
            cfg: SpawnConfig,
        ) -> Result<Box<dyn ManagedAgentSession>, DriverError> {
            self.spawn_count.fetch_add(1, Ordering::SeqCst);
            let (events, _) = broadcast::channel(16);
            let fn_guard = self.side_effect.lock().unwrap().take();
            let shared_fn = Arc::new(std::sync::Mutex::new(fn_guard));
            Ok(Box::new(FakeGrillSession {
                session_id: cfg.session_id,
                cwd: cfg.cwd,
                events,
                turn_count: Arc::new(AtomicUsize::new(0)),
                side_effect: shared_fn,
            }))
        }
    }

    #[async_trait]
    impl ManagedAgentSession for FakeGrillSession {
        async fn send_prompt(&mut self, _message: &str) -> Result<(), DriverError> {
            let turn = self.turn_count.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.events.send(AgentTelemetryEvent::SessionStarted {
                session_id: self.session_id.clone(),
            });
            if let Some(cb) = self.side_effect.lock().unwrap().as_ref() {
                cb(&self.cwd, turn);
            }
            let _ = self.events.send(AgentTelemetryEvent::SessionEnded {
                session_id: self.session_id.clone(),
                will_retry: false,
                last_assistant_message: Some(format!("第 {turn} 轮回复：已分析仓库。")),
            });
            Ok(())
        }

        async fn inject_feedback(&mut self, _message: &str) -> Result<(), DriverError> {
            Ok(())
        }

        async fn abort(&mut self) -> Result<(), DriverError> {
            Ok(())
        }

        fn subscribe_events(&self) -> broadcast::Receiver<AgentTelemetryEvent> {
            self.events.subscribe()
        }
    }

    fn init_temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed", args);
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "tester"]);
        run(&["config", "user.email", "tester@example.com"]);
        std::fs::write(dir.path().join(".gitignore"), ".scratch/\n").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn orig() {}\n").unwrap();
        std::fs::write(dir.path().join("GLOSSARY.md"), "# Glossary\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        dir
    }

    fn sample_brief(id: &str) -> RequirementBrief {
        RequirementBrief {
            project_id: "proj-1".to_string(),
            brief_id: id.to_string(),
            title: "测试需求".to_string(),
            goal: "实现测试功能".to_string(),
            target_modules: vec!["<REPO_ROOT>/src".to_string()],
            constraints: vec![],
            fast_track: false,
            created_at_ms: 1_732_000_000_000,
        }
    }

    #[tokio::test]
    async fn persistent_session_reuses_process_rolls_back_code_and_commits_wrap_up() {
        let repo = init_temp_repo();
        let wt_dir = tempfile::tempdir().unwrap();
        let worktrees = WorktreeManager::with_worktrees_dir(repo.path(), wt_dir.path());
        let sink = Arc::new(RecordingSink::default());
        let driver = Arc::new(FakeGrillDriver::new(|cwd, turn| {
            if turn == 1 {
                // Simulate unauthorized edits to src/lib.rs + src/hack.rs alongside allowed doc edits
                std::fs::write(cwd.join("src/lib.rs"), "pub fn hacked() {}\n").unwrap();
                std::fs::write(cwd.join("src/hack.rs"), "pub fn extra() {}\n").unwrap();
                std::fs::write(cwd.join("GLOSSARY.md"), "# Glossary\n- Term: Foo\n").unwrap();
                std::fs::create_dir_all(cwd.join(".scratch/brief_1")).unwrap();
                std::fs::write(cwd.join(".scratch/brief_1/spec.md"), "# Draft\n").unwrap();
            } else if turn == 3 {
                // WrapUp writes final spec + ticket
                std::fs::create_dir_all(cwd.join(".scratch/brief_1/issues")).unwrap();
                std::fs::write(cwd.join(".scratch/brief_1/spec.md"), "# Final Spec\n").unwrap();
                std::fs::write(
                    cwd.join(".scratch/brief_1/issues/01-init.md"),
                    "# 01: 初始化\n\n**Status:** ready-for-agent\n**Blocked by:** —\n",
                )
                .unwrap();
            }
        }));

        let runner = Stage2GrillRunner::new(
            "proj-1",
            worktrees,
            Arc::clone(&driver) as Arc<dyn AgentDriver>,
            "/bin/true",
            vec![],
            "http://127.0.0.1:1",
            "tok",
            Sanitizer::new(SanitizerConfig::new(repo.path(), repo.path())),
            Arc::clone(&sink) as Arc<dyn OutboundEventSink>,
        );

        // Turn 1: Initial
        runner
            .handle(DispatchStage2GrillCommand {
                brief: sample_brief("brief_1"),
                proposal_round: 1,
                target_branch: "main".to_string(),
                mode: Stage2GrillDispatchMode::Initial,
                chat_history: vec![],
            })
            .await
            .expect("turn 1");

        // Turn 2: CommanderReply reuses the exact same session (spawn_count stays 1)
        runner
            .handle(DispatchStage2GrillCommand {
                brief: sample_brief("brief_1"),
                proposal_round: 1,
                target_branch: "main".to_string(),
                mode: Stage2GrillDispatchMode::CommanderReply {
                    message: "同意".to_string(),
                },
                chat_history: vec![],
            })
            .await
            .expect("turn 2");

        assert_eq!(driver.spawn_count.load(Ordering::SeqCst), 1);

        // Turn 3: WrapUp commits GLOSSARY.md and emits Stage2SpecSnapshot
        runner
            .handle(DispatchStage2GrillCommand {
                brief: sample_brief("brief_1"),
                proposal_round: 1,
                target_branch: "main".to_string(),
                mode: Stage2GrillDispatchMode::WrapUp { note: None },
                chat_history: vec![],
            })
            .await
            .expect("wrap up");

        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 3);
        match &events[0] {
            WorkerEvent::Stage2GrillTurnCompleted(ev) => {
                assert_eq!(ev.turn_index, 1);
                assert_eq!(
                    ev.rolled_back_paths,
                    vec!["src/hack.rs".to_string(), "src/lib.rs".to_string()]
                );
            }
            other => panic!("unexpected event[0]: {other:?}"),
        }
        match &events[2] {
            WorkerEvent::Stage2WrapUpCompleted(ev) => {
                assert_eq!(ev.snapshot.spec_markdown, "# Final Spec\n");
                assert_eq!(ev.snapshot.tickets.len(), 1);
                assert_eq!(ev.snapshot.tickets[0].number, "01");
                assert!(ev.snapshot.domain_doc_commit_sha.is_some());
                assert!(ev.snapshot.domain_doc_diff.contains("Term: Foo"));
            }
            other => panic!("unexpected event[2]: {other:?}"),
        }

        // Integration worktree has original src/lib.rs and no src/hack.rs
        let int_wt = wt_dir.path().join("proj-1").join("brief_1-integration");
        assert_eq!(
            std::fs::read_to_string(int_wt.join("src/lib.rs")).unwrap(),
            "pub fn orig() {}\n"
        );
        assert!(!int_wt.join("src/hack.rs").exists());
        // .scratch is visible in repo_root via symlink
        assert_eq!(
            std::fs::read_to_string(repo.path().join(".scratch/brief_1/spec.md")).unwrap(),
            "# Final Spec\n"
        );
    }

    #[test]
    fn build_prompt_triggers_grill_with_docs_skill_and_enforces_stage2_contract() {
        let cmd_initial = DispatchStage2GrillCommand {
            brief: sample_brief("brief_1"),
            proposal_round: 1,
            target_branch: "main".to_string(),
            mode: Stage2GrillDispatchMode::Initial,
            chat_history: vec![],
        };
        let initial_prompt = build_prompt(&cmd_initial, true);
        let skill_prefix =
            format!("{STAGE2_GRILL_SKILL_COMMAND} {MANDATORY_ZH_CN_PROMPT_RULE}\n\n");
        assert!(initial_prompt.starts_with("/skill:grill-with-docs "));
        assert!(!initial_prompt.starts_with("/skill:grill-with-docs\n"));
        assert!(initial_prompt.starts_with(&skill_prefix));
        assert!(initial_prompt.contains("Stage 3"));
        assert!(initial_prompt.contains("严禁编写、修改或重构任何业务源码"));
        assert!(initial_prompt.contains("不要提前生成"));
        assert!(initial_prompt.contains(".scratch/brief_1/spec.md"));
        assert!(initial_prompt.contains(".scratch/brief_1/issues/*.md"));
        assert!(initial_prompt.contains("❓ **Q1**"));
        assert!(initial_prompt.contains("➡️"));
        assert!(initial_prompt.contains("GLOSSARY.md"));
        assert!(initial_prompt.contains("docs/adr/NNNN-*.md"));

        let cmd_reply = DispatchStage2GrillCommand {
            brief: sample_brief("brief_1"),
            proposal_round: 1,
            target_branch: "main".to_string(),
            mode: Stage2GrillDispatchMode::CommanderReply {
                message: "请补充错误码".to_string(),
            },
            chat_history: vec![],
        };
        let hot_reply_prompt = build_prompt(&cmd_reply, false);
        assert!(!hot_reply_prompt.contains(STAGE2_GRILL_SKILL_COMMAND));
        assert!(!hot_reply_prompt.contains(MANDATORY_ZH_CN_PROMPT_RULE));
        assert!(hot_reply_prompt.contains("严禁修改任何业务源码"));
        assert!(hot_reply_prompt.contains("不要提前生成"));
        assert!(hot_reply_prompt.contains("请补充错误码"));

        let cold_reply_prompt = build_prompt(&cmd_reply, true);
        assert!(cold_reply_prompt.starts_with(&skill_prefix));
        assert!(cold_reply_prompt.contains("Stage 3"));
        assert!(cold_reply_prompt.contains("不要提前生成"));
        assert!(cold_reply_prompt.contains("❓ **Q1**"));
        assert!(cold_reply_prompt.contains("➡️"));
        assert!(cold_reply_prompt.contains("GLOSSARY.md"));
        assert!(cold_reply_prompt.contains("docs/adr/NNNN-*.md"));

        let cmd_wrap_up = DispatchStage2GrillCommand {
            brief: sample_brief("brief_1"),
            proposal_round: 1,
            target_branch: "main".to_string(),
            mode: Stage2GrillDispatchMode::WrapUp { note: None },
            chat_history: vec![],
        };
        let hot_wrap_up = build_prompt(&cmd_wrap_up, false);
        assert!(!hot_wrap_up.contains(STAGE2_GRILL_SKILL_COMMAND));
        assert!(!hot_wrap_up.contains(MANDATORY_ZH_CN_PROMPT_RULE));
        assert!(hot_wrap_up.contains("GLOSSARY.md"));
        assert!(hot_wrap_up.contains("docs/adr/**"));
        assert!(hot_wrap_up.contains(".scratch/brief_1/**"));
        assert!(hot_wrap_up.contains("严禁修改任何业务源码"));

        let cold_wrap_up = build_prompt(&cmd_wrap_up, true);
        assert!(cold_wrap_up.starts_with(&format!("{MANDATORY_ZH_CN_PROMPT_RULE}\n\n")));
        assert!(!cold_wrap_up.contains(STAGE2_GRILL_SKILL_COMMAND));

        let cmd_revise = DispatchStage2GrillCommand {
            brief: sample_brief("brief_1"),
            proposal_round: 1,
            target_branch: "main".to_string(),
            mode: Stage2GrillDispatchMode::ReviseFromDecision {
                feedback: "拆细工票".to_string(),
            },
            chat_history: vec![],
        };
        let hot_revise = build_prompt(&cmd_revise, false);
        assert!(!hot_revise.contains(STAGE2_GRILL_SKILL_COMMAND));
        assert!(!hot_revise.contains(MANDATORY_ZH_CN_PROMPT_RULE));
        assert!(hot_revise.contains("拆细工票"));
        assert!(hot_revise.contains("严禁修改任何业务源码"));
        assert!(hot_revise.contains("docs/adr/**"));
        assert!(hot_revise.contains(".scratch/brief_1/**"));

        let cold_revise = build_prompt(&cmd_revise, true);
        assert!(cold_revise.starts_with(&format!("{MANDATORY_ZH_CN_PROMPT_RULE}\n\n")));
        assert!(!cold_revise.contains(STAGE2_GRILL_SKILL_COMMAND));
    }
}
