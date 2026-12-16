//! `panel-worker` loopback IPC contracts: the request/response shapes `pi-panel-bridge` (L1)
//! posts to `127.0.0.1` and the structured `422` body that drives in-turn self-repair.
//!
//! The Worker's `local_ipc` server owns validation and sanitization; this module owns only the
//! shapes. `pi-panel-bridge` runs inside the agent's turn, so a rejected submission must come
//! back as machine-actionable data — [`ViolationEntry::field_path`], [`ViolationEntry::code`],
//! and [`ViolationEntry::remediation_hint`] — that the extension can format into "fix this field
//! and retry" without a human in the loop. See `GLOSSARY.md` §5 (`InTurnValidation`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::dag::DagValidationError;
use crate::domain::{
    AgentRuntimeKind, AttentionResolution, ComparisonReport, ProposalBody, SanitizedRepoFacts,
};
use crate::state::AgentRunState;
use crate::validation::ReportValidationError;

/// The request header carrying the `0600` `~/.panel/ipc.token`, so a browser CSRF request or
/// another local user cannot drive the Worker's IPC port. `panel-worker` compares it verbatim.
pub const IPC_TOKEN_HEADER: &str = "x-panel-ipc-token";

// ---------------------------------------------------------------------------
// Endpoints
// ---------------------------------------------------------------------------

/// The Worker's loopback IPC endpoint list, and the status codes each answer may carry.
///
/// Every path is versioned under `/ipc/v1/`, so the L1 extension and the Worker can be released
/// independently while a breaking change waits for `/ipc/v2/`.
pub struct LocalIpcProtocol;

impl LocalIpcProtocol {
    /// `POST`: a Stage 2.1 exploration submission.
    pub const STAGE2_SUBMIT_EXPLORE: &'static str = "/ipc/v1/stage2/submit-explore";
    /// `POST`: a Stage 2.3 comparison submission.
    pub const STAGE2_SUBMIT_COMPARE: &'static str = "/ipc/v1/stage2/submit-compare";
    /// `POST`: a synchronous Tier 2 gate check from the `tool_call` hook.
    pub const TIER2_GATE_CHECK: &'static str = "/ipc/v1/tier2/gate-check";
    /// `POST`: a structured question the agent needs the Commander to answer.
    pub const HUMAN_ASK: &'static str = "/ipc/v1/human/ask";
    /// `POST`: an unmanaged terminal session heartbeat.
    pub const UNMANAGED_HEARTBEAT: &'static str = "/ipc/v1/unmanaged/heartbeat";
    /// `POST`: a non-blocking notification from an unmanaged agent session.
    pub const UNMANAGED_NOTIFY: &'static str = "/ipc/v1/unmanaged/notify";
    /// `POST`: poll for queued remote replies for an unmanaged `pi` session.
    pub const UNMANAGED_POLL_INPUT: &'static str = "/ipc/v1/unmanaged/poll-input";

    /// Every endpoint, in declaration order.
    pub const ENDPOINTS: &'static [&'static str] = &[
        Self::STAGE2_SUBMIT_EXPLORE,
        Self::STAGE2_SUBMIT_COMPARE,
        Self::TIER2_GATE_CHECK,
        Self::HUMAN_ASK,
        Self::UNMANAGED_HEARTBEAT,
        Self::UNMANAGED_NOTIFY,
        Self::UNMANAGED_POLL_INPUT,
    ];

    /// The status of an accepted submission or a resolved gate check.
    pub const OK: u16 = 200;

    /// The status of a submission that failed schema, DAG, report, or sanitizer validation.
    pub const UNPROCESSABLE_ENTITY: u16 = 422;

    /// The endpoint serving a [`LocalIpcRequest::request_kind`], if it is a declared one.
    pub fn endpoint_for(request_kind: &str) -> Option<&'static str> {
        match request_kind {
            "stage2_submit_explore" => Some(Self::STAGE2_SUBMIT_EXPLORE),
            "stage2_submit_compare" => Some(Self::STAGE2_SUBMIT_COMPARE),
            "tier2_gate_check" => Some(Self::TIER2_GATE_CHECK),
            "human_ask" => Some(Self::HUMAN_ASK),
            "unmanaged_heartbeat" => Some(Self::UNMANAGED_HEARTBEAT),
            "unmanaged_notify" => Some(Self::UNMANAGED_NOTIFY),
            "unmanaged_poll_input" => Some(Self::UNMANAGED_POLL_INPUT),
            _ => None,
        }
    }

    /// The [`LocalIpcRequest::request_kind`] an endpoint accepts, for server-side routing.
    pub fn request_kind_for(endpoint: &str) -> Option<&'static str> {
        match endpoint {
            Self::STAGE2_SUBMIT_EXPLORE => Some("stage2_submit_explore"),
            Self::STAGE2_SUBMIT_COMPARE => Some("stage2_submit_compare"),
            Self::TIER2_GATE_CHECK => Some("tier2_gate_check"),
            Self::HUMAN_ASK => Some("human_ask"),
            Self::UNMANAGED_HEARTBEAT => Some("unmanaged_heartbeat"),
            Self::UNMANAGED_NOTIFY => Some("unmanaged_notify"),
            Self::UNMANAGED_POLL_INPUT => Some("unmanaged_poll_input"),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// One L1 → Worker IPC request.
///
/// Wire shape: `{"type": "<snake_case>", "data": {...}}`, matching the Hub/Worker envelopes.
///
/// Payloads stay inline rather than boxed: an IPC request is synchronous and short-lived, so the
/// allocation would only move work onto the agent's critical path.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum LocalIpcRequest {
    /// Stage 2.1: submit sanitized facts plus the Worker's own proposal.
    Stage2SubmitExplore(Stage2ExploreSubmitRequest),
    /// Stage 2.3: submit the comparison report and its ticket DAG.
    Stage2SubmitCompare(Stage2CompareSubmitRequest),
    /// Consult the Tier 2 policy before a high-risk tool call runs.
    Tier2GateCheck(Tier2GateCheckRequest),
    /// Ask the Commander a structured question and wait for the answer.
    HumanAsk(HumanAskRequest),
    /// Report an unmanaged terminal session's life.
    UnmanagedHeartbeat(UnmanagedHeartbeatRequest),
    /// Send a non-blocking notification from an unmanaged session.
    UnmanagedNotify(UnmanagedNotifyRequest),
    /// Poll for queued remote replies for an unmanaged `pi` session.
    UnmanagedPollInput(UnmanagedPollInputRequest),
}

