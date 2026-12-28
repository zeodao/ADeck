/**
 * The Hub's REST envelopes, as `panel-hub`'s Axum handlers serialize them.
 *
 * # Why this file exists next to M1's generated declarations
 *
 * `panel-protocol` (M1) owns every *domain* and *wire* type — `AttentionCard`, `RequirementBrief`,
 * `ComparisonReport`, `TicketDAGDraft`, `AcceptanceBundle`, `AgentHeartbeatEvent`, … — and
 * `schemas/typescript/panel-protocol.d.ts` is the single copy of them. `api/client.ts` re-exports
 * that contract for the views, and this module imports the handful of types it composes envelopes
 * from; no name is ever redeclared (`test/protocol_types.test.ts` enforces that mechanically).
 *
 * What M1 does not generate is the *HTTP envelope* around them: the page-level request/reply bodies
 * `panel-hub`'s `web_api` and `auth` modules define (`ProjectResponse`, `BriefDetailResponse`,
 * `AttentionInboxResponse`, `LoginResponse`, …). Those are Hub presentation shapes, so they live
 * here — each one built out of the generated domain types rather than restating them.
 *
 * @see crates/panel-hub/src/web_api.rs
 * @see crates/panel-hub/src/auth.rs
 */
import type {
  AcceptanceBundle,
  AgentRunState,
  AgentRuntimeKind,
  AttentionCard,
  AttentionKind,
  ComparisonReport,
  DomainDocDraft,
  HubCommandEnvelope,
  ImplementFlowLedgerSnapshot,
  OpenQuestion,
  QuestionAnswer,
  RepoBaselineFacts,
  RequirementBrief,
  SpecQueryResult,
  Stage2ChatTurn,
  Stage2GrillLedger,
  Stage2SpecSnapshot,
  Stage2SubState,
  Stage2TicketSummary,
  TicketDAGDraft,
  TicketSpec,
  TicketStatus,
  WorkflowStage,
} from "../../../../schemas/typescript/panel-protocol";

/**
 * M1-generated `AttentionCard` wire option constants (`panel_protocol::CARD_OPTION_CONSTANTS`,
 * ADR-0008 §7). Re-exported here so `App.tsx` and views consume the Rust-generated vocabulary
 * directly instead of redeclaring raw option strings.
 */
export {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_ACK_UNEXPECTED_STOP,
  CARD_OPTION_ACK_WORKER_OFFLINE,
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_CANCEL_BRIEF,
  CARD_OPTION_CONFLICT_RESOLVED_RETRY,
  CARD_OPTION_CONTINUE_GRILL,
  CARD_OPTION_CUSTOM_DECISION,
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
  CARD_OPTION_DISMISS_NOTICE,
  CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
  CARD_OPTION_FINISH_GRILL,
  CARD_OPTION_PREFLIGHT_COMMIT_ALL,
  CARD_OPTION_PREFLIGHT_RETRY_AFTER_MANUAL_CLEANUP,
  CARD_OPTION_PREFLIGHT_STASH_UNRELATED_AND_COMMIT_DOCS,
  CARD_OPTION_REFINE_MCP_SOLUTION,
  CARD_OPTION_REJECT_AND_RE_EXPLORE,
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_REPLY_UNMANAGED_PI,
  CARD_OPTION_RESOLVE_CONFLICT_WITH_AGENT,
  CARD_OPTION_RETRY_MCP,
  CARD_OPTION_RETRY_STAGE2_SESSION,
  CARD_OPTION_RETRY_WORKTREE_CLEANUP,
  CARD_OPTION_RETURN_TO_GRILL,
  CARD_OPTION_SNOOZE_LONG_TOOL,
  CARD_OPTION_STAGE3_COLD_RESUME,
  CARD_OPTION_STAGE4_REJECT_AND_REWORK,
  CARD_OPTION_TIER2_APPROVE,
  CARD_OPTION_TIER2_DENY,
  CARD_OPTION_WRAP_UP_GRILL,
} from "../../../../schemas/typescript/panel-protocol";

export type { Stage2ChatTurn, Stage2SpecSnapshot, Stage2TicketSummary };

/**
 * One group of homogeneous `Tier 1` cards a single click may resolve
 * (`panel-hub::attention_ranker::QuickBatch`, `GLOSSARY.md` §5).
 */
export interface QuickBatch {
  batch_group_id: string;
  project_id: string;
  kind: AttentionKind;
  /** The members, in inbox (priority) order. */
  card_ids: string[];
}

/** `GET /api/v1/attention-inbox`: open cards ranked by ROI, plus their Quick Batches. */
export interface AttentionInboxResponse {
  /** Open cards, strictly descending by `priority_score`. */
  cards: AttentionCard[];
  /** The homogeneous `Tier 1` groups, ordered by `batch_group_id`. */
  batches: QuickBatch[];
  generated_at_ms: number;
}

/** One project as the console lists it, with its Stage 1 baseline once a Worker uploaded one. */
export interface ProjectResponse {
  project_id: string;
  name: string;
  worker_id: string | null;
  current_stage: WorkflowStage;
  baseline_commit_sha: string | null;
  baseline_facts: RepoBaselineFacts | null;
  default_target_branch?: string;
  is_anonymous?: boolean;
}

