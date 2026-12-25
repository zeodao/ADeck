//! Stage 1-4 domain payloads: the cross-module business contract.
//!
//! Every type here is a plain data structure with `serde` JSON support and a `JsonSchema`
//! derive, so `panel-hub`, `panel-worker`, `panel-web`, and `pi-panel-bridge` compile against
//! exactly the same wire shapes. Vocabulary follows `GLOSSARY.md`; local repository paths are
//! always carried as `<REPO_ROOT>/...` after the three-layer sanitizer.
//!
//! No payload may carry private implementation source code: file diffs are statistics only and
//! public contract diffs are bodiless signatures. Exceptions for verbatim Commander-facing
//! Markdown projections are `Stage2SpecSnapshot.spec_markdown` and
//! `ImplementFlowLedgerSnapshot.acceptance_guide_excerpt` (ADR-0023).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The schema version every Stage 2 wire artifact must carry.
pub const STAGE2_SCHEMA_VERSION: &str = "stage2.v2";

/// Display name of the per-Worker `AnonymousProject` container (`ADR-0018`).
pub const ANONYMOUS_PROJECT_NAME: &str = "Anonymous Project";

/// Deterministic `project_id` for a Worker's `AnonymousProject` (`anon:<worker_id>`).
pub fn anonymous_project_id(worker_id: &str) -> String {
    format!("anon:{worker_id}")
}

/// Supported coding-agent runtimes for `UnmanagedAgentSession` bridges (`ADR-0018`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntimeKind {
    /// `pi` coding agent runtime.
    Pi,
    /// OpenCode coding agent runtime.
    #[serde(rename = "opencode")]
    OpenCode,
    /// Antigravity (`agy`) coding agent runtime.
    Antigravity,
}

impl AgentRuntimeKind {
    /// Wire representation matching serde (`"pi"`, `"opencode"`, `"antigravity"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            AgentRuntimeKind::Pi => "pi",
            AgentRuntimeKind::OpenCode => "opencode",
            AgentRuntimeKind::Antigravity => "antigravity",
        }
    }
}

// ---------------------------------------------------------------------------
// Stage 1 (`Discuss`)
// ---------------------------------------------------------------------------

/// Severity level for a deterministic [`ProjectHealthFinding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HealthSeverity {
    /// Informational finding that does not block workflow execution.
    Info,
    /// Actionable warning about repository harness or workstation readiness.
    Warning,
}

/// Deterministic rule code for a [`ProjectHealthFinding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectHealthCode {
    /// `AGENTS.md` or `CLAUDE.md` exceeds size/line-count budget.
    AgentsDocBloat,
    /// `AGENTS.md` or `CLAUDE.md` contains a broken relative Markdown link.
    AgentsDocBrokenLink,
    /// `global_acceptance_cmds` is empty or unconfigured.
    MissingAcceptanceCmds,
    /// `Landlock` sandbox is unavailable or running in degraded mode.
    SandboxDegraded,
    /// `pi` binary is missing or not executable on the workstation.
    PiBinaryUnavailable,
    /// Repository resides on a slow WSL `/mnt/*` 9P mount.
    Wsl9pSlowMount,
    /// Stale worktree registrations, `.stale-*` or orphan directories, or dangling managed/subagent branches.
    WorktreeHygiene,
}

/// One deterministic repository or workstation health finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectHealthFinding {
    /// Deterministic rule identifier.
    pub code: ProjectHealthCode,
    /// Finding severity (`info` or `warning`).
    pub severity: HealthSeverity,
    /// Short human-readable summary.
    pub summary: String,
    /// Optional remediation detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional `<REPO_ROOT>`-normalized or relative file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Project-level sanitized metadata, scanned when a project is bound or `HEAD` advances.
///
/// Available in Stage 1 so the Commander can pick the modules a requirement touches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoBaselineFacts {
    /// Owning project identifier.
    pub project_id: String,
    /// Commit the facts were scanned at.
    pub head_commit_sha: String,
    /// Detected languages and frameworks.
    pub tech_stack: Vec<String>,
    /// `<REPO_ROOT>`-normalized module topology.
    pub module_topology: Vec<ModuleTopologyEntry>,
    /// The project's build and test commands.
    pub build_and_test_cmds: Vec<String>,
    /// Deterministic project and workstation health findings.
    #[serde(default)]
    pub health_findings: Vec<ProjectHealthFinding>,
    /// Scan timestamp in Unix milliseconds.
    pub scanned_at_ms: i64,
}

/// One `<REPO_ROOT>`-normalized module in the baseline topology.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModuleTopologyEntry {
    /// `<REPO_ROOT>/…` path of the module root.
    pub path: String,
    /// One-line responsibility summary.
    pub summary: String,
    /// `<REPO_ROOT>/…` paths this module depends on.
    pub depends_on: Vec<String>,
}

/// The frozen Stage 1 output: goal, target modules, constraints, and `fast_track` mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequirementBrief {
    /// Owning project identifier.
    pub project_id: String,
    /// Requirement identifier; the integration branch is derived from it.
    pub brief_id: String,
    /// Short human-facing title.
    pub title: String,
    /// The user's stated goal.
    pub goal: String,
    /// Modules the requirement targets, as `<REPO_ROOT>/…` paths.
    pub target_modules: Vec<String>,
    /// Hard constraints the solution must respect.
    pub constraints: Vec<String>,
    /// When true, Stage 2 skips the blind external proposal.
    pub fast_track: bool,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
}

// ---------------------------------------------------------------------------
// Stage 2 (`Specify`)
// ---------------------------------------------------------------------------

/// Requirement-specific objective facts extracted during Stage 2.1, capped at 24 KB.
///
/// `public_contracts` carries bodiless type/trait/interface signatures only: the sanitizer
/// blocks implementation bodies before these facts leave the work PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SanitizedRepoFacts {
    /// The requirement these facts were extracted for.
    pub brief_id: String,
    /// Commit the facts were extracted at.
    pub head_commit_sha: String,
    /// Public contract facts for the targeted modules.
    pub public_contracts: Vec<PublicContractFact>,
    /// Architectural constraints and known debt the solution must accommodate.
    pub constraints_and_debt: Vec<String>,
}

/// A single public contract signature in the sanitized facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PublicContractFact {
    /// `<REPO_ROOT>/…` path of the declaring file.
    pub path: String,
    /// Kind of the declared item.
    pub item_kind: ContractItemKind,
    /// The signature, without any body.
    pub signature: String,
}

/// Kinds of public contract items carried by `SanitizedRepoFacts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContractItemKind {
    /// A struct definition.
    Struct,
    /// An enum definition.
    Enum,
    /// A trait definition.
    Trait,
    /// A function signature.
    Function,
    /// A type alias.
    TypeAlias,
}

/// The homogeneous proposal schema shared by `WorkerProposal`, `McpProposal`, and
/// `SynthesizedProposal`.
///
/// `solution-mcp` sees only `RequirementBrief` plus `SanitizedRepoFacts`, so every unverified
/// premise it states must be tagged `AssumptionProvenance::Inferred`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProposalBody {
    /// The author's restatement of the requirement.
    pub understanding: String,
    /// Proposed architectural changes.
    pub architecture_changes: Vec<String>,
    /// Interfaces and the data flow between them.
    pub interface_and_data_flow: String,
    /// UX or interaction consequences of the change.
    pub ux_or_interaction_design: String,
    /// Explicit premises, each tagged with its provenance.
    pub assumptions: Vec<ProposalAssumption>,
    /// Risks with their mitigations.
    pub risks_and_mitigations: Vec<RiskMitigation>,
    /// Expected size of the change.
    pub estimated_scope: EstimatedScope,
}

/// A single premise of a proposal, tagged with whether the repository proved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProposalAssumption {
    /// The premise itself.
    pub statement: String,
    /// How the premise was established.
    pub provenance: AssumptionProvenance,
}

/// How a proposal premise was established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AssumptionProvenance {
    /// Confirmed against `SanitizedRepoFacts`.
    VerifiedInRepo,
    /// Unconfirmed; the Worker must reality-check it in Stage 2.3.
    Inferred,
}

/// A risk paired with the mitigation the proposal relies on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RiskMitigation {
    /// The risk.
    pub risk: String,
    /// How the proposal mitigates it.
    pub mitigation: String,
}

