//! The script the `scripted-pi` stand-in executes, and the records it leaves behind.
//!
//! The Worker spawns a real child process for every Stage 2/Stage 3 session
//! ([`panel_worker::drivers::PiDriver`]), so the end-to-end suite has to give that child a mind:
//! this module is the file format the child reads and the harness writes.
//!
//! Two directories matter:
//!
//! * `<temp>/.panel-e2e/pi-script.json` — the script. The child finds it by walking up from its own
//!   working directory, which is why the path is not passed through the environment: every managed
//!   session runs *inside* the temporary repository's own tree (a Stage 2 snapshot or a Stage 3
//!   ticket worktree), so "walk up until the marker directory" is exact and needs no shared mutable
//!   environment.
//! * `<temp>/.panel-e2e/state/` — what the child did: every prompt it received, every IPC
//!   submission it made and its verdict, and the snapshot facts it observed from the inside.
//!
//! A session's *behaviour* is a function of its `PANEL_PROFILE` and the prompt it was given, which
//! is exactly how the real `pi` decides what to do: `stage2_explore` submits Stage 2.1, `stage2_compare`
//! submits Stage 2.3, and `stage3_ticket` implements the ticket in its worktree — including the
//! Phase A repair and the Phase B conflict absorption the self-healing scenario needs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The marker directory the scripted child walks up to find.
pub const STATE_DIR_NAME: &str = ".panel-e2e";

/// The script file name inside the marker directory.
pub const SCRIPT_FILE_NAME: &str = "pi-script.json";

/// The environment variable that names the marker directory outright.
///
/// The child normally finds it by walking up from its working directory, which is how a *real*
/// deployment would look. The variable is the harness's fallback for the one case the walk cannot
/// cover — a session whose working directory was reclaimed before the child looked — so a
/// mis-sequenced round fails on an assertion instead of looking like an agent that said nothing.
pub const STATE_DIR_ENV: &str = "PANEL_E2E_DIR";

/// Per-brief Stage 2 + Stage 3 behaviour for multi-brief scenarios.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BriefScript {
    /// The commit the Stage 2 snapshot is detached at.
    pub head_commit_sha: String,
    /// The integration branch a conflicted Phase B must absorb.
    pub integration_branch: String,
    /// Stage 2.1 behaviour.
    pub explore: ExploreScript,
    /// Stage 2.3 behaviour.
    pub compare: CompareScript,
    /// Stateless `SpecQuery` behaviour.
    #[serde(default)]
    pub spec_query: SpecQueryScript,
    /// Stage 3 `implement_flow_orchestrator` behaviour.
    #[serde(default)]
    pub implement_flow: ImplementFlowScript,
    /// Per-ticket Stage 3 behaviour, keyed by ticket id.
    pub tickets: std::collections::BTreeMap<String, TicketScript>,
}

/// Everything one end-to-end run tells the stand-in agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PiScript {
    /// The bound repository's absolute path (the developer's main working tree).
    pub repo_root: PathBuf,
    /// The requirement every submission names (single-brief default).
    pub brief_id: String,
    /// The commit the Stage 2 snapshot is detached at (single-brief default).
    pub head_commit_sha: String,
    /// The integration branch a conflicted Phase B must absorb (single-brief default).
    pub integration_branch: String,
    /// Stage 2.1 behaviour (single-brief default).
    pub explore: ExploreScript,
    /// Stage 2.3 behaviour (single-brief default).
    pub compare: CompareScript,
    /// Stateless `SpecQuery` behaviour (single-brief default).
    #[serde(default)]
    pub spec_query: SpecQueryScript,
    /// Stage 3 `implement_flow_orchestrator` behaviour (single-brief default).
    #[serde(default)]
    pub implement_flow: ImplementFlowScript,
    /// Per-ticket Stage 3 behaviour, keyed by ticket id (single-brief default).
    pub tickets: std::collections::BTreeMap<String, TicketScript>,
    /// Optional per-brief overrides keyed by `brief_id` (used by concurrent multi-brief scenarios).
    #[serde(default)]
    pub briefs: std::collections::BTreeMap<String, BriefScript>,
    /// The TypeScript entry point the child runs to submit Stage 2 through the real L1 bridge
    /// (`packages/pi-panel-bridge`), rather than posting the IPC envelope itself.
    #[serde(default)]
    pub bridge_cli: Option<PathBuf>,
    /// The TypeScript entry point the child runs to ask the same extension's `tool_call` hook for a
    /// verdict on a write or shell call.
    #[serde(default)]
    pub gate_cli: Option<PathBuf>,
}