impl LocalIpcRequest {
    /// The wire tag of this request; see [`LocalIpcProtocol::endpoint_for`].
    pub const fn request_kind(&self) -> &'static str {
        match self {
            LocalIpcRequest::Stage2SubmitExplore(_) => "stage2_submit_explore",
            LocalIpcRequest::Stage2SubmitCompare(_) => "stage2_submit_compare",
            LocalIpcRequest::Tier2GateCheck(_) => "tier2_gate_check",
            LocalIpcRequest::HumanAsk(_) => "human_ask",
            LocalIpcRequest::UnmanagedHeartbeat(_) => "unmanaged_heartbeat",
            LocalIpcRequest::UnmanagedNotify(_) => "unmanaged_notify",
            LocalIpcRequest::UnmanagedPollInput(_) => "unmanaged_poll_input",
        }
    }

    /// The endpoint this request is posted to.
    pub fn endpoint(&self) -> &'static str {
        LocalIpcProtocol::endpoint_for(self.request_kind())
            .expect("every request kind has a declared endpoint")
    }

    /// The session the request belongs to, so a failure can be correlated.
    pub fn session_id(&self) -> &str {
        match self {
            LocalIpcRequest::Stage2SubmitExplore(request) => &request.session_id,
            LocalIpcRequest::Stage2SubmitCompare(request) => &request.session_id,
            LocalIpcRequest::Tier2GateCheck(request) => &request.session_id,
            LocalIpcRequest::HumanAsk(request) => &request.session_id,
            LocalIpcRequest::UnmanagedHeartbeat(request) => &request.session_id,
            LocalIpcRequest::UnmanagedNotify(request) => &request.session_id,
            LocalIpcRequest::UnmanagedPollInput(request) => &request.session_id,
        }
    }
}

/// Stage 2.1 submission: the sanitized facts and the Worker's own proposal.
///
/// The Worker validates these with `SanitizedRepoFacts` rules and the three-layer sanitizer
/// before it forwards anything to the Hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2ExploreSubmitRequest {
    /// The managed session submitting, from `PANEL_SESSION_ID`.
    pub session_id: String,
    /// The requirement being explored.
    pub brief_id: String,
    /// 1-based Stage 2 round being explored.
    pub proposal_round: u32,
    /// Commit the read-only snapshot worktree is detached at.
    pub head_commit_sha: String,
    /// The requirement-specific sanitized facts.
    pub repo_facts: SanitizedRepoFacts,
    /// The Worker's own proposal.
    pub worker_proposal: ProposalBody,
    /// Optional `/grill-with-docs` questions for the Commander before proceeding to MCP.
    #[serde(default)]
    pub grill_questions: Vec<crate::domain::OpenQuestion>,
    /// Additional `<REPO_ROOT>/...` file paths exposed during this exploration round.
    #[serde(default)]
    pub exposed_files: Vec<String>,
    /// Optional `/grill-with-docs` domain doc updates (`GLOSSARY.md` + `docs/adr/`).
    #[serde(default)]
    pub domain_doc_draft: Option<crate::domain::DomainDocDraft>,
}

/// Stage 2.3 submission: the comparison report carrying the synthesized spec and ticket DAG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2CompareSubmitRequest {
    /// The managed session submitting, from `PANEL_SESSION_ID`.
    pub session_id: String,
    /// The requirement being compared.
    pub brief_id: String,
    /// 1-based Stage 2 round being compared.
    pub proposal_round: u32,
    /// Commit the read-only snapshot worktree is detached at.
    pub head_commit_sha: String,
    /// The report the Worker validates before forwarding.
    pub report: ComparisonReport,
}

/// A `tool_call` hook's pre-execution policy question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tier2GateCheckRequest {
    /// The managed session about to act.
    pub session_id: String,
    /// The requirement that owns the ticket being implemented, when the session is ticket-scoped.
    ///
    /// The gate scopes its blocking waiter and the one-shot grant by `(brief_id, ticket_id)`, so
    /// two concurrent briefs declaring the same `ticket_id` never share an approval
    /// (`docs/adr/0011-…`, `docs/adr/0013-…`). Absent from a bridge built before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    /// The ticket the session is implementing, when it is ticket-scoped.
    pub ticket_id: Option<String>,
    /// The tool being invoked, e.g. `bash` or `edit`.
    pub tool_name: String,
    /// The command or path the tool wants to act on.
    pub target: String,
    /// The globs this ticket may modify, from `PANEL_OWNED_PATHS`.
    pub owned_paths: Vec<String>,
}

/// A Stage 3 or unmanaged agent's structured question for the Commander.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanAskRequest {
    /// The managed or unmanaged session asking.
    pub session_id: String,
    /// Client-generated idempotent ask identifier so unmanaged bridges can re-attach across
    /// `panel-worker` restarts without duplicating the open card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ask_id: Option<String>,
    /// Runtime of the asking unmanaged session (`pi`, `opencode`, `antigravity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Working directory of the asking unmanaged session (raw or pre-normalized).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Human-readable session label for the asking unmanaged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// The ticket the session is implementing, when it is ticket-scoped.
    pub ticket_id: Option<String>,
    /// The question.
    pub question: String,
    /// The answers offered to the Commander.
    pub options: Vec<String>,
    /// The answer the agent recommends.
    pub recommended_option: String,
    /// Repository context the Commander needs to decide.
    pub context: String,
}

/// One heartbeat from an unmanaged session the developer started in their own terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedHeartbeatRequest {
    /// The unmanaged session reporting.
    pub session_id: String,
    /// Runtime of the unmanaged session (`pi`, `opencode`, `antigravity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Local OS process ID for workstation liveness supervision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The `<REPO_ROOT>`-normalized working directory it runs in, when the bridge knows it.
    ///
    /// `None` means *unknown*, not *invalid*: a bridge that cannot resolve its directory still
    /// reports the session, and the Fleet Monitor renders it without the `cwd` suffix. A bridge that
    /// does send the field must send something in it — an explicitly empty or blank `cwd` is still
    /// rejected by the Worker (`heartbeat.empty_cwd`), because an unmanaged session that claims a
    /// directory has to name one. The `panel-hub`-side counterpart is
    /// [`AgentHeartbeatEvent::cwd`](crate::wire::AgentHeartbeatEvent::cwd), which carries the same
    /// value onward to the Fleet Monitor (`docs/adr/0008` §5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// The bridge's Pi session identity: `getSessionFile() ?? getSessionId()`.
    ///
    /// `panel-worker` matches this against pi-subagents' `status.json.sessionId` to gate the
    /// `Idle` heartbeat of an interactive session whose detached subagents still run: while any
    /// run is live the idle report is pressed back to the previous active state instead of being
    /// forwarded with its `turn_summary`. Absent from bridges built before the field existed, in
    /// which case the Worker does not gate that session's heartbeats (`docs/adr/0021`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    /// The session's run state.
    pub state: AgentRunState,
    /// The tool it is currently executing, when it is inside one.
    pub active_tool: Option<String>,
    /// Identifier of the active tool invocation, when inside one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Start timestamp (Unix ms) of the active tool invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_started_at_ms: Option<i64>,
    /// Duration (ms) of the turn that just completed when transitioning into `Idle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_duration_ms: Option<u64>,
    /// Short summary of the completed turn for interactive-idle notices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_summary: Option<String>,
    /// Monotonic per-session heartbeat sequence, so reordered requests cannot move it backwards.
    pub seq_id: u64,
    /// Observation timestamp in Unix milliseconds.
    pub reported_at_ms: i64,
}