/** How Stage 4 acceptance finalized (`local_merge` or `tag_archive`). */
export type AcceptedMode = "local_merge" | "tag_archive";

/** One frozen requirement brief, as the Spec Studio and ticket board read it. */
export interface BriefSummary {
  brief_id: string;
  project_id: string;
  requirement: RequirementBrief;
  fast_track: boolean;
  stage2_substate: Stage2SubState;
  /** The 1-based round in flight. */
  active_round: number;
  /** The macro `WorkflowStage` this brief owns (ADR-0011). */
  stage?: WorkflowStage;
  /** Unix ms timestamp when the brief was archived and its local worktrees reclaimed. */
  archived_at_ms?: number | null;
  /** Unix ms timestamp when Stage 4 acceptance finalized (merge or tag archive). */
  accepted_at_ms?: number | null;
  /** How Stage 4 acceptance finalized (`local_merge` or `tag_archive`), when accepted. */
  accepted_mode?: AcceptedMode | null;
}

/** `GET /api/v1/projects/{project_id}`: one project plus the briefs frozen against it. */
export interface ProjectDetailResponse {
  project: ProjectResponse;
  briefs: BriefSummary[];
}

/** One Stage 2 round, as the Spec Studio renders it. */
export interface RoundResponse {
  round: number;
  head_commit_sha: string | null;
  has_worker_proposal: boolean;
  mcp_task_id: string | null;
  has_mcp_proposal: boolean;
  comparison_report: ComparisonReport | null;
  grill_round?: number;
  grill_questions?: OpenQuestion[];
  grill_ledger?: Stage2GrillLedger | null;
  domain_doc_draft?: DomainDocDraft | null;
  chat_turns?: Stage2ChatTurn[];
  spec_snapshot?: Stage2SpecSnapshot | null;
}

/** Lifecycle outcome of one Stage 2 proposal round. */
export type RoundOutcome = "in_flight" | "frozen" | "superseded" | "cancelled";

/** Summary row for one Stage 2 proposal round (`GET /api/v1/briefs/{brief_id}/rounds`). */
export interface RoundSummary {
  round: number;
  head_commit_sha: string | null;
  grill_rounds: number;
  qa_count: number;
  has_comparison_report: boolean;
  outcome: RoundOutcome;
  decision: string | null;
}

/** `GET /api/v1/briefs/{brief_id}/rounds`: all Stage 2 rounds of a brief in ascending order. */
export interface RoundListResponse {
  rounds: RoundSummary[];
}

/** One ticket of a brief's DAG, as the ticket board renders it. */
export interface TicketResponse {
  ticket_id: string;
  status: TicketStatus;
  depends_on: string[];
  spec: TicketSpec;
  /**
   * The Hub's persisted Phase A/B repair count (`tickets.retry_count`). The board renders this and
   * never a count of its own; the Hub writes it from the count the Worker sends on each Phase A/B
   * retry edge (`TicketStatusChangedEvent.repair_count`, `docs/adr/0008` §2).
   */
  retry_count: number;
  integration_commit_sha: string | null;
}

/** `GET /api/v1/briefs/{brief_id}`: the round, the DAG and the open decisions of one brief. */
export interface BriefDetailResponse {
  brief: BriefSummary;
  round: RoundResponse | null;
  tickets: TicketResponse[];
  open_cards: AttentionCard[];
  implement_flow_ledger?: ImplementFlowLedgerSnapshot | null;
  spec_queries?: SpecQueryResult[];
}

/** `POST /api/v1/briefs/{brief_id}/spec-query` request body. */
export interface PostSpecQueryRequest {
  proposal_round?: number | null;
  question: string;
}

/** `POST /api/v1/briefs/{brief_id}/spec-query` reply once the command is enqueued. */
export interface SpecQueryAcceptedReply {
  query_id: string;
  brief_id: string;
  cmd_id: string;
}

/**
 * `GET /api/v1/briefs/{brief_id}/acceptance-bundle`: the persisted Stage 4 package.
 *
 * `bundle` is `null` until the Worker uploads one; the Hub answers `null` rather than an empty
 * bundle, because an empty bundle would read as "nothing changed, nothing to verify".
 */
export interface AcceptanceBundleResponse {
  brief_id: string;
  bundle: AcceptanceBundle | null;
}

/** `POST /api/v1/projects` request body. */
export interface CreateProjectRequest {
  name: string;
  worker_id?: string | null;
}

/** `PATCH /api/v1/projects/{project_id}` request body: rebind a project to another live Worker. */
export interface UpdateProjectRequest {
  worker_id: string;
}

/** One live agent session from `GET /api/v1/sessions` (ADR-0008 §4). */
export interface AgentSessionResponse {
  session_id: string;
  worker_id: string;
  managed: boolean;
  state: AgentRunState;
  active_tool: string | null;
  cwd: string | null;
  reported_at_ms: number;
  agent_kind?: AgentRuntimeKind | null;
  session_label?: string | null;
  tool_started_at_ms?: number | null;
}