/// The expected size of a proposed change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EstimatedScope {
    /// Coarse complexity class.
    pub complexity: ScopeComplexity,
    /// `<REPO_ROOT>/…` modules the change would touch.
    pub modules_touched: Vec<String>,
    /// Rough number of Stage 3 tickets expected.
    pub estimated_ticket_count: u32,
}

/// Coarse complexity class of a proposed change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScopeComplexity {
    /// A single small change.
    Small,
    /// A multi-file change within one module.
    Medium,
    /// A cross-module change.
    Large,
}

/// One Stage 2.3 verification of an `McpProposal` assumption against real source code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RealityCheckItem {
    /// The external assumption being checked.
    pub assumption: String,
    /// The verdict the Worker reached.
    pub verdict: RealityVerdict,
    /// `<REPO_ROOT>/path:line` evidence for the verdict.
    pub code_reference: String,
    /// Optional explanation.
    pub note: String,
}

/// The verdict of a Stage 2.3 reality check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RealityVerdict {
    /// The assumption holds in the real repository.
    Verified,
    /// The assumption contradicts existing code.
    Conflict,
    /// The assumption cannot be implemented in this repository.
    Infeasible,
    /// A dependency the assumption relies on is absent.
    MissingDep,
}

/// A high-value `McpProposal` design point the Worker adopted into the synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdoptedIdea {
    /// The adopted idea.
    pub idea: String,
    /// Why it improves the synthesized proposal.
    pub rationale: String,
}

/// An `McpProposal` idea the Worker rejected on the evidence of real code.
///
/// `code_reference` must be a `<REPO_ROOT>/path:line` citation, so a rejection can never be a
/// bare opinion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RejectedIdea {
    /// The rejected idea.
    pub idea: String,
    /// `<REPO_ROOT>/path:line` evidence of the conflict.
    pub code_reference: String,
    /// Why the evidence defeats the idea.
    pub reason: String,
}

/// A question the Commander must answer before the spec can be frozen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpenQuestion {
    /// Question identifier, stable across rounds for the same brief.
    pub question_id: String,
    /// The question text.
    pub question: String,
    /// The answers offered to the Commander.
    pub options: Vec<String>,
    /// When true, `Approve & Freeze Spec` stays blocked until answered.
    pub mandatory: bool,
    /// The Commander's answer, once given.
    pub answer: Option<String>,
    /// Optional recommended option from the exploring agent.
    #[serde(default)]
    pub recommended: Option<String>,
    /// Whether the Commander may enter a custom free-text answer in addition to `options`.
    #[serde(default)]
    pub allow_custom_answer: bool,
}

/// One proposed addition or update to `GLOSSARY.md` produced during Stage 2 `/grill-with-docs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GlossaryEntryDraft {
    /// Canonical domain term.
    pub term: String,
    /// Concise definition for `GLOSSARY.md`.
    pub definition: String,
    /// Optional section heading in `GLOSSARY.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
}

/// One proposed Architecture Decision Record (`docs/adr/NNNN-*.md`) drafted during Stage 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdrDraft {
    /// Target filename under `docs/adr/` (e.g. `0016-short-slug.md`).
    pub filename: String,
    /// Human-facing ADR title.
    pub title: String,
    /// ADR status (e.g. `proposed` or `accepted`).
    #[serde(default)]
    pub status: String,
    /// Context and problem statement.
    pub context: String,
    /// Chosen decision.
    pub decision: String,
    /// Expected consequences.
    #[serde(default)]
    pub consequences: Vec<String>,
}

/// Stage 2 `/grill-with-docs` domain documentation updates (`GLOSSARY.md` + `docs/adr/`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DomainDocDraft {
    /// Proposed additions or updates to `GLOSSARY.md`.
    #[serde(default)]
    pub glossary_updates: Vec<GlossaryEntryDraft>,
    /// Proposed Architecture Decision Records under `docs/adr/`.
    #[serde(default)]
    pub adr_drafts: Vec<AdrDraft>,
}

/// One answered (or surfaced) Q&A entry recorded across Stage 2 `/grill-with-docs` rounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2GrillQaEntry {
    /// 1-based grill round in which the question was raised.
    pub grill_round: u32,
    /// Stable question identifier.
    pub question_id: String,
    /// The question text presented to the Commander.
    pub question: String,
    /// Offered options.
    pub options: Vec<String>,
    /// The Commander's chosen answer, if answered.
    pub answer: Option<String>,
}

/// Accumulated multi-round `/grill-with-docs` ledger carried across Stage 2 exploration rounds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2GrillLedger {
    /// Deduplicated `<REPO_ROOT>/...` file paths surfaced across all rounds so far.
    #[serde(default)]
    pub exposed_files: Vec<String>,
    /// Chronological Q&A history from prior grill rounds.
    #[serde(default)]
    pub qa_history: Vec<Stage2GrillQaEntry>,
    /// Commander feedback notes submitted alongside grill answers.
    #[serde(default)]
    pub commander_notes: Vec<String>,
}

/// The complete Stage 2 decision package submitted by the Worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComparisonReport {
    /// Always [`STAGE2_SCHEMA_VERSION`].
    pub schema_version: String,
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement this round belongs to.
    pub brief_id: String,
    /// 1-based Stage 2 round this report was produced in.
    pub proposal_round: u32,
    /// The round this one supersedes, when the Commander asked for another pass.
    pub parent_round: Option<u32>,
    /// Commit the round explored.
    pub head_commit_sha: String,
    /// Mirrors `RequirementBrief::fast_track`.
    pub fast_track: bool,
    /// Set when Stage 2 fell back to the Worker's proposal alone because the external proposal
    /// never arrived.
    ///
    /// This is **not** fast-track mode: the Commander asked for a comparison and the external half
    /// failed, so the round is degraded rather than exempt by design. It is what lets
    /// [`ComparisonReport::validate`](crate::validation::ComparisonReport::validate) accept a
    /// report with no `mcp_proposal` and therefore no external evidence lists (P0-8).
    #[serde(default)]
    pub degraded_single_proposal: bool,
    /// The Worker's own proposal, authored with full access to the source tree.
    pub worker_proposal: ProposalBody,
    /// The blind external proposal; absent in fast-track mode.
    pub mcp_proposal: Option<ProposalBody>,
    /// Reality checks of the external proposal's assumptions.
    pub reality_checks: Vec<RealityCheckItem>,
    /// Genuine strengths of the external proposal, stated before any criticism.
    pub mcp_steelman_strengths: Vec<String>,
    /// External ideas adopted into the synthesis.
    pub adopted_from_mcp: Vec<AdoptedIdea>,
    /// External ideas rejected with code evidence.
    pub rejected_from_mcp: Vec<RejectedIdea>,
    /// The unified design combining both proposals.
    pub synthesized_proposal: ProposalBody,
    /// The executable ticket graph proposed alongside the synthesis.
    pub execution_plan: TicketDAGDraft,
    /// Questions the Commander must answer before approval.
    pub open_questions: Vec<OpenQuestion>,
    /// Optional `/grill-with-docs` domain doc updates (`GLOSSARY.md` + `docs/adr/`).
    #[serde(default)]
    pub domain_doc_draft: Option<DomainDocDraft>,
}

/// Request from `panel-web` / `panel-hub` to run a fresh read-only `pi` session over
/// `.scratch/<brief_id>/`, `GLOSSARY.md`, and `docs/adr/` to summarize or answer a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SpecQueryRequest {
    /// The requirement whose local spec/docs are being queried.
    pub brief_id: String,
    /// Optional 1-based Stage 2 round for UI correlation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_round: Option<u32>,
    /// Commander's question or prompt.
    pub question: String,
}

/// Sanitized answer returned by a read-only `SpecQuery` `pi` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SpecQueryResult {
    /// Stable query identifier.
    pub query_id: String,
    /// The requirement queried.
    pub brief_id: String,
    /// The question that was asked.
    pub question: String,
    /// Sanitized markdown answer/summary from `pi`; empty when `error` is `Some(...)`.
    pub answer: String,
    /// `<REPO_ROOT>/...` files cited in the answer.
    #[serde(default)]
    pub cited_files: Vec<String>,
    /// Completion timestamp in Unix milliseconds.
    pub answered_at_ms: i64,
    /// Structured error diagnostic when the read-only `SpecQuery` session failed.
    #[serde(default)]
    pub error: Option<String>,
}