impl PiScript {
    /// Read the script a child process finds from the environment or by walking up from `start`.
    pub fn discover(start: &Path) -> Option<(PathBuf, Self)> {
        let dir = state_dir_from(start)?;
        let path = dir.join(SCRIPT_FILE_NAME);
        let raw = std::fs::read_to_string(&path).ok()?;
        let script = serde_json::from_str(&raw).ok()?;
        Some((dir, script))
    }
}

/// The `<temp>/.panel-e2e` directory: `PANEL_E2E_DIR` when set, else the nearest one above `start`.
pub fn state_dir_from(start: &Path) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(STATE_DIR_ENV).map(PathBuf::from) {
        if dir.is_dir() {
            return Some(dir);
        }
    }
    let mut cursor = Some(start);
    while let Some(dir) = cursor {
        let candidate = dir.join(STATE_DIR_NAME);
        if candidate.is_dir() {
            return Some(candidate);
        }
        cursor = dir.parent();
    }
    None
}

/// What Stage 2.1 submits.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExploreScript {
    /// The sanitized facts a clean submission carries.
    pub repo_facts: serde_json::Value,
    /// The Worker's own proposal.
    pub worker_proposal: serde_json::Value,
    /// Three deliberate violations the *first* submission of the session carries, so the harness can
    /// prove the `422` in-turn self-repair loop. `None` in the happy path.
    #[serde(default)]
    pub poison: Option<Poison>,
    /// Optional `DomainDocDraft` submitted in Stage 2.1 (`/grill-with-docs` carry-forward).
    #[serde(default)]
    pub domain_doc_draft: Option<serde_json::Value>,
    /// An absolute path the session waits for before it submits.
    ///
    /// This is how a scenario holds a round "mid-execution": the agent is exploring, has not spoken
    /// yet, and the harness can cut the network underneath it. `None` submits immediately.
    #[serde(default)]
    pub hold_until: Option<String>,
}

/// The three redline violations the in-turn repair scenario injects on the first submission.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Poison {
    /// A simulated provider credential (`sk-proj-…`).
    pub secret: String,
    /// An RFC1918 address.
    pub private_ip: String,
    /// A 20-line control-flow implementation body.
    pub implementation_body: String,
    /// The field path the poisoned facts carry the violations in.
    pub field: String,
}

/// What one Stage 2.3 submission carries.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompareScript {
    /// The whole `ComparisonReport`.
    pub report: serde_json::Value,
    /// The violations the *first* submission of the session carries, so the harness can prove the
    /// `422` in-turn self-repair loop on the 2.3 gate as well as on 2.1. `None` in the happy path.
    #[serde(default)]
    pub poison: Option<ComparePoison>,
}

/// The three redline violations a poisoned Stage 2.3 submission carries.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComparePoison {
    /// A simulated provider credential (`sk-proj-…`).
    pub secret: String,
    /// An RFC1918 address.
    pub private_ip: String,
    /// A 20-line control-flow implementation body.
    pub implementation_body: String,
    /// The report field the poisoned text is spliced into.
    pub field: String,
}