/// A non-blocking notification from an unmanaged agent session (`POST /ipc/v1/unmanaged/notify`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedNotifyRequest {
    /// The unmanaged session notifying.
    pub session_id: String,
    /// Runtime of the unmanaged session (`pi`, `opencode`, `antigravity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<AgentRuntimeKind>,
    /// Working directory of the unmanaged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Human-readable session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_label: Option<String>,
    /// Short notification title.
    pub title: String,
    /// Notification body.
    pub message: String,
    /// Observation timestamp in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_at_ms: Option<i64>,
}

/// Long-poll request from an unmanaged `pi` bridge asking for queued remote replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedPollInputRequest {
    /// Unmanaged `pi` session identifier.
    pub session_id: String,
    /// Optional long-poll timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

/// One Worker → L1 IPC response.
///
/// [`LocalIpcResponse::Violations`] is the `422` answer for any endpoint; every other variant is
/// a `200`. See [`LocalIpcResponse::http_status`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum LocalIpcResponse {
    /// The exploration submission was scrubbed and accepted.
    Stage2ExploreAccepted(Stage2ExploreAccepted),
    /// The comparison submission was scrubbed and accepted.
    Stage2CompareAccepted(Stage2CompareAccepted),
    /// The Tier 2 gate check produced a policy decision.
    Tier2GateResolved(Tier2GateDecision),
    /// The Commander answered the agent's question.
    HumanAnswered(HumanAskAnswer),
    /// The heartbeat was recorded.
    HeartbeatAcknowledged(HeartbeatAcknowledged),
    /// The unmanaged notification was scrubbed and queued.
    NotifyAccepted(UnmanagedNotifyAccepted),
    /// Queued remote reply messages for an unmanaged `pi` session.
    UnmanagedInputBatch(UnmanagedInputBatch),
    /// The submission was rejected; the agent must repair these fields in-turn.
    Violations(IpcValidationErrorResponse),
}

impl LocalIpcResponse {
    /// The HTTP status this response is returned with: `422` for [`Self::Violations`], else `200`.
    pub fn http_status(&self) -> u16 {
        match self {
            LocalIpcResponse::Violations(_) => LocalIpcProtocol::UNPROCESSABLE_ENTITY,
            _ => LocalIpcProtocol::OK,
        }
    }
}

/// `200` answer to a Stage 2.1 submission, echoing the scrubbed artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2ExploreAccepted {
    /// The session that submitted.
    pub session_id: String,
    /// The path-rewritten facts the Hub will receive.
    pub scrubbed_repo_facts: SanitizedRepoFacts,
    /// The path-rewritten proposal the Hub will receive.
    pub scrubbed_worker_proposal: ProposalBody,
    /// Path-scrubbed `/grill-with-docs` questions for the Commander.
    #[serde(default)]
    pub scrubbed_grill_questions: Vec<crate::domain::OpenQuestion>,
    /// Path-scrubbed `<REPO_ROOT>/...` file paths exposed during this exploration round.
    #[serde(default)]
    pub scrubbed_exposed_files: Vec<String>,
}

/// `200` answer to a Stage 2.3 submission, echoing the scrubbed artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stage2CompareAccepted {
    /// The session that submitted.
    pub session_id: String,
    /// The path-rewritten report the Hub will receive.
    pub scrubbed_report: ComparisonReport,
}

/// The local policy verdict on a high-risk operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Tier2Decision {
    /// The operation is inside the ticket's boundary; run it.
    Allow,
    /// The operation is forbidden by policy; never run it.
    Block,
    /// The operation needs a Commander approval card before it may run.
    AwaitHumanApproval,
}

/// `200` answer to a Tier 2 gate check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tier2GateDecision {
    /// The verdict.
    pub decision: Tier2Decision,
    /// Why the policy reached it, so the agent can rephrase or stop.
    pub reason: String,
}

/// `200` answer to a human `ask`: the Commander's resolution of the resulting card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HumanAskAnswer {
    /// The resolution, including the chosen option.
    pub resolution: AttentionResolution,
}

/// `200` answer to an unmanaged heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HeartbeatAcknowledged {
    /// The session acknowledged.
    pub session_id: String,
    /// The heartbeat sequence the Worker recorded.
    pub acknowledged_seq_id: u64,
}

/// `200` answer to an unmanaged notification (`POST /ipc/v1/unmanaged/notify`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedNotifyAccepted {
    /// The session acknowledged.
    pub session_id: String,
    /// Stable notification identifier generated by the Worker.
    pub notification_id: String,
}

/// `200` answer to an unmanaged `pi` input poll (`POST /ipc/v1/unmanaged/poll-input`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnmanagedInputBatch {
    /// The session whose input queue was drained.
    pub session_id: String,
    /// Queued remote reply messages in FIFO order.
    #[serde(default)]
    pub messages: Vec<String>,
}

// ---------------------------------------------------------------------------
// Structured 422
// ---------------------------------------------------------------------------

/// Which validator produced a [`ViolationEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ViolationSource {
    /// Serde/JSON Schema shape violation.
    Schema,
    /// `TicketDAGDraft::validate` violation.
    Dag,
    /// `ComparisonReport::validate` violation.
    Report,
    /// Three-layer sanitizer violation.
    Sanitizer,
}

/// One field-level violation, phrased so an agent can repair it in-turn.
///
/// `field_path` is a JSON path into the submitted artifact (e.g.
/// `execution_plan.tickets[0].owned_paths`), `code` is a stable machine-readable rule name, and
/// `remediation_hint` states what to change. `pi-panel-bridge` renders
/// `[source] field_path: message (Hint: remediation_hint)` into `isError: true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ViolationEntry {
    /// Which validator rejected the field.
    pub source: ViolationSource,
    /// JSON path of the offending field in the submitted artifact.
    pub field_path: String,
    /// Stable machine-readable rule name, e.g. `dag.cycle_detected`.
    pub code: String,
    /// What is wrong, in one sentence.
    pub message: String,
    /// What to change so the next submission passes.
    pub remediation_hint: String,
}

impl ViolationEntry {
    /// Builds a violation; all text is owned so violations survive the request that produced them.
    pub fn new(
        source: ViolationSource,
        field_path: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
        remediation_hint: impl Into<String>,
    ) -> Self {
        Self {
            source,
            field_path: field_path.into(),
            code: code.into(),
            message: message.into(),
            remediation_hint: remediation_hint.into(),
        }
    }

