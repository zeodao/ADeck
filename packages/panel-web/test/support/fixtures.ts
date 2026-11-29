/**
 * Domain fixtures for the console's tests.
 *
 * They are built from M1's generated types, so a fixture cannot drift from the protocol without the
 * typecheck failing first.
 */
import type {
  AgentHeartbeatEvent,
  AttentionCard,
  AttentionKind,
  AttentionOption,
  AttentionTier,
  RepoBaselineFacts,
  RequirementBrief,
  Stage2SubState,
  TicketSpec,
  TicketStatus,
} from "../../../../schemas/typescript/panel-protocol";
import type {
  BriefDetailResponse,
  BriefSummary,
  ProjectResponse,
  QuickBatch,
  RoundResponse,
  TicketResponse,
} from "../../src/api/hub_rest";

/** The two labels a Tier 1 binary card offers. */
const APPROVE_REJECT: AttentionOption[] = [
  { option_id: "approve", label: "Approve", description: "accept the proposal" },
  { option_id: "reject", label: "Reject", description: "send it back for another round" },
];

/** An `AttentionCard` with sensible defaults; override whatever the test is about. */
export function attentionCard(overrides: Partial<AttentionCard> = {}): AttentionCard {
  return {
    brief_id: "brief-1",
    card_id: "card-1",
    created_at_ms: 1_000,
    kind: "stage2_spec_gate",
    options: APPROVE_REJECT,
    priority: {
      business_priority: 1,
      downstream_blocked_count: 6,
      quick_win_speed: 1,
      stage_weight: 2,
      wait_age_ms: 0,
    },
    priority_score: 45,
    project_id: "project-1",
    question: "Freeze this spec?",
    status: "open",
    tier: "tier_1",
    title: "Stage 2 spec gate",
    ...overrides,
  };
}

/** A `RequirementBrief`. */
export function requirementBrief(overrides: Partial<RequirementBrief> = {}): RequirementBrief {
  return {
    brief_id: "brief-1",
    constraints: ["no network access in tests"],
    created_at_ms: 1_000,
    fast_track: false,
    goal: "deliver the console state layer",
    project_id: "project-1",
    target_modules: ["packages/panel-web"],
    title: "Strongly-typed console",
    ...overrides,
  };
}

/** A `RepoBaselineFacts`, as a Worker uploads it. */
export function repoBaselineFacts(overrides: Partial<RepoBaselineFacts> = {}): RepoBaselineFacts {
  return {
    build_and_test_cmds: ["bash scripts/test-all.sh"],
    head_commit_sha: "958c7b4",
    module_topology: [{ depends_on: [], path: "crates/panel-hub", summary: "the Hub" }],
    project_id: "project-1",
    scanned_at_ms: 1_000,
    tech_stack: ["rust", "typescript"],
    ...overrides,
  };
}

/** A `BriefSummary` — a frozen requirement plus where Stage 2 stands. */
export function briefSummary(overrides: Partial<BriefSummary> = {}): BriefSummary {
  return {
    brief_id: "brief-1",
    project_id: "project-1",
    requirement: requirementBrief(),
    fast_track: false,
    stage2_substate: "worker_exploring",
    active_round: 1,
    ...overrides,
  };
}

/** A `ProjectResponse` with a Stage 1 baseline. */
export function projectResponse(overrides: Partial<ProjectResponse> = {}): ProjectResponse {
  return {
    project_id: "project-1",
    name: "panel",
    worker_id: "worker-1",
    current_stage: "discuss",
    baseline_commit_sha: "958c7b4",
    baseline_facts: repoBaselineFacts(),
    ...overrides,
  };
}

/** A `TicketSpec`, as a frozen DAG instantiates it. */
export function ticketSpec(overrides: Partial<TicketSpec> = {}): TicketSpec {
  return {
    acceptance_criteria: ["it works"],
    brief_id: "brief-1",
    depends_on: [],
    integration_branch: "panel/brief-1/integration",
    max_verify_retries: 3,
    objective: "deliver the ticket",
    owned_paths: ["packages/panel-web/src/api/**"],
    shared_readonly_paths: [],
    ticket_id: "ticket-1",
    title: "Ticket 1",
    verify_cmds: ["pnpm --filter panel-web typecheck"],
    ...overrides,
  };
}

/** A `TicketResponse`, as the ticket board renders it. */
export function ticketResponse(overrides: Partial<TicketResponse> = {}): TicketResponse {
  return {
    ticket_id: "ticket-1",
    status: "pending",
    depends_on: [],
    spec: ticketSpec(),
    integration_commit_sha: null,
    ...overrides,
  };
}

/** A `QuickBatch`, as the Hub's ranker groups homogeneous Tier 1 cards. */
export function quickBatch(overrides: Partial<QuickBatch> = {}): QuickBatch {
  return {
    batch_group_id: "batch_abc",
    project_id: "project-1",
    kind: "tier2_approval_gate",
    card_ids: ["card-1", "card-2"],
    ...overrides,
  };
}

/** One Stage 2 round, as the Spec Studio reads it. */
export function roundResponse(overrides: Partial<RoundResponse> = {}): RoundResponse {
  return {
    round: 1,
    head_commit_sha: "958c7b4",
    has_worker_proposal: true,
    mcp_task_id: "task-1",
    has_mcp_proposal: true,
    comparison_report: null,
    ...overrides,
  };
}

/** A `GET /api/v1/briefs/{brief_id}` reply. */
export function briefDetail(overrides: Partial<BriefDetailResponse> = {}): BriefDetailResponse {
  return {
    brief: briefSummary(),
    round: null,
    tickets: [],
    open_cards: [],
    ...overrides,
  };
}

/** An `AgentHeartbeatEvent`, the only thing the fleet map is built from. */
export function agentHeartbeat(overrides: Partial<AgentHeartbeatEvent> = {}): AgentHeartbeatEvent {
  return {
    active_tool: "read",
    managed: true,
    reported_at_ms: 5_000,
    session_id: "session-1",
    state: "running",
    ...overrides,
  };
}

/** Shorthand for a card's status/tier/kind at once, which most assertions vary together. */
export function cardWith(
  cardId: string,
  overrides: {
    status?: AttentionCard["status"];
    tier?: AttentionTier;
    kind?: AttentionKind;
    priority_score?: number;
    batch_group_id?: string | null;
  } = {},
): AttentionCard {
  return attentionCard({ card_id: cardId, ...overrides });
}

/** Re-exported so a test can name a stage sub-state without a second import. */
export type { Stage2SubState, TicketStatus };
