/**
 * Domain fixtures for the console's tests.
 *
 * They are built from M1's generated types, so a fixture cannot drift from the protocol without the
 * typecheck failing first.
 */
import type {
  AcceptanceBundle,
  AgentHeartbeatEvent,
  AttentionCard,
  AttentionKind,
  AttentionOption,
  AttentionTier,
  ComparisonReport,
  OpenQuestion,
  ProposalBody,
  RealityCheckItem,
  RepoBaselineFacts,
  RequirementBrief,
  Stage2SubState,
  TicketDAGDraft,
  TicketDraftItem,
  TicketSpec,
  TicketStatus,
  WslMountWarningEvent,
} from "../../../../schemas/typescript/panel-protocol";
import type {
  AgentSessionResponse,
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
    stage: "specify",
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
    retry_count: 0,
    integration_commit_sha: null,
    ...overrides,
  };
}

/**
 * The sanitized Stage 4 `AcceptanceBundle`, as `panel-worker`'s `verify_loop` builds one and
 * `panel-hub` persists it (`briefs.acceptance_bundle_json`).
 */
export function acceptanceBundle(overrides: Partial<AcceptanceBundle> = {}): AcceptanceBundle {
  return {
    brief_id: "brief-1",
    project_id: "project-1",
    integration_branch: "panel/brief-1/integration",
    head_commit_sha: "c0ffee1",
    generated_at_ms: 9_000,
    file_diffs: [
      { path: "packages/panel-web/src/App.tsx", additions: 12, deletions: 3 },
      { path: "packages/panel-web/src/views/PipelineDagBoard.tsx", additions: 240, deletions: 0 },
    ],
    contract_diffs: [
      {
        path: "packages/panel-web/src/api/client.ts",
        item_path: "pub fn resolve_card",
        change: "signature_changed",
        before_signature: "fn resolve_card(card_id: &str)",
        after_signature: "fn resolve_card(card_id: &str, target_branch: Option<String>)",
      },
    ],
    ticket_reports: [
      {
        ticket_id: "T1",
        phase: "phase_a",
        passed: true,
        ran_at_ms: 8_000,
        results: [
          {
            command: "cargo clippy -p panel-web -- -D warnings",
            exit_code: 0,
            duration_ms: 1_200,
            log_tail: "",
          },
        ],
      },
    ],
    global_verify_report: {
      ticket_id: null,
      phase: "global_acceptance",
      passed: false,
      ran_at_ms: 8_500,
      results: [
        {
          command: "bash scripts/test-all.sh",
          exit_code: 2,
          duration_ms: 42_000,
          log_tail: "2 tests failed",
        },
      ],
    },
    ...overrides,
  };
}