    /// Projects a [`DagValidationError`] onto the ticket-graph field it belongs to.
    pub fn from_dag_error(error: &DagValidationError) -> Self {
        let (field_path, code, remediation_hint) = match error {
            DagValidationError::EmptyTickets => (
                "execution_plan.tickets".to_string(),
                "dag.empty_tickets",
                "declare at least one ticket in execution_plan.tickets".to_string(),
            ),
            DagValidationError::EmptyTicketId { index } => (
                format!("execution_plan.tickets[{index}].ticket_id"),
                "dag.empty_ticket_id",
                "give the ticket a non-blank ticket_id, because it is the identity every dispatch, ledger row and depends_on edge uses"
                    .to_string(),
            ),
            DagValidationError::DuplicateTicketId { ticket_id } => (
                "execution_plan.tickets[*].ticket_id".to_string(),
                "dag.duplicate_ticket_id",
                format!("give {ticket_id} a ticket_id no other ticket declares"),
            ),
            DagValidationError::UnknownDependency {
                ticket_id,
                unknown_dep,
            } => (
                "execution_plan.tickets[*].depends_on".to_string(),
                "dag.unknown_dependency",
                format!("declare {unknown_dep} in execution_plan.tickets, or drop it from {ticket_id}.depends_on"),
            ),
            DagValidationError::CycleDetected { cycle_path } => (
                "execution_plan.tickets[*].depends_on".to_string(),
                "dag.cycle_detected",
                format!(
                    "break the cycle {} by removing one depends_on edge",
                    cycle_path.join(" -> ")
                ),
            ),
            DagValidationError::EmptyVerifyCommands { ticket_id } => (
                "execution_plan.tickets[*].verify_cmds".to_string(),
                "dag.empty_verify_cmds",
                format!("give {ticket_id} at least one non-blank verification command"),
            ),
            DagValidationError::EmptyOwnedPaths { ticket_id } => (
                "execution_plan.tickets[*].owned_paths".to_string(),
                "dag.empty_owned_paths",
                format!("give {ticket_id} at least one owned_paths glob"),
            ),
            DagValidationError::ParallelOwnedPathOverlap {
                ticket_a,
                ticket_b,
                pattern,
            } => (
                "execution_plan.tickets[*].owned_paths".to_string(),
                "dag.parallel_owned_path_overlap",
                format!(
                    "{ticket_a} and {ticket_b} can run concurrently but both own {pattern}; narrow one glob or add a dependency edge"
                ),
            ),
        };

        Self::new(
            ViolationSource::Dag,
            field_path,
            code,
            error.to_string(),
            remediation_hint,
        )
    }

    /// Projects a [`ReportValidationError`] onto the report field it belongs to.
    ///
    /// An executable-plan failure is reported against the ticket graph, because that is the part
    /// the agent has to rewrite.
    pub fn from_report_error(error: &ReportValidationError) -> Self {
        match error {
            ReportValidationError::InvalidExecutionPlan(inner) => Self::from_dag_error(inner),
            other => {
                let (field_path, code, remediation_hint) = match other {
                    ReportValidationError::InvalidExecutionPlan(_) => unreachable!("handled above"),
                    ReportValidationError::UnsupportedSchemaVersion { expected, found } => (
                        "schema_version".to_string(),
                        "report.unsupported_schema_version",
                        format!("set schema_version to {expected:?} (found {found:?})"),
                    ),
                    ReportValidationError::MissingSteelmanStrengths => (
                        "mcp_steelman_strengths".to_string(),
                        "report.missing_steelman_strengths",
                        "state at least one genuine strength of the external proposal before critiquing it"
                            .to_string(),
                    ),
                    ReportValidationError::MissingRealityChecks => (
                        "reality_checks".to_string(),
                        "report.missing_reality_checks",
                        "record at least one reality_check verdict against real repository code"
                            .to_string(),
                    ),
                    ReportValidationError::MissingMcpProposal => (
                        "mcp_proposal".to_string(),
                        "report.missing_mcp_proposal",
                        "carry the blind external proposal, or set degraded_single_proposal when the external half failed"
                            .to_string(),
                    ),
                    ReportValidationError::RealityCheckMissingCodeReference { index, assumption } => (
                        format!("reality_checks[{index}].code_reference"),
                        "report.reality_check_missing_code_reference",
                        format!(
                            "cite the <REPO_ROOT>/path:line code that decides {assumption:?}"
                        ),
                    ),
                    ReportValidationError::RejectionMissingCodeReference { index, idea } => (
                        format!("rejected_from_mcp[{index}].code_reference"),
                        "report.rejection_missing_code_reference",
                        format!(
                            "cite <REPO_ROOT>/path:line evidence for rejecting {idea:?}, or adopt it"
                        ),
                    ),
                };

                Self::new(
                    ViolationSource::Report,
                    field_path,
                    code,
                    other.to_string(),
                    remediation_hint,
                )
            }
        }
    }
}

/// The `422 Unprocessable Entity` body: every reason the submission was rejected, at once, so a
/// single repair round can fix them all instead of failing one rule at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IpcValidationErrorResponse {
    /// Always [`LocalIpcProtocol::UNPROCESSABLE_ENTITY`]; restated in the body so a client that
    /// only logs payloads still records the status.
    pub status: u16,
    /// The session whose submission was rejected, when the request carried one.
    pub session_id: Option<String>,
    /// The violations, ordered by validator then by field.
    pub violations: Vec<ViolationEntry>,
}