/** `GET /api/v1/sessions` reply: live fleet snapshot. */
export interface SessionListResponse {
  sessions: AgentSessionResponse[];
}

/** `POST /api/v1/sessions/{session_id}/abort` request body. */
export interface AbortSessionRequest {
  reason?: string | null;
}

/** `POST /api/v1/sessions/{session_id}/feedback` request body (D-H8). */
export interface InjectFeedbackRequest {
  message: string;
}

/** Reply for `POST /api/v1/sessions/{session_id}/abort` and `/feedback`. */
export interface SessionActionReply {
  session_id: string;
  worker_id: string;
  cmd_id: string;
}

/** `POST /api/v1/projects/{project_id}/briefs` request body. */
export interface CreateBriefRequest {
  brief: RequirementBrief;
  head_commit_sha: string;
}

/** `POST /api/v1/projects/{project_id}/briefs` reply: the brief plus the directive it queued. */
export interface CreateBriefReply {
  brief: BriefSummary;
  command: HubCommandEnvelope;
}

/** `POST /api/v1/attention-inbox/{card_id}/resolve` request body. */
export interface ResolveCardRequest {
  chosen_option_id?: string | null;
  open_question_answers?: QuestionAnswer[];
  note?: string;
  /** The Commander's adjusted ticket graph, replacing the report's `execution_plan`. */
  ticket_dag?: TicketDAGDraft | null;
  /** The local branch a Stage 4 sign-off lands on. */
  target_branch?: string | null;
}

/** What one resolution did. */
export interface ResolveReply {
  card_id: string;
  chosen_option_id: string;
  resolved_card_ids: string[];
  dispatched_ticket_ids: string[];
}

/** `DELETE /api/v1/attention-inbox/{card_id}` reply. */
export interface DeleteCardReply {
  card_id: string;
  deleted: boolean;
}

/** `POST /api/v1/briefs/{brief_id}/cancel` response body. */
export interface CancelBriefReply {
  brief_id: string;
  stage: WorkflowStage;
  closed_card_ids: string[];
}

export interface ArchiveBriefReply {
  brief_id: string;
  archived_at_ms: number;
}

/** `POST /api/v1/attention-inbox/batch-resolve` request body. */
export interface BatchResolveRequest {
  batch_group_id: string;
  chosen_option_id?: string | null;
  /** Cards the Commander deselected: they stay open. */
  exclude_card_ids?: string[];
  note?: string;
  open_question_answers?: QuestionAnswer[];
}

/** What one Quick Batch decision did. */
export interface BatchResolveReply {
  batch_group_id: string;
  resolved_card_ids: string[];
  excluded_card_ids: string[];
}

/** `POST /api/v1/attention-inbox/dismiss-notices` request body. */
export interface DismissNoticesRequest {
  project_id?: string | null;
  card_ids?: string[];
}

/** `POST /api/v1/attention-inbox/dismiss-notices` reply. */
export interface DismissNoticesReply {
  resolved_card_ids: string[];
}

/** `POST /api/v1/auth/login` request body — the argument `PanelClient.login` takes. */
export interface LoginRequest {
  username: string;
  password: string;
}

/** What a successful login hands back besides the session cookie. */
export interface LoginResponse {
  user_id: string;
  username: string;
  /** Token to echo in `X-CSRF-Token` on every mutating request. */
  csrf_token: string;
  expires_at_ms: number;
}

/** `GET /api/v1/auth/session`: the same session description, for a reloaded tab. */
export interface SessionResponse {
  user_id: string;
  username: string;
  csrf_token: string;
  expires_at_ms: number;
}

/** `POST /api/v1/admin/worker-tokens` request body — the argument `PanelClient.issueWorkerToken` takes. */
export interface IssueWorkerTokenRequest {
  /** Human label for the workstation, e.g. `work-wsl-01`. */
  name: string;
}

/** The one-and-only reply carrying a Worker `Node Token` in plaintext. */
export interface IssueWorkerTokenResponse {
  worker_id: string;
  name: string;
  /** Plaintext `Node Token`; never retrievable again. */
  node_token: string;
  issued_at_ms: number;
}

/** One row of the Worker token console. */
export interface WorkerTokenSummary {
  worker_id: string;
  name: string;
  /** Last authenticated request, in Unix milliseconds; `null` until the Worker connects. */
  last_seen_at_ms: number | null;
  last_ack_seq_id: number;
  /** `active` or `revoked`. */
  status: string;
  revoked_at_ms: number | null;
}

/** `GET /api/v1/admin/worker-tokens` reply. */
export interface WorkerTokenList {
  /** Every registered Worker, revoked ones included. */
  workers: WorkerTokenSummary[];
}

/** `DELETE /api/v1/admin/worker-tokens/{worker_id}` reply. */
export interface RevokedWorkerToken {
  worker_id: string;
  revoked_at_ms: number;
}

/** `POST /api/v1/projects/{project_id}/inspect` reply. */
export interface InspectProjectReply {
  project_id: string;
  worker_id: string;
  queued: boolean;
}