/// The executable ticket graph produced in Stage 2 and frozen at `SpecFrozen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TicketDAGDraft {
    /// The requirement this graph implements.
    pub brief_id: String,
    /// The draft tickets.
    pub tickets: Vec<TicketDraftItem>,
}

/// One draft ticket in the Stage 2 ticket graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TicketDraftItem {
    /// Ticket identifier, unique within the draft.
    pub ticket_id: String,
    /// Short human-facing title.
    pub title: String,
    /// What the ticket must accomplish.
    pub objective: String,
    /// Ticket identifiers this ticket waits on.
    pub depends_on: Vec<String>,
    /// Glob patterns this ticket exclusively owns.
    pub owned_paths: Vec<String>,
    /// Paths the ticket may read but not write.
    pub shared_readonly_paths: Vec<String>,
    /// Commands that must pass before the ticket may reach `Succeeded`.
    pub verify_cmds: Vec<String>,
    /// Observable criteria the ticket must satisfy.
    pub acceptance_criteria: Vec<String>,
}

/// Speaker role in a Stage 2 persistent `/grill-with-docs` conversation (`ADR-0020`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage2ChatRole {
    /// Assistant reply emitted by the persistent `Stage2GrillSession`.
    Assistant,
    /// Natural-language reply or revision feedback from the Commander.
    Commander,
    /// Control-plane notice (e.g. cold recovery or wrap-up instruction).
    System,
}

/// One chronological turn in a Stage 2 persistent `/grill-with-docs` conversation (`ADR-0020`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2ChatTurn {
    /// 1-based chronological turn index within the `(brief_id, proposal_round)` session.
    pub turn_index: u32,
    /// Speaker role for this turn.
    pub role: Stage2ChatRole,
    /// Markdown text content of the turn.
    pub content: String,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
    /// `<REPO_ROOT>`-relative paths rolled back by the Worker after this turn, if any.
    #[serde(default)]
    pub rolled_back_paths: Vec<String>,
}

/// Summary of one `.scratch/<brief_id>/issues/<NN>-<slug>.md` ticket materialized in Stage 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2TicketSummary {
    /// Ticket number (e.g. `"01"`).
    pub number: String,
    /// Ticket slug derived from the filename (e.g. `"protocol-contracts"`).
    pub slug: String,
    /// Ticket title parsed from `# NN: <title>`.
    pub title: String,
    /// Ticket status parsed from `**Status:** <status>`.
    pub status: String,
    /// Upstream ticket numbers parsed from `**Blocked by:**`.
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// `<REPO_ROOT>`-relative file path (e.g. `.scratch/<brief_id>/issues/01-foo.md`).
    pub path: String,
    /// Full Markdown contents of the ticket file.
    pub markdown: String,
}

/// Read-only Stage 2 wrap-up snapshot presented at `WaitDecision` (`ADR-0020`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2SpecSnapshot {
    /// Owning requirement identifier.
    pub brief_id: String,
    /// 1-based Stage 2 round this snapshot belongs to.
    pub proposal_round: u32,
    /// `panel/<brief_id>/integration` branch name.
    pub integration_branch: String,
    /// Current `HEAD` commit SHA on `integration_branch`.
    pub head_commit_sha: String,
    /// `<REPO_ROOT>`-relative path to the spec file (`.scratch/<brief_id>/spec.md`).
    pub spec_path: String,
    /// Full Markdown contents of `spec.md`.
    pub spec_markdown: String,
    /// Parsed summaries of `.scratch/<brief_id>/issues/*.md`.
    pub tickets: Vec<Stage2TicketSummary>,
    /// Commit SHA of finalized `GLOSSARY.md` / `docs/adr/` changes, if any were committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_doc_commit_sha: Option<String>,
    /// Unified diff of committed domain documentation changes, if any.
    #[serde(default)]
    pub domain_doc_diff: String,
}

// ---------------------------------------------------------------------------
// Stage 3 (`Implement`)
// ---------------------------------------------------------------------------

/// Lifecycle state of a session-mode `/pi-matt-implement-flow` Stage 3 run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImplementFlowRunState {
    /// Orchestrator is actively running waves and subagents.
    Running,
    /// Orchestrator paused for Commander input or hit a blocker in `notes.md`.
    Paused,
    /// Ledger reached `state: complete` (`final: ready`).
    Complete,
    /// Run failed or was aborted.
    Failed,
}

/// One ticket row parsed from `.pi/matt-implement/<brief_id>/ledger.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImplementFlowTicketRow {
    /// Ticket identifier (e.g. `"01"` or `"T1"`).
    pub ticket_id: String,
    /// Human-facing title or slug.
    #[serde(default)]
    pub title: String,
    /// Current status string from the ledger.
    pub status: String,
    /// Wave number, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wave: Option<u32>,
    /// Latest reviewer verdict, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_verdict: Option<String>,
    /// Brief note or blocker for this ticket, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Coarse phase of Stage 3 global acceptance self-repair (`ADR-0022`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceGatePhase {
    /// Running global acceptance checks (`Stage 4 Target Preflight` and `global_acceptance_cmds`).
    Checking,
    /// Global acceptance failed; automatically repairing via `ImplementFlowSession`.
    Repairing,
}

/// Coarse Stage 3 global acceptance self-repair progress projected to `panel-web`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptanceGateStatus {
    /// Current coarse phase (`checking` or `repairing`).
    pub phase: AcceptanceGatePhase,
    /// 1-based repair attempt index (0 while initial `checking`).
    pub repair_attempt: u32,
    /// Configured maximum repair attempts.
    pub max_repair_attempts: u32,
}

/// Lightweight read-only projection of `.pi/matt-implement/<brief_id>/ledger.md` and `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImplementFlowLedgerSnapshot {
    /// The requirement this run belongs to.
    pub brief_id: String,
    /// Overall run state (`running`, `paused`, `complete`, `failed`).
    pub state: ImplementFlowRunState,
    /// Integration branch being built (`panel/<brief_id>/integration`).
    pub integration_branch: String,
    /// Final-reviewer status from the ledger (e.g. `"pending"`, `"ready"`, `"issues_found"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_review_status: Option<String>,
    /// Parsed ticket rows in ledger order.
    #[serde(default)]
    pub tickets: Vec<ImplementFlowTicketRow>,
    /// Human-readable summary of currently active or blocked work.
    #[serde(default)]
    pub active_summary: String,
    /// Sanitized excerpt from `.pi/matt-implement/<brief_id>/notes.md`.
    #[serde(default)]
    pub notes_excerpt: String,
    /// Verbatim Markdown excerpt (head-capped at 16 KB) from `.scratch/<brief_id>/acceptance-guide.md`.
    #[serde(default)]
    pub acceptance_guide_excerpt: String,
    /// Coarse Stage 3 global acceptance self-repair status, when the gate is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_gate: Option<AcceptanceGateStatus>,
    /// Snapshot timestamp in Unix milliseconds.
    pub updated_at_ms: i64,
}

/// A frozen Stage 3 work item, instantiated from [`TicketDraftItem`] at `SpecFrozen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TicketSpec {
    /// The requirement this ticket implements.
    pub brief_id: String,
    /// Ticket identifier inherited from the draft.
    pub ticket_id: String,
    /// Short human-facing title.
    pub title: String,
    /// What the ticket must accomplish.
    pub objective: String,
    /// Ticket identifiers this ticket waits on.
    pub depends_on: Vec<String>,
    /// Glob patterns this ticket exclusively owns.
    pub owned_paths: Vec<String>,
    /// Paths the ticket may read but not write.
    pub shared_readonly_paths: Vec<String>,
    /// Commands Phase A and Phase B must run.
    pub verify_cmds: Vec<String>,
    /// Observable criteria the ticket must satisfy.
    pub acceptance_criteria: Vec<String>,
    /// `panel/<brief_id>/integration`, the branch this ticket merges into.
    pub integration_branch: String,
    /// Phase A/Phase B self-repair budget before the ticket escalates.
    pub max_verify_retries: u32,
}

/// Which verification pass produced a [`VerifyReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerifyPhase {
    /// Phase A: the ticket's own worktree.
    PhaseA,
    /// Phase B: the integration branch under `IntegrationMergeLock`.
    PhaseB,
    /// The Stage 4 `global_acceptance_cmds` run.
    GlobalAcceptance,
}