/// What one Stage 3 ticket session does.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TicketScript {
    /// Files the initial turn writes (relative to the worktree), each as `(path, contents)`.
    pub writes: Vec<(String, String)>,
    /// The commit message the initial turn uses.
    pub commit_message: String,
    /// The integration branch this ticket's Phase B repair absorbs, when it is not the script's
    /// [`PiScript::integration_branch`] (a scenario driving two requirements at once sets it per
    /// ticket). It is the script's own knowledge of the ticket, which is why it is here rather than
    /// read out of the verifier's prose.
    #[serde(default)]
    pub integration_branch: Option<String>,
    /// The phase each **repair** prompt of this ticket's session is answering, in order.
    ///
    /// The verifier steers its diagnosis back into the same session as a prompt, and the scripted
    /// agent decides what to do about it from this list — not from the prompt's prose. The old
    /// selector matched the diagnosis text (`"Phase A (VerifyingTicket)"`), so rewording one sentence
    /// in `verify_loop` would silently have turned every self-healing scenario into a no-op that only
    /// showed up as a `Succeeded` timeout. The phase a ticket will fail in is part of what the
    /// scenario *sets up*, so it is declared here and the diagnosis is evidence the scenario asserts
    /// on, never a control-flow input.
    #[serde(default)]
    pub repairs: Vec<RepairPhase>,
    /// Files a Phase A repair prompt writes.
    #[serde(default)]
    pub repair_writes: Vec<(String, String)>,
    /// The commit message the Phase A repair uses.
    #[serde(default)]
    pub repair_commit_message: String,
    /// Files a Phase B conflict repair writes *after* merging the integration branch.
    #[serde(default)]
    pub conflict_writes: Vec<(String, String)>,
    /// Files the initial turn tries to write outside its `owned_paths`, each as `(path, contents)`,
    /// as a `write` tool call **through the L1 `tool_call` hook**.
    ///
    /// The child asks `packages/pi-panel-bridge` for a verdict before it touches the file — the two
    /// beats a real `pi` executes — records the verdict in `state/gate_probes/`, and writes the file
    /// only when the hook allowed it. A blocked attempt never reaches the worktree; that is the L1
    /// half of `owned_paths`, asserted in-turn.
    #[serde(default)]
    pub out_of_bounds_writes: Vec<(String, String)>,
    /// Files the initial turn writes without asking L1 at all: the write the extension cannot see
    /// (a shell redirect, a `pi` started without it, a second tool that is not in `WRITE_TOOL_NAMES`).
    ///
    /// These land in the worktree, and the diff they leave is what Phase A's `git diff --name-only`
    /// has to catch — the second, independent half of the boundary.
    #[serde(default)]
    pub unhooked_writes: Vec<(String, String)>,
    /// High-risk shell commands the initial turn puts to the real L1 `tool_call` hook
    /// (`toolName: "bash"`), exercising blocking Tier 2 approval (`POST /ipc/v1/tier2/gate-check`).
    #[serde(default)]
    pub tier2_commands: Vec<String>,
    /// When true, the initial turn waits mid-turn for a live `streamingBehavior: "steer"` prompt
    /// delivered on stdin via `HubCommand::InjectFeedback`, records it in `state/steers/`, and
    /// then completes the turn in the same live process.
    #[serde(default)]
    pub await_steer_feedback: bool,
}

/// Which verification phase a scripted repair answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairPhase {
    /// The ticket's own check failed (or its diff left `owned_paths`): write `repair_writes`.
    PhaseA,
    /// The integration branch could not be merged: absorb it with `conflict_writes`.
    PhaseB,
}

/// What a stateless `SpecQuery` (`--print --no-session --tools read,grep,find,ls`) invocation prints.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpecQueryScript {
    /// Markdown answer printed to stdout (may include `<REPO_ROOT>/...` citations).
    pub answer: String,
}

/// What an `ask_human_decision` call asks the Commander during `implement_flow_orchestrator`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AskHumanDecisionScript {
    /// Question presented to the Commander.
    pub question: String,
    /// Concrete choices offered.
    pub options: Vec<String>,
    /// Recommended option (must be in `options`).
    pub recommended_option: String,
    /// Repository context for the decision.
    pub context: String,
}

/// One ticket row written to `.pi/matt-implement/<brief_id>/ledger.md`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImplementFlowTicketScript {
    /// Ticket identifier.
    pub ticket_id: String,
    /// Ticket status (`done`, `running`, `paused`, etc.).
    pub status: String,
    /// Optional reviewer status.
    #[serde(default)]
    pub review_status: String,
    /// Optional notes.
    #[serde(default)]
    pub notes: String,
}