/** A `QuickBatch`, as the Hub's ranker groups homogeneous Tier 1 cards. */
export function quickBatch(overrides: Partial<QuickBatch> = {}): QuickBatch {
  return {
    batch_group_id: "batch_abc",
    project_id: "project-1",
    kind: "stage3_blocked_question",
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

/** One row from `GET /api/v1/sessions`. */
export function agentSession(overrides: Partial<AgentSessionResponse> = {}): AgentSessionResponse {
  return {
    session_id: "session-1",
    worker_id: "worker-1",
    managed: true,
    state: "running",
    active_tool: "read",
    cwd: "<REPO_ROOT>",
    reported_at_ms: 5_000,
    ...overrides,
  };
}

/** A `WslMountWarningEvent`, as a Worker emits on a `/mnt/<drive>` repository. */
export function wslMountWarning(
  overrides: Partial<WslMountWarningEvent> = {},
): WslMountWarningEvent {
  return {
    code: "wsl_mnt_9p_path",
    detected_at_ms: 5_000,
    drive_letter: "c",
    message: "Repository is on a Windows 9P mount.",
    mount_root: "/mnt/c",
    remediation: "Clone the repository under the Linux filesystem (e.g. ~/src).",
    repo_path: "/mnt/c/work/panel",
    wsl_kernel: true,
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

/** A `ProposalBody`: the shape all three Stage 2 proposals share. */
export function proposalBody(overrides: Partial<ProposalBody> = {}): ProposalBody {
  return {
    architecture_changes: ["add packages/panel-web/src/views/SpecStudio.tsx"],
    assumptions: [
      { provenance: "verified_in_repo", statement: "the Hub streams SSE on /api/v1/events/stream" },
    ],
    estimated_scope: {
      complexity: "medium",
      estimated_ticket_count: 2,
      modules_touched: ["packages/panel-web"],
    },
    interface_and_data_flow: "views read PanelState; the client posts one decision per card",
    risks_and_mitigations: [
      { risk: "a superseded round keeps rendering", mitigation: "gate the report on the sub-state" },
    ],
    understanding: "the console needs a conclusion-first Stage 2 review screen",
    ux_or_interaction_design: "conclusion first, raw proposals behind a drawer",
    ...overrides,
  };
}

/** One `OpenQuestion` the report makes mandatory before the spec can be frozen. */
export function openQuestion(overrides: Partial<OpenQuestion> = {}): OpenQuestion {
  return {
    mandatory: true,
    options: ["own proposal", "external proposal"],
    question: "Which proposal owns the DAG?",
    question_id: "q-owner",
    ...overrides,
  };
}

/** One `RealityCheckItem`; `verdict` is what the stat bar counts. */
export function realityCheck(
  overrides: Partial<RealityCheckItem> = {},
): RealityCheckItem {
  return {
    assumption: "the Hub exposes one resolve route",
    code_reference: "<REPO_ROOT>/crates/panel-hub/src/web_api.rs:2248",
    note: "the route exists and routes Stage 2 options",
    verdict: "verified",
    ...overrides,
  };
}

/** One `TicketDraftItem` of a Stage 2 `TicketDAGDraft`. */
export function ticketDraftItem(overrides: Partial<TicketDraftItem> = {}): TicketDraftItem {
  return {
    acceptance_criteria: ["the view renders"],
    depends_on: [],
    objective: "deliver the Spec Studio",
    owned_paths: ["packages/panel-web/src/views/SpecStudio.tsx"],
    shared_readonly_paths: [],
    ticket_id: "T1",
    title: "Spec Studio view",
    verify_cmds: ["pnpm --filter panel-web test SpecStudio"],
    ...overrides,
  };
}

/** A two-ticket `TicketDAGDraft`, `T2` depending on `T1`. */
export function ticketDagDraft(overrides: Partial<TicketDAGDraft> = {}): TicketDAGDraft {
  return {
    brief_id: "brief-1",
    tickets: [
      ticketDraftItem(),
      ticketDraftItem({
        depends_on: ["T1"],
        objective: "wire the view into the shell",
        owned_paths: ["packages/panel-web/src/App.tsx"],
        ticket_id: "T2",
        title: "Shell wiring",
        verify_cmds: ["pnpm --filter panel-web typecheck"],
      }),
    ],
    ...overrides,
  };
}

/** A `ComparisonReport`: the Stage 2.3 artifact the Spec Studio reviews. */
export function comparisonReport(overrides: Partial<ComparisonReport> = {}): ComparisonReport {
  return {
    adopted_from_mcp: [
      { idea: "render the reality checks as one stat bar", rationale: "cheapest first read" },
    ],
    brief_id: "brief-1",
    execution_plan: ticketDagDraft(),
    fast_track: false,
    head_commit_sha: "958c7b4",
    mcp_proposal: proposalBody({ understanding: "MCP: split review from authoring" }),
    mcp_steelman_strengths: ["it names the round boundary explicitly"],
    open_questions: [
      openQuestion(),
      openQuestion({
        options: ["drawer", "second screen"],
        question: "Where do the raw proposals live?",
        question_id: "q-drawer",
      }),
    ],
    parent_round: null,
    project_id: "project-1",
    proposal_round: 1,
    reality_checks: [
      realityCheck(),
      realityCheck({
        assumption: "every Stage 2 option is a batch member",
        verdict: "conflict",
      }),
      realityCheck({
        assumption: "the console may read private source",
        verdict: "infeasible",
      }),
    ],
    rejected_from_mcp: [
      {
        code_reference: "<REPO_ROOT>/crates/panel-hub/src/web_api.rs:1899",
        idea: "post each Stage 2 decision to its own route",
        reason: "the Hub owns exactly one resolve route",
      },
    ],
    schema_version: "1",
    synthesized_proposal: proposalBody(),
    worker_proposal: proposalBody({ understanding: "Worker: one screen with tabs" }),
    ...overrides,
  };
}