/// The outcome of one verification command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VerifyCmdResult {
    /// The command that ran.
    pub command: String,
    /// Its process exit code.
    pub exit_code: i32,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Sanitized tail of the command's output.
    pub log_tail: String,
}

/// The verification evidence for one ticket phase or for the Stage 4 acceptance run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VerifyReport {
    /// The ticket verified; absent for the Stage 4 global acceptance run.
    pub ticket_id: Option<String>,
    /// Which pass produced this report.
    pub phase: VerifyPhase,
    /// Per-command results, in the order the commands ran.
    pub results: Vec<VerifyCmdResult>,
    /// Whether every command exited `0`.
    pub passed: bool,
    /// Timestamp of the run in Unix milliseconds.
    pub ran_at_ms: i64,
}

/// Sanitized statistics for one changed file, taken from `git diff --stat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileDiffSummary {
    /// `<REPO_ROOT>/…` path of the changed file.
    pub path: String,
    /// Added line count.
    pub additions: u32,
    /// Deleted line count.
    pub deletions: u32,
}

/// How a public contract item changed between the target branch and the integration branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContractChange {
    /// The item is new.
    Added,
    /// The item is gone.
    Removed,
    /// The item exists on both sides with a different signature.
    SignatureChanged,
}

/// A signature-level change to one public contract item.
///
/// Signatures are bodiless, so Stage 4 can be rendered on the public console without leaking
/// private implementation code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContractDiffSummary {
    /// `<REPO_ROOT>/…` path of the declaring file.
    pub path: String,
    /// Fully qualified item path, e.g. `panel_protocol::state::TicketStatus`.
    pub item_path: String,
    /// What kind of change happened.
    pub change: ContractChange,
    /// The signature before the change, when it existed.
    pub before_signature: Option<String>,
    /// The signature after the change, when it exists.
    pub after_signature: Option<String>,
}

// ---------------------------------------------------------------------------
// Stage 4 (`Accept`)
// ---------------------------------------------------------------------------

/// The sanitized Stage 4 sign-off package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptanceBundle {
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement being accepted.
    pub brief_id: String,
    /// The commit the integration branch reached.
    pub head_commit_sha: String,
    /// `panel/<brief_id>/integration`.
    pub integration_branch: String,
    /// Per-file diff statistics against the target branch.
    pub file_diffs: Vec<FileDiffSummary>,
    /// Public contract signature diffs.
    pub contract_diffs: Vec<ContractDiffSummary>,
    /// The Phase A/Phase B evidence for every ticket in the brief.
    pub ticket_reports: Vec<VerifyReport>,
    /// The Stage 4 `global_acceptance_cmds` evidence.
    pub global_verify_report: VerifyReport,
    /// The previously offered integration head this bundle supersedes, when the branch moved
    /// after a sign-off was already offered (ticket 02 re-sign-off). `None` on a first offer.
    #[serde(default)]
    pub previous_head_commit_sha: Option<String>,
    /// Files changed between [`Self::previous_head_commit_sha`] and
    /// [`Self::head_commit_sha`], empty when this is a first offer.
    #[serde(default)]
    pub head_change_files: Vec<FileDiffSummary>,
    /// Generation timestamp in Unix milliseconds.
    pub generated_at_ms: i64,
}

// ---------------------------------------------------------------------------
// Attention Inbox
// ---------------------------------------------------------------------------

/// What kind of human decision an [`AttentionCard`] requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    /// Answer Stage 2 `/grill-with-docs` questions before blind MCP / comparison.
    Stage2Grill,
    /// Approve, reject, or refine the Stage 2 spec and ticket DAG.
    Stage2SpecGate,
    /// Resolve unrelated dirty files in `repo_root` before Stage 3 branch/worktree setup.
    PreFlightDirtyTree,
    /// Answer a Stage 3 blocked question or pause.
    Stage3BlockedQuestion,
    /// Sign off the Stage 4 [`AcceptanceBundle`].
    Stage4SignOff,
    /// Recover from a degraded external `solution-mcp`.
    DegradedRecovery,
    /// An unmanaged agent asked a blocking structured question (`ask_human_decision`).
    UnmanagedHumanQuestion,
    /// An unmanaged agent emitted a non-blocking notification (`notify_human`).
    UnmanagedNotification,
    /// An unmanaged agent finished a long turn and entered interactive `Idle`.
    UnmanagedInteractiveIdle,
    /// An unmanaged agent has a single tool running past `long_tool_threshold_secs`.
    UnmanagedLongTool,
    /// An unmanaged agent process vanished without graceful shutdown.
    UnmanagedUnexpectedStop,
    /// A `panel-worker` with live sessions stopped polling `panel-hub`.
    WorkerOffline,
    /// Worktree or managed branch cleanup failed after archive, cancel, finalize, or reconcile GC.
    WorktreeCleanupFailed,
}

/// The urgency tier of an [`AttentionCard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttentionTier {
    /// Binary or enum confirmation; eligible for Quick Batch.
    #[serde(rename = "tier_1")]
    TierOne,
    /// High-risk operation requiring individual review.
    #[serde(rename = "tier_2")]
    TierTwo,
}

/// The lifecycle state of an [`AttentionCard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttentionStatus {
    /// Waiting for the Commander.
    Open,
    /// Decided by the Commander.
    Resolved,
    /// Obsoleted by a new Stage 2 round.
    Superseded,
}

/// The ranking inputs behind an [`AttentionCard`]'s `priority_score`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AttentionPriorityFactors {
    /// Total transitively downstream tickets this decision unblocks.
    pub downstream_blocked_count: u32,
    /// Weight of the workflow stage the decision unblocks.
    pub stage_weight: f32,
    /// Weight of how fast this decision is to make.
    pub quick_win_speed: f32,
    /// Weight of the user's business priority.
    pub business_priority: f32,
    /// How long the card has been open, in milliseconds.
    pub wait_age_ms: u64,
}

/// One answer the Commander may choose on an [`AttentionCard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttentionOption {
    /// Stable option identifier echoed back in the resolution.
    pub option_id: String,
    /// Button label.
    pub label: String,
    /// What choosing this option does.
    pub description: String,
}

/// The `PANEL_SESSION_ID` prefix of a brief's Stage 4 conflict-resolution agent session
/// (ticket 03): the Hub keys its `DecisionReply` pass-through and the Worker builds/parses the
/// session id from this one shared prefix.
pub const CONFLICT_RESOLUTION_SESSION_PREFIX: &str = "conflict-resolution-";

/// The waiting agent ask an [`AttentionCard`] answers.
///
/// A Stage 3 agent blocks inside `POST /ipc/v1/human/ask` until the Commander decides, and the
/// Worker's `DecisionInbox` keys those waiters by an ask id that is meaningful only inside that
/// process. Carrying both halves of the identity on the card — and echoing them back on the
/// [`AttentionResolution`] — is what lets a `HubCommand::DecisionReply` be delivered to the ask
/// that is actually waiting, instead of the Worker guessing from a Hub-generated `card_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanAskIdentity {
    /// The managed agent session that asked, as it appears in `PANEL_SESSION_ID`.
    pub session_id: String,
    /// The Worker's local ask id for that session's `/ipc/v1/human/ask`.
    ///
    /// Absent on a gate that blocks a tool call rather than a registered ask (a Tier 2 approval):
    /// such a card names its session, and the Worker delivers the decision to that session's oldest
    /// open ask.
    #[serde(default)]
    pub ask_id: Option<String>,
}

/// The Tier 2 operation an [`AttentionCard`] gates, so an approval can be replayed.
///
/// A Tier 2 gate blocks a `tool_call` rather than a registered ask, and
/// `POST /ipc/v1/tier2/gate-check` answers synchronously: nothing on the Worker side remembers the
/// command by the time the Commander decides. Carrying the operation on the card — and, only when
/// the Commander allowed it, on the [`AttentionResolution`] — is what lets the Worker turn the
/// decision into a one-shot approval for the resuming session instead of grading the identical
/// command a second time and opening a second card
/// (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tier2ApprovalTarget {
    /// The requirement whose ticket asked, so two concurrent briefs declaring the same
    /// `ticket_id` never share a one-shot grant (`docs/adr/0011-…`).
    ///
    /// `#[serde(default, skip_serializing_if = "Option::is_none")]` for the deploy order: a
    /// resolution persisted before this field existed still deserialises, and its grant is then
    /// scoped by `ticket_id` alone, exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// The ticket whose gate asked.
    pub ticket_id: String,
    /// The tool the operation belongs to, e.g. `bash` or `edit`.
    pub tool_name: String,
    /// The command line or path the tool wants to act on, as the gate check reported it.
    pub target: String,
}