/// What a Stage 3 `implement_flow_orchestrator` session does.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImplementFlowScript {
    /// Files written and committed on `panel/<brief_id>/integration` during the main run.
    #[serde(default)]
    pub writes: Vec<(String, String)>,
    /// Commit message for `writes`.
    #[serde(default)]
    pub commit_message: String,
    /// Ticket rows written to `.pi/matt-implement/<brief_id>/ledger.md`.
    #[serde(default)]
    pub ledger_tickets: Vec<ImplementFlowTicketScript>,
    /// Optional JSON lines appended to `.pi/matt-implement/<brief_id>/events.jsonl`.
    #[serde(default)]
    pub events_lines: Vec<serde_json::Value>,
    /// Optional L1 `ask_human_decision` call made during the initial run.
    #[serde(default)]
    pub ask_human_decision: Option<AskHumanDecisionScript>,
    /// When `Some(...)`, the first non-resume run writes `ledger.md` with `state: running` and
    /// `notes.md` with this text, then ends the turn without `state: complete` — triggering
    /// `ImplementFlowRunner`'s silent-pause fallback `HumanDecisionRequested` and Cold Resume.
    #[serde(default)]
    pub silent_pause_notes: Option<String>,
    /// When true, the initial run waits mid-turn for a `streamingBehavior: "steer"` prompt on stdin.
    #[serde(default)]
    pub await_steer_feedback: bool,
    /// Optional marker file path that a `Cold Resume` invocation waits on before completing,
    /// keeping the resumed Stage 3 session live until cancelled or released.
    #[serde(default)]
    pub cold_resume_hold_until: Option<String>,
    /// Files written and committed when resumed for `Stage 4 Reject & Rework`.
    #[serde(default)]
    pub rework_writes: Vec<(String, String)>,
    /// Commit message for `rework_writes`.
    #[serde(default)]
    pub rework_commit_message: String,
}

// ---------------------------------------------------------------------------
// What the child records
// ---------------------------------------------------------------------------

/// One prompt the child received.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptRecord {
    /// The `PANEL_SESSION_ID` the prompt arrived on.
    pub session_id: String,
    /// The `PANEL_PROFILE` of the session.
    pub profile: String,
    /// The ticket id, when the session is ticket-scoped.
    pub ticket_id: Option<String>,
    /// The message text.
    pub message: String,
}

/// One IPC submission the child made and the verdict the L1 bridge returned for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionRecord {
    /// The session that submitted.
    pub session_id: String,
    /// The endpoint the bridge posted to.
    pub endpoint: String,
    /// Which attempt this was inside the same turn (1-based).
    pub attempt: u32,
    /// Which prompt of the session the submission belonged to, 1-based (the first prompt of a session
    /// is `1`). Two submissions with the same `turn` were made in the same turn, which is what
    /// "in-turn self-repair" means.
    pub turn: u32,
    /// The status `packages/pi-panel-bridge` classified: `200` accepted, `422` violations, `0` when
    /// the bridge could not classify an answer (a transport failure or a non-422 rejection).
    pub status: u16,
    /// `isError` from the tool result — the flag `pi` turns into a failed tool call the model must
    /// repair in the same turn.
    pub is_error: bool,
    /// The tool's message text: the actionable field paths and remediation hints on a refusal.
    pub text: String,
    /// The tool result the bridge returned, verbatim.
    pub body: serde_json::Value,
    /// The violations the Worker named, when it refused the submission.
    #[serde(default)]
    pub violation_codes: Vec<String>,
}

/// One `tool_call` the child asked the L1 extension about, and the verdict it got back.
///
/// The two fields together are the redline: `blocked` is what the shipped
/// `pi-panel-bridge` hook decided about a write, and `written` is what the child then did about it.
/// An agent that ignored the hook would show up as `blocked: true, written: true`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateProbeRecord {
    /// The session that asked.
    pub session_id: String,
    /// The ticket the session was implementing.
    pub ticket_id: Option<String>,
    /// The tool the call claimed to be (`write`).
    pub tool_name: String,
    /// The path the call named, as the tool call spelled it.
    pub target: String,
    /// The ticket's `owned_paths`, as the bridge saw them.
    pub owned_paths: Vec<String>,
    /// Whether the hook returned a block.
    pub blocked: bool,
    /// The hook's reason text, verbatim.
    pub reason: String,
    /// Whether the child wrote the file anyway (it must not, when `blocked`).
    pub written: bool,
    /// How long the hook call took in milliseconds (useful for asserting in-place blocking waits).
    #[serde(default)]
    pub elapsed_ms: u64,
}