impl IpcValidationErrorResponse {
    /// Builds a `422` body from the collected violations.
    pub fn new(session_id: Option<String>, violations: Vec<ViolationEntry>) -> Self {
        Self {
            status: LocalIpcProtocol::UNPROCESSABLE_ENTITY,
            session_id,
            violations,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dag::DagValidationError;
    use crate::domain::{
        ComparisonReport, EstimatedScope, ProposalBody, SanitizedRepoFacts, ScopeComplexity,
        TicketDAGDraft, TicketDraftItem, STAGE2_SCHEMA_VERSION,
    };
    use crate::state::AgentRunState;
    use crate::validation::ReportValidationError;
    use serde::de::DeserializeOwned;
    use serde::Serialize;
    use std::fmt::Debug;

    /// The committed artifacts are the cross-language contract, so conformance is checked against
    /// the files themselves rather than against a freshly derived schema.
    const LOCAL_IPC_REQUEST_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/LocalIpcRequest.schema.json"
    ));
    const LOCAL_IPC_RESPONSE_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/LocalIpcResponse.schema.json"
    ));
    const IPC_VALIDATION_ERROR_SCHEMA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/json/IpcValidationErrorResponse.schema.json"
    ));

    /// Asserts an instance validates against a committed Draft 2020-12 schema.
    fn assert_conforms(schema: &str, instance: &serde_json::Value, what: &str) {
        let schema: serde_json::Value =
            serde_json::from_str(schema).expect("the committed schema is JSON");
        let validator = jsonschema::validator_for(&schema)
            .unwrap_or_else(|error| panic!("{what}: the committed schema compiles: {error}"));

        let failures: Vec<String> = validator
            .iter_errors(instance)
            .map(|error| format!("{error} (at {})", error.instance_path()))
            .collect();

        assert!(
            failures.is_empty(),
            "{what} does not conform to its committed JSON Schema: {failures:#?}\ninstance: {instance}"
        );
    }

    fn sample_responses() -> Vec<(&'static str, LocalIpcResponse)> {
        let accepted_explore = LocalIpcResponse::Stage2ExploreAccepted(Stage2ExploreAccepted {
            session_id: "sess-9".to_string(),
            scrubbed_repo_facts: sample_repo_facts(),
            scrubbed_worker_proposal: sample_proposal(),
            scrubbed_grill_questions: vec![],
            scrubbed_exposed_files: vec![],
        });
        vec![
            ("stage2_explore_accepted", accepted_explore),
            (
                "stage2_compare_accepted",
                LocalIpcResponse::Stage2CompareAccepted(Stage2CompareAccepted {
                    session_id: "sess-9".to_string(),
                    scrubbed_report: sample_report(),
                }),
            ),
            (
                "tier2_gate_resolved",
                LocalIpcResponse::Tier2GateResolved(Tier2GateDecision {
                    decision: Tier2Decision::AwaitHumanApproval,
                    reason: "matched the deterministic Tier 2 command patterns".to_string(),
                }),
            ),
            (
                "human_answered",
                LocalIpcResponse::HumanAnswered(HumanAskAnswer {
                    resolution: crate::domain::AttentionResolution {
                        card_id: "card-9".to_string(),
                        answer_to: None,
                        tier2_approval: None,
                        resolution_kind: crate::domain::AttentionResolutionKind::Resolved,
                        chosen_option_id: Some("reuse".to_string()),
                        open_question_answers: vec![],
                        note: "reuse it".to_string(),
                        resolved_by: "commander".to_string(),
                        resolved_at_ms: 1_732_000_100_000,
                    },
                }),
            ),
            (
                "heartbeat_acknowledged",
                LocalIpcResponse::HeartbeatAcknowledged(HeartbeatAcknowledged {
                    session_id: "sess-term".to_string(),
                    acknowledged_seq_id: 7,
                }),
            ),
            (
                "unmanaged_input_batch",
                LocalIpcResponse::UnmanagedInputBatch(UnmanagedInputBatch {
                    session_id: "sess-term".to_string(),
                    messages: vec!["Proceed with plan A".to_string()],
                }),
            ),
            (
                "violations",
                LocalIpcResponse::Violations(IpcValidationErrorResponse::new(
                    Some("sess-9".to_string()),
                    vec![sample_violation()],
                )),
            ),
        ]
    }

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let json = serde_json::to_string(value).expect("serialize to JSON");
        let back: T = serde_json::from_str(&json).expect("deserialize from JSON");
        assert_eq!(&back, value, "round-trip must preserve equality");
        serde_json::to_value(value).expect("serialize to JSON value")
    }

    fn sample_repo_facts() -> SanitizedRepoFacts {
        SanitizedRepoFacts {
            brief_id: "brief-42".to_string(),
            head_commit_sha: "c41031e".to_string(),
            public_contracts: vec![],
            constraints_and_debt: vec!["zero I/O in the contract crate".to_string()],
        }
    }

    fn sample_proposal() -> ProposalBody {
        ProposalBody {
            understanding: "Stage 2 must produce a validated ticket DAG.".to_string(),
            architecture_changes: vec!["add wire envelopes".to_string()],
            interface_and_data_flow: "hub -> worker -> local_ipc".to_string(),
            ux_or_interaction_design: "Spec Studio shows steelman strengths first".to_string(),
            assumptions: vec![],
            risks_and_mitigations: vec![],
            estimated_scope: EstimatedScope {
                complexity: ScopeComplexity::Small,
                modules_touched: vec!["<REPO_ROOT>/crates/panel-protocol".to_string()],
                estimated_ticket_count: 1,
            },
        }
    }

    fn sample_report() -> ComparisonReport {
        ComparisonReport {
            schema_version: STAGE2_SCHEMA_VERSION.to_string(),
            project_id: "project-7".to_string(),
            brief_id: "brief-42".to_string(),
            proposal_round: 1,
            parent_round: None,
            head_commit_sha: "c41031e".to_string(),
            fast_track: false,
            degraded_single_proposal: false,
            worker_proposal: sample_proposal(),
            mcp_proposal: Some(sample_proposal()),
            reality_checks: vec![],
            mcp_steelman_strengths: vec!["explicit schema versioning".to_string()],
            adopted_from_mcp: vec![],
            rejected_from_mcp: vec![],
            synthesized_proposal: sample_proposal(),
            execution_plan: TicketDAGDraft {
                brief_id: "brief-42".to_string(),
                tickets: vec![TicketDraftItem {
                    ticket_id: "T1".to_string(),
                    title: "wire envelopes".to_string(),
                    objective: "own the Hub and Worker envelopes".to_string(),
                    depends_on: vec![],
                    owned_paths: vec!["crates/panel-protocol/src/wire.rs".to_string()],
                    shared_readonly_paths: vec![],
                    verify_cmds: vec!["cargo test -p panel-protocol wire::".to_string()],
                    acceptance_criteria: vec!["every directive is tagged".to_string()],
                }],
            },
            open_questions: vec![],
            domain_doc_draft: None,
        }
    }

    fn sample_requests() -> Vec<(&'static str, LocalIpcRequest)> {
        vec![
            (
                "stage2_submit_explore",
                LocalIpcRequest::Stage2SubmitExplore(Stage2ExploreSubmitRequest {
                    session_id: "sess-9".to_string(),
                    brief_id: "brief-42".to_string(),
                    proposal_round: 1,
                    head_commit_sha: "c41031e".to_string(),
                    repo_facts: sample_repo_facts(),
                    worker_proposal: sample_proposal(),
                    grill_questions: vec![],
                    exposed_files: vec![],
                    domain_doc_draft: None,
                }),
            ),
            (
                "stage2_submit_compare",
                LocalIpcRequest::Stage2SubmitCompare(Stage2CompareSubmitRequest {
                    session_id: "sess-9".to_string(),
                    brief_id: "brief-42".to_string(),
                    proposal_round: 1,
                    head_commit_sha: "c41031e".to_string(),
                    report: sample_report(),
                }),
            ),
            (
                "tier2_gate_check",
                LocalIpcRequest::Tier2GateCheck(Tier2GateCheckRequest {
                    session_id: "sess-9".to_string(),
                    brief_id: Some("brief-42".to_string()),
                    ticket_id: Some("T1".to_string()),
                    tool_name: "bash".to_string(),
                    target: "git push origin main".to_string(),
                    owned_paths: vec!["crates/panel-protocol/src/wire.rs".to_string()],
                }),
            ),
            (
                "human_ask",
                LocalIpcRequest::HumanAsk(HumanAskRequest {
                    session_id: "sess-9".to_string(),
                    client_ask_id: Some("ask-client-1".to_string()),
                    agent_kind: None,
                    cwd: None,
                    session_label: None,
                    ticket_id: Some("T1".to_string()),
                    question: "Should T2 reuse the existing glob helper?".to_string(),
                    options: vec!["reuse".to_string(), "extract".to_string()],
                    recommended_option: "reuse".to_string(),
                    context: "the helper already normalises both patterns".to_string(),
                }),
            ),
            (
                "unmanaged_heartbeat",
                LocalIpcRequest::UnmanagedHeartbeat(UnmanagedHeartbeatRequest {
                    session_id: "sess-term".to_string(),
                    agent_kind: Some(AgentRuntimeKind::Pi),
                    pid: Some(4242),
                    cwd: Some("<REPO_ROOT>".to_string()),
                    session_label: Some("demo".to_string()),
                    agent_session_id: Some("/home/dev/.pi/agent/sessions/demo.jsonl".to_string()),
                    state: AgentRunState::Running,
                    active_tool: Some("edit".to_string()),
                    tool_call_id: Some("tc-1".to_string()),
                    tool_started_at_ms: Some(1_732_000_000_000),
                    last_turn_duration_ms: None,
                    turn_summary: None,
                    seq_id: 7,
                    reported_at_ms: 1_732_000_000_000,
                }),
            ),
            (
                "unmanaged_notify",
                LocalIpcRequest::UnmanagedNotify(UnmanagedNotifyRequest {
                    session_id: "sess-term".to_string(),
                    agent_kind: Some(AgentRuntimeKind::OpenCode),
                    cwd: Some("<HOME>/scratch".to_string()),
                    session_label: Some("scratch".to_string()),
                    title: "Build finished".to_string(),
                    message: "All targets compiled cleanly.".to_string(),
                    reported_at_ms: Some(1_732_000_000_000),
                }),
            ),
            (
                "unmanaged_poll_input",
                LocalIpcRequest::UnmanagedPollInput(UnmanagedPollInputRequest {
                    session_id: "sess-term".to_string(),
                    wait_ms: Some(15_000),
                }),
            ),
        ]
    }

    fn sample_violation() -> ViolationEntry {
        ViolationEntry::new(
            ViolationSource::Sanitizer,
            "report.rejected_from_mcp[0].reason",
            "sanitizer.credential_detected",
            "an OpenAI API key was found in the rejection reason",
            "remove the credential and cite <REPO_ROOT>/path:line instead",
        )
    }

    #[test]
    fn local_ipc_requests_cover_every_endpoint() {
        let requests = sample_requests();

        let mut endpoints = Vec::new();
        for (expected_kind, request) in requests {
            assert_eq!(request.request_kind(), expected_kind);
            assert_eq!(
                request.endpoint(),
                LocalIpcProtocol::endpoint_for(expected_kind).expect("declared endpoint")
            );
            endpoints.push(request.endpoint());
            assert_eq!(
                LocalIpcProtocol::request_kind_for(request.endpoint()),
                Some(expected_kind),
                "the server routes each endpoint back to exactly one request shape"
            );

            let json = round_trip(&request);
            assert_eq!(json["type"], expected_kind);
            assert!(json["data"].is_object());
            assert_eq!(json["data"]["session_id"], request.session_id());
        }

        endpoints.sort_unstable();
        let mut declared = LocalIpcProtocol::ENDPOINTS.to_vec();
        declared.sort_unstable();
        assert_eq!(
            endpoints, declared,
            "every declared endpoint has exactly one request shape"
        );
        assert!(LocalIpcProtocol::endpoint_for("no_such_endpoint").is_none());
    }

    #[test]
    fn each_declared_endpoint_routes_to_its_request_kind() {
        for (endpoint, expected_kind) in [
            ("/ipc/v1/stage2/submit-explore", "stage2_submit_explore"),
            ("/ipc/v1/stage2/submit-compare", "stage2_submit_compare"),
            ("/ipc/v1/tier2/gate-check", "tier2_gate_check"),
            ("/ipc/v1/human/ask", "human_ask"),
            ("/ipc/v1/unmanaged/heartbeat", "unmanaged_heartbeat"),
            ("/ipc/v1/unmanaged/notify", "unmanaged_notify"),
            ("/ipc/v1/unmanaged/poll-input", "unmanaged_poll_input"),
        ] {
            assert_eq!(
                LocalIpcProtocol::request_kind_for(endpoint),
                Some(expected_kind),
                "the server routes {endpoint} to exactly one request kind"
            );
            assert_eq!(
                LocalIpcProtocol::endpoint_for(expected_kind),
                Some(endpoint),
                "{expected_kind} is answered on exactly one endpoint"
            );
        }
    }

    #[test]
    fn stage2_explore_submission_carries_facts_and_the_worker_proposal() {
        let request = &sample_requests()[0].1;
        let json = round_trip(request);
        assert_eq!(json["data"]["brief_id"], "brief-42");
        assert_eq!(json["data"]["proposal_round"], 1);
        assert_eq!(
            json["data"]["worker_proposal"]["understanding"],
            "Stage 2 must produce a validated ticket DAG."
        );

        let accepted = LocalIpcResponse::Stage2ExploreAccepted(Stage2ExploreAccepted {
            session_id: "sess-9".to_string(),
            scrubbed_repo_facts: sample_repo_facts(),
            scrubbed_worker_proposal: sample_proposal(),
            scrubbed_grill_questions: vec![],
            scrubbed_exposed_files: vec![],
        });
        assert_eq!(accepted.http_status(), LocalIpcProtocol::OK);
        let json = round_trip(&accepted);
        assert_eq!(json["type"], "stage2_explore_accepted");
        assert_eq!(
            json["data"]["scrubbed_repo_facts"]["brief_id"], "brief-42",
            "a 200 response echoes the scrubbed artifact"
        );
    }

    #[test]
    fn stage2_compare_submission_carries_the_report() {
        let request = &sample_requests()[1].1;
        let json = round_trip(request);
        assert_eq!(
            json["data"]["report"]["schema_version"],
            STAGE2_SCHEMA_VERSION
        );
        assert_eq!(
            json["data"]["report"]["execution_plan"]["tickets"][0]["ticket_id"],
            "T1"
        );

        let accepted = LocalIpcResponse::Stage2CompareAccepted(Stage2CompareAccepted {
            session_id: "sess-9".to_string(),
            scrubbed_report: sample_report(),
        });
        assert_eq!(accepted.http_status(), LocalIpcProtocol::OK);
        let json = round_trip(&accepted);
        assert_eq!(json["data"]["scrubbed_report"]["proposal_round"], 1);
    }

    #[test]
    fn tier2_gate_check_answers_allow_block_or_await_human() {
        let request = &sample_requests()[2].1;
        let json = round_trip(request);
        assert_eq!(json["data"]["tool_name"], "bash");
        assert_eq!(json["data"]["target"], "git push origin main");

        for (decision, wire) in [
            (Tier2Decision::Allow, "allow"),
            (Tier2Decision::Block, "block"),
            (Tier2Decision::AwaitHumanApproval, "await_human_approval"),
        ] {
            let response = LocalIpcResponse::Tier2GateResolved(Tier2GateDecision {
                decision,
                reason: "matched the deterministic Tier 2 command patterns".to_string(),
            });
            assert_eq!(response.http_status(), LocalIpcProtocol::OK);
            assert_eq!(round_trip(&response)["data"]["decision"], wire);
        }
    }

    /// The gate check carries the brief that owns the ticket, so the Worker can scope the
    /// blocking waiter and the one-shot grant by `(brief_id, ticket_id)` (`docs/adr/0011-…`).
    #[test]
    fn a_gate_check_is_scoped_by_the_brief_that_owns_the_ticket() {
        let json = round_trip(&sample_requests()[2].1);
        assert_eq!(json["data"]["brief_id"], "brief-42");

        let mut pre_upgrade = json["data"].clone();
        pre_upgrade
            .as_object_mut()
            .expect("the payload is an object")
            .remove("brief_id");
        let request: Tier2GateCheckRequest =
            serde_json::from_value(pre_upgrade).expect("a pre-upgrade gate check deserialises");
        assert_eq!(
            request.brief_id, None,
            "a bridge built before the field existed still asks the gate"
        );
        assert_eq!(request.ticket_id.as_deref(), Some("T1"));
    }

    #[test]
    fn human_ask_returns_the_commanders_resolution() {
        let request = &sample_requests()[3].1;
        let json = round_trip(request);
        assert_eq!(json["data"]["recommended_option"], "reuse");
        assert_eq!(
            json["data"]["options"],
            serde_json::json!(["reuse", "extract"])
        );

        let response = LocalIpcResponse::HumanAnswered(HumanAskAnswer {
            resolution: crate::domain::AttentionResolution {
                card_id: "card-9".to_string(),
                answer_to: None,
                tier2_approval: None,
                resolution_kind: crate::domain::AttentionResolutionKind::Resolved,
                chosen_option_id: Some("reuse".to_string()),
                open_question_answers: vec![],
                note: "reuse it".to_string(),
                resolved_by: "commander".to_string(),
                resolved_at_ms: 1_732_000_100_000,
            },
        });
        let json = round_trip(&response);
        assert_eq!(json["type"], "human_answered");
        assert_eq!(json["data"]["resolution"]["chosen_option_id"], "reuse");
    }

    #[test]
    fn unmanaged_heartbeat_is_sequenced_and_acknowledged() {
        let request = &sample_requests()[4].1;
        let json = round_trip(request);
        assert_eq!(json["data"]["seq_id"], 7);
        assert_eq!(json["data"]["state"], "running");

        let acknowledged = LocalIpcResponse::HeartbeatAcknowledged(HeartbeatAcknowledged {
            session_id: "sess-term".to_string(),
            acknowledged_seq_id: 7,
        });
        assert_eq!(acknowledged.http_status(), LocalIpcProtocol::OK);
        assert_eq!(round_trip(&acknowledged)["data"]["acknowledged_seq_id"], 7);
    }

    /// A heartbeat from a bridge that cannot resolve its directory is still a heartbeat: `None`
    /// means unknown, so it is neither required nor serialised as a null.
    #[test]
    fn an_unmanaged_heartbeat_may_omit_its_cwd() {
        let json = round_trip(&sample_requests()[4].1);
        assert_eq!(json["data"]["cwd"], "<REPO_ROOT>");

        let mut unknown_cwd = json["data"].clone();
        unknown_cwd
            .as_object_mut()
            .expect("the payload is an object")
            .remove("cwd");
        let request: UnmanagedHeartbeatRequest =
            serde_json::from_value(unknown_cwd).expect("a heartbeat without a cwd deserialises");
        assert_eq!(
            request.cwd, None,
            "an absent cwd is unknown, not a deserialisation failure"
        );

        let serialized = serde_json::to_value(UnmanagedHeartbeatRequest {
            cwd: None,
            ..request
        })
        .expect("serialise the request");
        assert!(
            serialized.get("cwd").is_none(),
            "an unknown cwd is omitted rather than serialised as null: {serialized}"
        );
    }

    /// The Pi session identity is optional on the wire: older bridges omit it (and the Worker
    /// then never gates that session), while a bridge that sends it keeps it verbatim.
    #[test]
    fn an_unmanaged_heartbeat_may_omit_its_agent_session_id() {
        let json = round_trip(&sample_requests()[4].1);
        assert_eq!(
            json["data"]["agent_session_id"], "/home/dev/.pi/agent/sessions/demo.jsonl",
            "a bridge that sends its Pi session identity has it preserved"
        );

        let mut identityless = json["data"].clone();
        identityless
            .as_object_mut()
            .expect("the payload is an object")
            .remove("agent_session_id");
        let request: UnmanagedHeartbeatRequest =
            serde_json::from_value(identityless).expect("a heartbeat without an agent_session_id");
        assert_eq!(
            request.agent_session_id, None,
            "an absent agent_session_id is unknown, not a deserialisation failure"
        );

        let serialized = serde_json::to_value(UnmanagedHeartbeatRequest {
            agent_session_id: None,
            ..request
        })
        .expect("serialise the request");
        assert!(
            serialized.get("agent_session_id").is_none(),
            "an unknown agent_session_id is omitted rather than serialised as null: {serialized}"
        );
    }

    #[test]
    fn validation_failure_is_a_structured_422() {
        let response = LocalIpcResponse::Violations(IpcValidationErrorResponse::new(
            Some("sess-9".to_string()),
            vec![sample_violation()],
        ));

        assert_eq!(
            response.http_status(),
            LocalIpcProtocol::UNPROCESSABLE_ENTITY
        );
        assert_eq!(response.http_status(), 422);

        let json = round_trip(&response);
        assert_eq!(json["type"], "violations");
        let body = &json["data"];
        assert_eq!(body["status"], 422);
        assert_eq!(body["session_id"], "sess-9");
        assert_eq!(body["violations"][0]["source"], "sanitizer");
        assert_eq!(
            body["violations"][0]["field_path"],
            "report.rejected_from_mcp[0].reason"
        );
        assert_eq!(
            body["violations"][0]["code"],
            "sanitizer.credential_detected"
        );
        assert_eq!(
            body["violations"][0]["remediation_hint"],
            "remove the credential and cite <REPO_ROOT>/path:line instead"
        );

        for (source, wire) in [
            (ViolationSource::Schema, "schema"),
            (ViolationSource::Dag, "dag"),
            (ViolationSource::Report, "report"),
            (ViolationSource::Sanitizer, "sanitizer"),
        ] {
            let violation = ViolationEntry::new(source, "a.b", "code", "message", "hint");
            assert_eq!(round_trip(&violation)["source"], wire);
        }
    }

    #[test]
    fn dag_violations_become_actionable_entries() {
        let cycle = ViolationEntry::from_dag_error(&DagValidationError::CycleDetected {
            cycle_path: vec!["T1".to_string(), "T2".to_string(), "T1".to_string()],
        });
        assert_eq!(cycle.source, ViolationSource::Dag);
        assert_eq!(cycle.code, "dag.cycle_detected");
        assert_eq!(cycle.field_path, "execution_plan.tickets[*].depends_on");
        assert!(
            cycle.remediation_hint.contains("T1 -> T2 -> T1"),
            "the hint names the cycle so the agent can cut it: {}",
            cycle.remediation_hint
        );

        let overlap =
            ViolationEntry::from_dag_error(&DagValidationError::ParallelOwnedPathOverlap {
                ticket_a: "T2".to_string(),
                ticket_b: "T3".to_string(),
                pattern: "crates/panel-hub/src/**".to_string(),
            });
        assert_eq!(overlap.code, "dag.parallel_owned_path_overlap");
        assert_eq!(
            overlap.field_path, "execution_plan.tickets[*].owned_paths",
            "the agent must edit owned_paths to fix an overlap"
        );
        assert!(overlap.remediation_hint.contains("T2"));
        assert!(overlap.remediation_hint.contains("T3"));

        let empty = ViolationEntry::from_dag_error(&DagValidationError::EmptyVerifyCommands {
            ticket_id: "T4".to_string(),
        });
        assert_eq!(empty.code, "dag.empty_verify_cmds");
        assert_eq!(
            empty.field_path, "execution_plan.tickets[*].verify_cmds",
            "every field_path is a parseable JSON path, so wildcards stay `[*]`"
        );

        let unbounded = ViolationEntry::from_dag_error(&DagValidationError::EmptyOwnedPaths {
            ticket_id: "T4".to_string(),
        });
        assert_eq!(unbounded.code, "dag.empty_owned_paths");
        assert_eq!(
            unbounded.field_path, "execution_plan.tickets[*].owned_paths",
            "the offending ticket is named in the hint, not inside the path"
        );
        assert!(unbounded.remediation_hint.contains("T4"));
    }

    #[test]
    fn report_violations_become_actionable_entries() {
        let rejection = ViolationEntry::from_report_error(
            &ReportValidationError::RejectionMissingCodeReference {
                index: 1,
                idea: "add sqlx".to_string(),
            },
        );
        assert_eq!(rejection.source, ViolationSource::Report);
        assert_eq!(rejection.code, "report.rejection_missing_code_reference");
        assert_eq!(rejection.field_path, "rejected_from_mcp[1].code_reference");
        assert!(rejection.remediation_hint.contains("<REPO_ROOT>/"));

        let steelman =
            ViolationEntry::from_report_error(&ReportValidationError::MissingSteelmanStrengths);
        assert_eq!(steelman.field_path, "mcp_steelman_strengths");

        let nested = ViolationEntry::from_report_error(
            &ReportValidationError::InvalidExecutionPlan(DagValidationError::EmptyTickets),
        );
        assert_eq!(
            nested.source,
            ViolationSource::Dag,
            "an invalid execution plan is reported against the DAG the agent must fix"
        );
        assert_eq!(nested.code, "dag.empty_tickets");
        assert_eq!(nested.field_path, "execution_plan.tickets");
    }

    #[test]
    fn every_local_ipc_request_conforms_to_the_committed_schema() {
        for (kind, request) in sample_requests() {
            assert_conforms(
                LOCAL_IPC_REQUEST_SCHEMA,
                &serde_json::to_value(&request).expect("serialise the request"),
                &format!("LocalIpcRequest {kind}"),
            );
        }
    }

    #[test]
    fn every_local_ipc_response_conforms_to_the_committed_schema() {
        let responses = sample_responses();
        assert_eq!(responses.len(), 7, "six 200 answers plus the 422 body");

        for (kind, response) in responses {
            assert_conforms(
                LOCAL_IPC_RESPONSE_SCHEMA,
                &serde_json::to_value(&response).expect("serialise the response"),
                &format!("LocalIpcResponse {kind}"),
            );
        }
    }

    #[test]
    fn the_422_body_conforms_to_its_own_committed_schema() {
        let body = IpcValidationErrorResponse::new(
            Some("sess-9".to_string()),
            vec![
                sample_violation(),
                ViolationEntry::from_report_error(&ReportValidationError::MissingSteelmanStrengths),
            ],
        );

        assert_conforms(
            IPC_VALIDATION_ERROR_SCHEMA,
            &serde_json::to_value(&body).expect("serialise the body"),
            "IpcValidationErrorResponse",
        );

        let schema: serde_json::Value =
            serde_json::from_str::<serde_json::Value>(IPC_VALIDATION_ERROR_SCHEMA)
                .expect("the committed schema is JSON");
        let validator = jsonschema::validator_for(&schema).expect("the committed schema compiles");

        let missing_hint = serde_json::json!({
            "status": 422,
            "session_id": "sess-9",
            "violations": [{
                "source": "sanitizer",
                "field_path": "report.mcp_steelman_strengths",
                "code": "sanitizer.credential_detected",
                "message": "a credential was detected",
            }],
        });
        assert!(
            !validator.is_valid(&missing_hint),
            "a violation without a remediation_hint cannot drive self-repair, so it is rejected"
        );
    }

    #[test]
    fn local_ipc_schemas_reject_unknown_endpoints_and_sources() {
        let schema: serde_json::Value =
            serde_json::from_str::<serde_json::Value>(LOCAL_IPC_REQUEST_SCHEMA)
                .expect("the committed schema is JSON");
        let validator = jsonschema::validator_for(&schema).expect("the committed schema compiles");

        let unknown_endpoint = serde_json::json!({
            "type": "stage2_submit_summary",
            "data": {"session_id": "sess-9"},
        });
        assert!(
            !validator.is_valid(&unknown_endpoint),
            "the request union is closed: only the five declared endpoints exist"
        );

        let schema: serde_json::Value =
            serde_json::from_str::<serde_json::Value>(IPC_VALIDATION_ERROR_SCHEMA)
                .expect("the committed schema is JSON");
        let validator = jsonschema::validator_for(&schema).expect("the committed schema compiles");
        let unknown_source = serde_json::json!({
            "status": 422,
            "session_id": "sess-9",
            "violations": [{
                "source": "lint",
                "field_path": "a.b",
                "code": "lint.unused",
                "message": "an unknown validator",
                "remediation_hint": "delete the field",
            }],
        });
        assert!(
            !validator.is_valid(&unknown_source),
            "only schema, dag, report, and sanitizer violations exist"
        );
    }
}