/// A structured human decision request shown in the Attention Inbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AttentionCard {
    /// Card identifier.
    pub card_id: String,
    /// Owning project identifier.
    pub project_id: String,
    /// The requirement this card belongs to (`None` for brief-less unmanaged cards).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// The Stage 2 round this card belongs to, when stage-scoped.
    pub proposal_round: Option<u32>,
    /// The Stage 3 ticket this card belongs to, when ticket-scoped.
    pub ticket_id: Option<String>,
    /// Unmanaged (or session-scoped) session identifier when no `RequirementBrief` owns this card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Runtime of the originating unmanaged session (`pi`, `opencode`, `antigravity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Sanitized working directory (`<REPO_ROOT>/...`, `<HOME>/...`, or `<EXTERNAL>/...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// Sanitized human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// The waiting agent ask this card answers, when an agent is blocked on it.
    ///
    /// `None` for a card no session is waiting on (a Stage 2 gate, a Stage 4 sign-off), and for
    /// cards stored before this field existed.
    #[serde(default)]
    pub answer_to: Option<HumanAskIdentity>,
    /// The Tier 2 operation this card gates, when it gates one ([`AttentionKind::Tier2ApprovalGate`]).
    ///
    /// `None` for every other kind, and for cards stored before this field existed.
    #[serde(default)]
    pub tier2_approval: Option<Tier2ApprovalTarget>,
    /// The integration head a Stage 4 conflict card was opened for before any `AcceptanceBundle`
    /// existed (a preflight conflict): the Hub tags this head on `Accept & Tag` and derives the
    /// integration branch from the brief id for the conflict-resolution paths.
    ///
    /// `None` for every other card, and for cards stored before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_head_commit_sha: Option<String>,
    /// What kind of decision is requested.
    pub kind: AttentionKind,
    /// The card's urgency tier.
    pub tier: AttentionTier,
    /// The card's lifecycle state.
    pub status: AttentionStatus,
    /// Short human-facing title.
    pub title: String,
    /// The decision question.
    pub question: String,
    /// The answers offered.
    pub options: Vec<AttentionOption>,
    /// The ranking inputs behind `priority_score`.
    pub priority: AttentionPriorityFactors,
    /// The computed ROI score used to sort the inbox.
    pub priority_score: f64,
    /// Shared group id for Quick Batch resolution, when the card is homogeneous.
    pub batch_group_id: Option<String>,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
    /// Resolution timestamp in Unix milliseconds.
    pub resolved_at_ms: Option<i64>,
}

/// One answer to an [`OpenQuestion`] recorded by an [`AttentionResolution`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QuestionAnswer {
    /// The question answered.
    pub question_id: String,
    /// The Commander's answer.
    pub answer: String,
}

/// How an [`AttentionCard`] left the inbox; the kind of an [`AttentionResolution`].
///
/// Distinct from [`AttentionStatus`]: the status is the card's own lifecycle field, while this
/// records what the resolution did to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttentionResolutionKind {
    /// The Commander decided.
    Resolved,
    /// A new Stage 2 round obsoleted the card.
    Superseded,
}

/// The Commander's decision on an [`AttentionCard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttentionResolution {
    /// The card being resolved.
    pub card_id: String,
    /// The waiting agent ask the card carried, echoed back so the Worker can deliver the answer to
    /// exactly that ask ([`AttentionCard::answer_to`]).
    #[serde(default)]
    pub answer_to: Option<HumanAskIdentity>,
    /// The Tier 2 operation the Commander **allowed**, when this resolution approves one.
    ///
    /// `Some` only on an approval of a [`AttentionKind::Tier2ApprovalGate`] card: the operation is
    /// replayed verbatim from the card's [`AttentionCard::tier2_approval`], and the Worker turns it
    /// into a one-shot approval for that ticket
    /// (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). `None` on a refusal, on a
    /// superseded card, and on every other card — a refusal grants nothing, so the command gates
    /// again.
    #[serde(default)]
    pub tier2_approval: Option<Tier2ApprovalTarget>,
    /// How the card left the inbox.
    pub resolution_kind: AttentionResolutionKind,
    /// The option the Commander chose, when the card offered options.
    pub chosen_option_id: Option<String>,
    /// Answers to the card's mandatory open questions.
    pub open_question_answers: Vec<QuestionAnswer>,
    /// Free-form note from the Commander.
    pub note: String,
    /// Who resolved the card.
    pub resolved_by: String,
    /// Resolution timestamp in Unix milliseconds.
    pub resolved_at_ms: i64,
}