/// One live `streamingBehavior: "steer"` feedback prompt received mid-turn on stdin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteerRecord {
    /// The `PANEL_SESSION_ID` that received the steer prompt.
    pub session_id: String,
    /// The ticket the session was implementing, when ticket-scoped.
    pub ticket_id: Option<String>,
    /// The `streamingBehavior` field carried on the JSONL command.
    pub streaming_behavior: String,
    /// The Commander's message text.
    pub message: String,
}

/// The read-only snapshot facts the child observed from *inside* the snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotObservation {
    /// `git rev-parse --abbrev-ref HEAD` — `HEAD` means a detached checkout.
    pub head_ref: String,
    /// The commit the snapshot is detached at.
    pub head_sha: String,
    /// Whether a fresh file could be created inside the snapshot (it must not be).
    pub writable: bool,
    /// `git status --porcelain` inside the snapshot: empty proves the checkout carries none of the
    /// main working tree's uncommitted edits.
    pub status_porcelain: String,
    /// The probed file's content *inside the snapshot* — the committed version.
    pub snapshot_file: String,
    /// The same file's content in the main working tree, read at the absolute repository root the
    /// script names. Compared with [`Self::snapshot_file`] it is the isolation evidence: two
    /// checkouts of one repository, and only the main one carries the uncommitted edit.
    pub main_worktree_file: String,
    /// Whether the snapshot path sits inside the repository root (it must not).
    pub inside_repo_root: bool,
    /// Absolute working directory path of the snapshot session.
    #[serde(default)]
    pub cwd: String,
    /// Map of `<brief_id>` -> contents of `.scratch/<brief_id>/spec.md` visible inside the snapshot.
    #[serde(default)]
    pub scratch_specs: std::collections::BTreeMap<String, String>,
}

/// A session the child started for, recorded before it reads its first prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStart {
    /// The `PANEL_SESSION_ID`.
    pub session_id: String,
    /// The `PANEL_PROFILE`.
    pub profile: String,
    /// The working directory the Worker spawned the child in.
    pub cwd: String,
    /// The agent's own argv, so the read-only tool allowlist is observable.
    pub args: Vec<String>,
}

/// Everything one Stage 3 session did to its worktree.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TicketRecord {
    /// The ticket the session implemented.
    pub ticket_id: String,
    /// What the session did, in order: `initial`, `phase_a_repair`, `phase_b_conflict`.
    pub actions: Vec<String>,
    /// The commits it created.
    pub commits: Vec<String>,
    /// The conflicting paths Git reported, when a merge conflicted.
    #[serde(default)]
    pub conflicted_paths: Vec<String>,
    /// When the session's first turn started, in Unix milliseconds.
    #[serde(default)]
    pub started_at_ms: i64,
    /// When the session's last turn finished, in Unix milliseconds.
    #[serde(default)]
    pub finished_at_ms: i64,
}

/// Read every record of one kind from the state directory.
pub fn read_records<T: for<'de> Deserialize<'de>>(state_dir: &Path, name: &str) -> Vec<T> {
    let path = state_dir.join(name);
    let Ok(list) = std::fs::read_dir(&path) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = list
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|raw| serde_json::from_str(&raw).ok())
        .collect()
}

/// Write one record into `<state>/<dir>/<name>.json`, creating the directory.
///
/// The child and the scenarios share this so the on-disk record format has exactly one home: a field
/// added to a record type does not have to be mirrored by a second writer.
pub fn append_record<T: serde::Serialize>(state_dir: &Path, dir: &str, name: &str, record: &T) {
    let dir = state_dir.join(dir);
    std::fs::create_dir_all(&dir).expect("state directory");
    std::fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_string_pretty(record).expect("record serializes"),
    )
    .expect("record written");
}