#[cfg(test)]
mod tests {
    use crate::domain::*;
    use serde::de::DeserializeOwned;
    use serde::Serialize;
    use std::fmt::Debug;

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let json = serde_json::to_string(value).expect("serialize to JSON");
        let back: T = serde_json::from_str(&json).expect("deserialize from JSON");
        assert_eq!(&back, value, "round-trip must preserve equality");
        serde_json::to_value(value).expect("serialize to JSON value")
    }

    fn sample_proposal_body() -> ProposalBody {
        ProposalBody {
            understanding: "Stage 2 must produce a validated ticket DAG.".to_string(),
            architecture_changes: vec!["split state guards out of the domain payloads".to_string()],
            interface_and_data_flow: "hub -> worker -> local_ipc".to_string(),
            ux_or_interaction_design: "Spec Studio shows steelman strengths first".to_string(),
            assumptions: vec![
                ProposalAssumption {
                    statement: "GLOSSARY.md is the canonical vocabulary".to_string(),
                    provenance: AssumptionProvenance::VerifiedInRepo,
                },
                ProposalAssumption {
                    statement: "sqlx is already a workspace dependency".to_string(),
                    provenance: AssumptionProvenance::Inferred,
                },
            ],
            risks_and_mitigations: vec![RiskMitigation {
                risk: "contract drift between Rust and TypeScript".to_string(),
                mitigation: "export JSON Schema from the same derives".to_string(),
            }],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Medium,
                modules_touched: vec!["crates/panel-protocol".to_string()],
                estimated_ticket_count: 3,
            },
        }
    }

    fn sample_open_questions() -> Vec<OpenQuestion> {
        vec![OpenQuestion {
            question_id: "q1".to_string(),
            question: "Should fast_track be allowed for protocol changes?".to_string(),
            options: vec!["yes".to_string(), "no".to_string()],
            mandatory: true,
            answer: Some("no".to_string()),
            recommended: Some("no".to_string()),
            allow_custom_answer: true,
        }]
    }

    fn sample_execution_plan() -> TicketDAGDraft {
        TicketDAGDraft {
            brief_id: "brief-42".to_string(),
            tickets: vec![
                TicketDraftItem {
                    ticket_id: "T1".to_string(),
                    title: "state guards".to_string(),
                    objective: "own the transition matrix".to_string(),
                    depends_on: vec![],
                    owned_paths: vec!["crates/panel-protocol/src/state.rs".to_string()],
                    shared_readonly_paths: vec!["GLOSSARY.md".to_string()],
                    verify_cmds: vec!["cargo test -p panel-protocol state::".to_string()],
                    acceptance_criteria: vec!["illegal shortcuts are rejected".to_string()],
                },
                TicketDraftItem {
                    ticket_id: "T2".to_string(),
                    title: "domain payloads".to_string(),
                    objective: "own the stage 1-4 payloads".to_string(),
                    depends_on: vec!["T1".to_string()],
                    owned_paths: vec!["crates/panel-protocol/src/domain.rs".to_string()],
                    shared_readonly_paths: vec![],
                    verify_cmds: vec!["cargo test -p panel-protocol domain::".to_string()],
                    acceptance_criteria: vec!["every payload round-trips".to_string()],
                },
            ],
        }
    }

    fn sample_comparison_report(fast_track: bool) -> ComparisonReport {
        ComparisonReport {
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 2,
            parent_round: Some(1),
            head_commit_sha: "c41031e".to_string(),
            fast_track,
            degraded_single_proposal: false,
            worker_proposal: sample_proposal_body(),
            mcp_proposal: if fast_track {
                None
            } else {
                Some(sample_proposal_body())
            },
            reality_checks: vec![
                RealityCheckItem {
                    assumption: "sqlx is already a workspace dependency".to_string(),
                    verdict: RealityVerdict::Conflict,
                    code_reference: "<REPO_ROOT>/crates/panel-protocol/Cargo.toml:8".to_string(),
                    note: "no database dependency is permitted in this crate".to_string(),
                },
                RealityCheckItem {
                    assumption: "GLOSSARY.md is the canonical vocabulary".to_string(),
                    verdict: RealityVerdict::Verified,
                    code_reference: "<REPO_ROOT>/GLOSSARY.md:1".to_string(),
                    note: String::new(),
                },
            ],
            mcp_steelman_strengths: if fast_track {
                vec![]
            } else {
                vec!["explicit schema versioning on every artifact".to_string()]
            },
            adopted_from_mcp: vec![AdoptedIdea {
                idea: "schema_version on Stage 2 artifacts".to_string(),
                rationale: "lets the hub reject stale rounds".to_string(),
            }],
            rejected_from_mcp: vec![RejectedIdea {
                idea: "add sqlx for round persistence".to_string(),
                code_reference: "<REPO_ROOT>/crates/panel-protocol/Cargo.toml:8".to_string(),
                reason: "panel-protocol is zero-I/O".to_string(),
            }],
            synthesized_proposal: sample_proposal_body(),
            execution_plan: sample_execution_plan(),
            open_questions: sample_open_questions(),
            domain_doc_draft: None,
        }
    }

    fn sample_verify_report(phase: VerifyPhase, ticket_id: Option<&str>) -> VerifyReport {
        VerifyReport {
            ticket_id: ticket_id.map(str::to_string),
            phase,
            results: vec![
                VerifyCmdResult {
                    command: "cargo test -p panel-protocol".to_string(),
                    exit_code: 0,
                    duration_ms: 1_240,
                    log_tail: "test result: ok".to_string(),
                },
                VerifyCmdResult {
                    command: "cargo clippy -p panel-protocol -- -D warnings".to_string(),
                    exit_code: 1,
                    duration_ms: 880,
                    log_tail: "error: unused import".to_string(),
                },
            ],
            passed: false,
            ran_at_ms: 1_732_000_000_000,
        }
    }

    fn sample_attention_card() -> AttentionCard {
        AttentionCard {
            integration_head_commit_sha: None,
            card_id: "card-9".to_string(),
            answer_to: None,
            tier2_approval: None,
            project_id: "project-7".to_string(),
            brief_id: Some("brief-42".to_string()),
            proposal_round: Some(2),
            ticket_id: None,
            session_id: None,
            agent_kind: None,
            session_cwd: None,
            session_label: None,
            kind: AttentionKind::Stage2SpecGate,
            tier: AttentionTier::TierOne,
            status: AttentionStatus::Open,
            title: "Approve the frozen spec".to_string(),
            question: "Freeze this spec and dispatch Stage 3?".to_string(),
            options: vec![
                AttentionOption {
                    option_id: "approve".to_string(),
                    label: "Approve & Freeze".to_string(),
                    description: "freeze the DAG and dispatch ready tickets".to_string(),
                },
                AttentionOption {
                    option_id: "reject".to_string(),
                    label: "Reject & Re-Explore".to_string(),
                    description: "start round + 1".to_string(),
                },
            ],
            priority: AttentionPriorityFactors {
                downstream_blocked_count: 2,
                stage_weight: 0.9,
                quick_win_speed: 0.5,
                business_priority: 0.75,
                wait_age_ms: 3_600_000,
            },
            priority_score: 12.5,
            batch_group_id: Some("batch-tier1-spec".to_string()),
            created_at_ms: 1_732_000_000_000,
            resolved_at_ms: None,
        }
    }

    #[test]
    fn repo_baseline_facts_round_trip() {
        let facts = RepoBaselineFacts {
            project_id: "project-7".to_string(),
            head_commit_sha: "c41031e".to_string(),
            tech_stack: vec!["rust".to_string(), "typescript".to_string()],
            module_topology: vec![ModuleTopologyEntry {
                path: "<REPO_ROOT>/crates/panel-protocol".to_string(),
                summary: "zero-I/O contract crate".to_string(),
                depends_on: vec![],
            }],
            build_and_test_cmds: vec!["cargo test --workspace".to_string()],
            health_findings: Vec::new(),
            scanned_at_ms: 1_732_000_000_000,
        };

        let json = round_trip(&facts);
        assert_eq!(
            json["module_topology"][0]["path"],
            "<REPO_ROOT>/crates/panel-protocol"
        );
        assert_eq!(json["head_commit_sha"], "c41031e");
    }

    #[test]
    fn requirement_brief_round_trip_carries_fast_track_flag() {
        let brief = RequirementBrief {
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            title: "Panel protocol foundation".to_string(),
            goal: "ship the shared contract crate".to_string(),
            target_modules: vec!["crates/panel-protocol".to_string()],
            constraints: vec!["zero async runtime".to_string()],
            fast_track: true,
            created_at_ms: 1_732_000_000_000,
        };

        let json = round_trip(&brief);
        assert_eq!(json["fast_track"], true);
    }

    #[test]
    fn sanitized_repo_facts_round_trip_uses_snake_case_contract_kinds() {
        let facts = SanitizedRepoFacts {
            brief_id: "brief-42".to_string(),
            head_commit_sha: "c41031e".to_string(),
            public_contracts: vec![
                PublicContractFact {
                    path: "<REPO_ROOT>/crates/panel-protocol/src/state.rs".to_string(),
                    item_kind: ContractItemKind::Enum,
                    signature: "pub enum TicketStatus { .. }".to_string(),
                },
                PublicContractFact {
                    path: "<REPO_ROOT>/crates/panel-protocol/src/domain.rs".to_string(),
                    item_kind: ContractItemKind::Struct,
                    signature: "pub struct TicketSpec { .. }".to_string(),
                },
            ],
            constraints_and_debt: vec!["no tokio, no reqwest, no sqlx".to_string()],
        };

        let json = round_trip(&facts);
        assert_eq!(json["public_contracts"][0]["item_kind"], "enum");
        assert_eq!(json["public_contracts"][1]["item_kind"], "struct");
    }

    #[test]
    fn proposal_body_round_trip_tags_assumption_provenance_in_snake_case() {
        let json = round_trip(&sample_proposal_body());

        assert_eq!(json["assumptions"][0]["provenance"], "verified_in_repo");
        assert_eq!(json["assumptions"][1]["provenance"], "inferred");
        assert_eq!(json["estimated_scope"]["complexity"], "medium");
    }

    #[test]
    fn reality_check_item_round_trip_uses_snake_case_verdicts() {
        for (verdict, wire) in [
            (RealityVerdict::Verified, "verified"),
            (RealityVerdict::Conflict, "conflict"),
            (RealityVerdict::Infeasible, "infeasible"),
            (RealityVerdict::MissingDep, "missing_dep"),
        ] {
            let item = RealityCheckItem {
                assumption: "an external premise".to_string(),
                verdict,
                code_reference: "<REPO_ROOT>/Cargo.toml:1".to_string(),
                note: "checked against the real tree".to_string(),
            };

            let json = round_trip(&item);
            assert_eq!(json["verdict"], wire);
        }
    }

    #[test]
    fn comparison_report_round_trip_in_standard_mode() {
        let report = sample_comparison_report(false);

        let json = round_trip(&report);
        assert_eq!(json["schema_version"], STAGE2_SCHEMA_VERSION);
        assert_eq!(json["fast_track"], false);
        assert_eq!(json["reality_checks"][0]["verdict"], "conflict");
        assert_eq!(json["execution_plan"]["tickets"][1]["depends_on"][0], "T1");
        assert_eq!(
            json["mcp_proposal"]["understanding"],
            report.worker_proposal.understanding
        );
    }

    #[test]
    fn comparison_report_round_trip_in_fast_track_mode_omits_mcp_proposal() {
        let report = sample_comparison_report(true);

        let json = round_trip(&report);
        assert_eq!(json["fast_track"], true);
        assert!(json["mcp_proposal"].is_null());
        assert_eq!(json["mcp_steelman_strengths"], serde_json::json!([]));
    }

    #[test]
    fn ticket_dag_draft_round_trip_keeps_owned_paths_and_verify_cmds() {
        let plan = sample_execution_plan();

        let json = round_trip(&plan);
        assert_eq!(
            json["tickets"][0]["owned_paths"][0],
            "crates/panel-protocol/src/state.rs"
        );
        assert_eq!(
            json["tickets"][0]["verify_cmds"][0],
            "cargo test -p panel-protocol state::"
        );
        assert_eq!(
            json["tickets"][1]["shared_readonly_paths"],
            serde_json::json!([])
        );
    }

    #[test]
    fn ticket_spec_round_trip_carries_integration_branch_and_retry_budget() {
        let spec = TicketSpec {
            brief_id: "brief-42".to_string(),
            ticket_id: "T1".to_string(),
            title: "state guards".to_string(),
            objective: "own the transition matrix".to_string(),
            depends_on: vec![],
            owned_paths: vec!["crates/panel-protocol/src/state.rs".to_string()],
            shared_readonly_paths: vec!["GLOSSARY.md".to_string()],
            verify_cmds: vec!["cargo test -p panel-protocol state::".to_string()],
            acceptance_criteria: vec!["illegal shortcuts are rejected".to_string()],
            integration_branch: "panel/brief-42/integration".to_string(),
            max_verify_retries: 3,
        };

        let json = round_trip(&spec);
        assert_eq!(json["integration_branch"], "panel/brief-42/integration");
        assert_eq!(json["max_verify_retries"], 3);
    }

    #[test]
    fn verify_report_round_trip_uses_snake_case_phase_tags() {
        for (phase, wire) in [
            (VerifyPhase::PhaseA, "phase_a"),
            (VerifyPhase::PhaseB, "phase_b"),
            (VerifyPhase::GlobalAcceptance, "global_acceptance"),
        ] {
            let report = sample_verify_report(phase, Some("T1"));

            let json = round_trip(&report);
            assert_eq!(json["phase"], wire);
            assert_eq!(json["results"][1]["exit_code"], 1);
        }
    }

    #[test]
    fn acceptance_bundle_round_trip_is_source_free() {
        let bundle = AcceptanceBundle {
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            head_commit_sha: "c41031e".to_string(),
            integration_branch: "panel/brief-42/integration".to_string(),
            file_diffs: vec![FileDiffSummary {
                path: "crates/panel-protocol/src/state.rs".to_string(),
                additions: 210,
                deletions: 4,
            }],
            contract_diffs: vec![ContractDiffSummary {
                path: "crates/panel-protocol/src/state.rs".to_string(),
                item_path: "panel_protocol::state::TicketStatus::can_transition_to".to_string(),
                change: ContractChange::SignatureChanged,
                before_signature: Some(
                    "fn can_transition_to(self, next: TicketStatus)".to_string(),
                ),
                after_signature: Some(
                    "fn can_transition_to(self, next: TicketStatus) -> Result<(), ProtocolError>"
                        .to_string(),
                ),
            }],
            ticket_reports: vec![sample_verify_report(VerifyPhase::PhaseB, Some("T1"))],
            global_verify_report: sample_verify_report(VerifyPhase::GlobalAcceptance, None),
            previous_head_commit_sha: None,
            head_change_files: Vec::new(),
            generated_at_ms: 1_732_000_000_000,
        };

        let json = round_trip(&bundle);
        assert_eq!(json["file_diffs"][0]["additions"], 210);
        assert_eq!(json["contract_diffs"][0]["change"], "signature_changed");
        assert!(json["global_verify_report"]["ticket_id"].is_null());
    }

    #[test]
    fn attention_card_round_trip_uses_snake_case_kind_tier_and_status() {
        let json = round_trip(&sample_attention_card());

        assert_eq!(json["kind"], "stage2_spec_gate");
        assert_eq!(json["tier"], "tier_1");
        assert_eq!(json["status"], "open");
        assert_eq!(json["priority"]["downstream_blocked_count"], 2);
        assert_eq!(json["resolved_at_ms"], serde_json::Value::Null);
    }

    /// The Tier 2 operation a gate card carries survives the wire, and a card stored before the
    /// field existed still deserialises: one missing key must never make a stored inbox unreadable.
    #[test]
    fn a_tier2_gate_card_carries_the_operation_it_gates() {
        let card = AttentionCard {
            integration_head_commit_sha: None,
            card_id: "card-t2".to_string(),
            kind: AttentionKind::Stage3BlockedQuestion,
            tier: AttentionTier::TierTwo,
            answer_to: Some(HumanAskIdentity {
                session_id: "sess-T1".to_string(),
                ask_id: None,
            }),
            tier2_approval: Some(Tier2ApprovalTarget {
                brief_id: Some("brief-42".to_string()),
                ticket_id: "T1".to_string(),
                tool_name: "bash".to_string(),
                target: "git push origin main".to_string(),
            }),
            ..sample_attention_card()
        };

        let json = round_trip(&card);
        assert_eq!(json["tier2_approval"]["ticket_id"], "T1");
        assert_eq!(json["tier2_approval"]["tool_name"], "bash");
        assert_eq!(json["tier2_approval"]["target"], "git push origin main");

        // A card (and a resolution) written before `tier2_approval` existed.
        let mut stored = serde_json::to_value(sample_attention_card()).unwrap();
        stored.as_object_mut().unwrap().remove("tier2_approval");
        let back: AttentionCard = serde_json::from_value(stored).expect("pre-upgrade card reads");
        assert_eq!(back.tier2_approval, None);
    }

    #[test]
    fn attention_kind_and_tier_cover_every_wire_variant() {
        for (kind, tier, wire_kind, wire_tier) in [
            (
                AttentionKind::Stage2Grill,
                AttentionTier::TierOne,
                "stage2_grill",
                "tier_1",
            ),
            (
                AttentionKind::PreFlightDirtyTree,
                AttentionTier::TierOne,
                "pre_flight_dirty_tree",
                "tier_1",
            ),
            (
                AttentionKind::Stage3BlockedQuestion,
                AttentionTier::TierOne,
                "stage3_blocked_question",
                "tier_1",
            ),
            (
                AttentionKind::Stage4SignOff,
                AttentionTier::TierOne,
                "stage4_sign_off",
                "tier_1",
            ),
            (
                AttentionKind::DegradedRecovery,
                AttentionTier::TierTwo,
                "degraded_recovery",
                "tier_2",
            ),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), wire_kind);
            assert_eq!(serde_json::to_value(tier).unwrap(), wire_tier);
        }
    }

    #[test]
    fn attention_resolution_round_trip_uses_snake_case_resolution_kind() {
        let resolution = AttentionResolution {
            card_id: "card-9".to_string(),
            answer_to: None,
            tier2_approval: None,
            resolution_kind: AttentionResolutionKind::Resolved,
            chosen_option_id: Some("approve".to_string()),
            open_question_answers: vec![QuestionAnswer {
                question_id: "q1".to_string(),
                answer: "no".to_string(),
            }],
            note: "approved in Quick Batch".to_string(),
            resolved_by: "commander".to_string(),
            resolved_at_ms: 1_732_000_100_000,
        };

        let json = round_trip(&resolution);
        assert_eq!(json["resolution_kind"], "resolved");
        assert_eq!(json["open_question_answers"][0]["question_id"], "q1");

        let superseded = AttentionResolution {
            resolution_kind: AttentionResolutionKind::Superseded,
            ..resolution
        };
        assert_eq!(round_trip(&superseded)["resolution_kind"], "superseded");
    }

    #[test]
    fn json_schema_derives_agree_with_serde_wire_names() {
        let card = serde_json::to_string(&schemars::schema_for!(AttentionCard)).unwrap();
        for wire in [
            "stage2_spec_gate",
            "stage4_sign_off",
            "tier_1",
            "tier_2",
            "superseded",
        ] {
            assert!(
                card.contains(wire),
                "AttentionCard schema is missing {wire}"
            );
        }

        let report = serde_json::to_string(&schemars::schema_for!(ComparisonReport)).unwrap();
        for wire in [
            "reality_checks",
            "mcp_steelman_strengths",
            "execution_plan",
            "missing_dep",
        ] {
            assert!(
                report.contains(wire),
                "ComparisonReport schema is missing {wire}"
            );
        }

        let bundle = serde_json::to_string(&schemars::schema_for!(AcceptanceBundle)).unwrap();
        for wire in [
            "file_diffs",
            "contract_diffs",
            "signature_changed",
            "global_verify_report",
        ] {
            assert!(
                bundle.contains(wire),
                "AcceptanceBundle schema is missing {wire}"
            );
        }
    }

    #[test]
    fn open_question_deserializes_legacy_json_without_recommended_or_custom_flag() {
        let legacy = serde_json::json!({
            "question_id": "q-legacy",
            "question": "Pick one",
            "options": ["a", "b"],
            "mandatory": true,
            "answer": null
        });
        let q: OpenQuestion = serde_json::from_value(legacy).expect("legacy OpenQuestion");
        assert_eq!(q.recommended, None);
        assert!(!q.allow_custom_answer);
    }

    #[test]
    fn domain_doc_draft_spec_query_and_ledger_snapshot_round_trip() {
        let draft = DomainDocDraft {
            glossary_updates: vec![GlossaryEntryDraft {
                term: "ImplementFlow".to_string(),
                definition: "Session-mode Stage 3 runner".to_string(),
                section: Some("Stage 3".to_string()),
            }],
            adr_drafts: vec![AdrDraft {
                filename: "0016-example.md".to_string(),
                title: "ADR 0016".to_string(),
                status: "accepted".to_string(),
                context: "Context".to_string(),
                decision: "Decision".to_string(),
                consequences: vec!["Consequence".to_string()],
            }],
        };
        let draft_json = round_trip(&draft);
        assert_eq!(draft_json["glossary_updates"][0]["term"], "ImplementFlow");

        let req = SpecQueryRequest {
            brief_id: "brief-42".to_string(),
            proposal_round: Some(1),
            question: "Summarize the plan".to_string(),
        };
        round_trip(&req);

        let res = SpecQueryResult {
            query_id: "q-1".to_string(),
            brief_id: "brief-42".to_string(),
            question: "Summarize the plan".to_string(),
            answer: "Plan summary".to_string(),
            cited_files: vec!["<REPO_ROOT>/GLOSSARY.md".to_string()],
            answered_at_ms: 1_732_000_000_000,
            error: None,
        };
        round_trip(&res);

        let err_res = SpecQueryResult {
            query_id: "q-2".to_string(),
            brief_id: "brief-42".to_string(),
            question: "Summarize the plan".to_string(),
            answer: String::new(),
            cited_files: vec![],
            answered_at_ms: 1_732_000_000_001,
            error: Some("pi exited with status 1".to_string()),
        };
        let err_json = round_trip(&err_res);
        assert_eq!(err_json["error"], "pi exited with status 1");
        assert_eq!(err_json["answer"], "");

        let snapshot = ImplementFlowLedgerSnapshot {
            brief_id: "brief-42".to_string(),
            state: ImplementFlowRunState::Paused,
            integration_branch: "panel/brief-42/integration".to_string(),
            final_review_status: Some("pending".to_string()),
            tickets: vec![ImplementFlowTicketRow {
                ticket_id: "01".to_string(),
                title: "Contracts".to_string(),
                status: "done".to_string(),
                wave: Some(1),
                reviewer_verdict: Some("approved".to_string()),
                note: None,
            }],
            active_summary: "Waiting on decision".to_string(),
            notes_excerpt: "Need clarification".to_string(),
            acceptance_guide_excerpt: "## 模块：验收指南\n- [ ] 执行验证\n```sh\ncargo test\n```\n"
                .to_string(),
            acceptance_gate: None,
            updated_at_ms: 1_732_000_000_000,
        };
        let snap_json = round_trip(&snapshot);
        assert_eq!(snap_json["state"], "paused");
        assert_eq!(
            snap_json["acceptance_guide_excerpt"],
            "## 模块：验收指南\n- [ ] 执行验证\n```sh\ncargo test\n```\n"
        );
        assert!(snap_json.get("acceptance_gate").is_none());

        let legacy_snap_json = serde_json::json!({
            "brief_id": "brief-42",
            "state": "paused",
            "integration_branch": "panel/brief-42/integration",
            "tickets": [],
            "active_summary": "",
            "notes_excerpt": "",
            "updated_at_ms": 1_732_000_000_000_i64
        });
        let parsed_legacy_snap: ImplementFlowLedgerSnapshot =
            serde_json::from_value(legacy_snap_json).expect("legacy snapshot");
        assert_eq!(parsed_legacy_snap.acceptance_gate, None);
        assert_eq!(parsed_legacy_snap.acceptance_guide_excerpt, "");

        let gate_status = AcceptanceGateStatus {
            phase: AcceptanceGatePhase::Repairing,
            repair_attempt: 1,
            max_repair_attempts: 2,
        };
        let gate_json = round_trip(&gate_status);
        assert_eq!(gate_json["phase"], "repairing");
        assert_eq!(gate_json["repair_attempt"], 1);
        assert_eq!(gate_json["max_repair_attempts"], 2);

        let checking_phase = round_trip(&AcceptanceGatePhase::Checking);
        assert_eq!(checking_phase, serde_json::json!("checking"));
    }

    #[test]
    fn project_health_finding_and_legacy_baseline_round_trip() {
        let finding = ProjectHealthFinding {
            code: ProjectHealthCode::AgentsDocBloat,
            severity: HealthSeverity::Warning,
            summary: "AGENTS.md exceeds 200 lines".to_string(),
            detail: Some("Split module details into docs/".to_string()),
            path: Some("<REPO_ROOT>/AGENTS.md".to_string()),
        };
        let finding_json = round_trip(&finding);
        assert_eq!(finding_json["code"], "agents_doc_bloat");
        assert_eq!(finding_json["severity"], "warning");

        let legacy_facts_json = serde_json::json!({
            "project_id": "project-7",
            "head_commit_sha": "c41031e",
            "tech_stack": ["rust"],
            "module_topology": [],
            "build_and_test_cmds": ["cargo test"],
            "scanned_at_ms": 1_732_000_000_000_i64
        });
        let parsed_legacy: RepoBaselineFacts =
            serde_json::from_value(legacy_facts_json).expect("legacy RepoBaselineFacts");
        assert!(parsed_legacy.health_findings.is_empty());
    }

    #[test]
    fn stage2_chat_turn_ticket_summary_and_spec_snapshot_round_trip() {
        let turn = Stage2ChatTurn {
            turn_index: 1,
            role: Stage2ChatRole::Assistant,
            content: "请问需要支持并发吗？".to_string(),
            created_at_ms: 1_732_000_000_000,
            rolled_back_paths: vec!["src/lib.rs".to_string()],
        };
        let turn_json = round_trip(&turn);
        assert_eq!(turn_json["role"], "assistant");
        assert_eq!(turn_json["rolled_back_paths"][0], "src/lib.rs");

        let ticket = Stage2TicketSummary {
            number: "01".to_string(),
            slug: "protocol-contracts".to_string(),
            title: "Protocol contracts".to_string(),
            status: "ready-for-agent".to_string(),
            blocked_by: vec![],
            path: ".scratch/brief_1/issues/01-protocol-contracts.md".to_string(),
            markdown: "# 01: Protocol contracts\n".to_string(),
        };
        let ticket_json = round_trip(&ticket);
        assert_eq!(ticket_json["number"], "01");

        let spec_snapshot = Stage2SpecSnapshot {
            brief_id: "brief_1".to_string(),
            proposal_round: 1,
            integration_branch: "panel/brief_1/integration".to_string(),
            head_commit_sha: "abc1234".to_string(),
            spec_path: ".scratch/brief_1/spec.md".to_string(),
            spec_markdown: "# Spec\n".to_string(),
            tickets: vec![ticket],
            domain_doc_commit_sha: Some("def5678".to_string()),
            domain_doc_diff: "diff --git a/GLOSSARY.md b/GLOSSARY.md".to_string(),
        };
        let snap_json = round_trip(&spec_snapshot);
        assert_eq!(snap_json["brief_id"], "brief_1");
        assert_eq!(snap_json["domain_doc_commit_sha"], "def5678");
    }
}
