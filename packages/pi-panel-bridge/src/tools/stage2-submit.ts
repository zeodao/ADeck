// `submit_stage2_explore` and `submit_stage2_compare` — the in-turn self-repair loop.
//
// The Worker's `local_ipc` runs the `panel-protocol` validators and the three-layer sanitizer
// *before* anything is forwarded to the Hub, and answers `422` with a `ViolationEntry` per problem.
// Returning that as an ordinary tool result would end the turn and lose the agent's exploration
// context (`docs/specs/m6-agent-plugins.md` §Problem Statement 3). So a rejection comes back as
// `{ isError: true, content: [...] }`: `pi` sees a failed tool call, reads the exact field paths and
// remediation hints, fixes the JSON, and calls the tool again — same conversation, same turn budget.
//
// Success means the Worker accepted and scrubbed the artifact; there is nothing for the agent to do
// but continue, so the success text stays short.

import { type Static, Type } from "typebox";

import type { IpcTransport, ViolationEntry } from "../ipc-client.ts";
import type { ToolDefinition, ToolExecutionResult } from "../pi-api.ts";
import { formatViolations } from "../violations.ts";

/** `POST /ipc/v1/stage2/submit-explore` (`panel-protocol::LocalIpcProtocol`). */
export const STAGE2_SUBMIT_EXPLORE_ENDPOINT = "/ipc/v1/stage2/submit-explore";

/** `POST /ipc/v1/stage2/submit-compare`. */
export const STAGE2_SUBMIT_COMPARE_ENDPOINT = "/ipc/v1/stage2/submit-compare";

/** What both Stage 2 submission tools hand back. */
export interface Stage2SubmitDetails {
  readonly accepted: boolean;
  readonly response?: unknown;
  readonly violations?: readonly ViolationEntry[];
}

/** What a Stage 2 submission tool needs. */
export interface Stage2SubmitOptions {
  readonly client: IpcTransport;
  /** `PANEL_SESSION_ID`; the Worker rejects a submission that does not echo it. */
  readonly sessionId: string;
}

const contractItemKindSchema = Type.Union(
  [
    Type.Literal("struct"),
    Type.Literal("enum"),
    Type.Literal("trait"),
    Type.Literal("function"),
    Type.Literal("type_alias"),
  ],
  { description: "Kind of the declared public contract item." },
);

const publicContractFactSchema = Type.Object(
  {
    path: Type.String({ description: "`<REPO_ROOT>/…` path of the declaring file." }),
    item_kind: contractItemKindSchema,
    signature: Type.String({ description: "The signature, without any body." }),
  },
  { description: "A single public contract signature in the sanitized facts." },
);

const sanitizedRepoFactsSchema = Type.Object(
  {
    brief_id: Type.String({ description: "The requirement these facts were extracted for." }),
    head_commit_sha: Type.String({ description: "Commit the facts were extracted at." }),
    public_contracts: Type.Array(publicContractFactSchema, {
      description: "Public contract facts for the targeted modules (signatures only, no bodies).",
    }),
    constraints_and_debt: Type.Array(Type.String(), {
      description: "Architectural constraints and known debt the solution must accommodate.",
    }),
  },
  { description: "Requirement-specific objective facts extracted during Stage 2.1, under 24 KB." },
);

const assumptionProvenanceSchema = Type.Union(
  [Type.Literal("verified_in_repo"), Type.Literal("inferred")],
  { description: "How a proposal premise was established." },
);

const proposalAssumptionSchema = Type.Object({
  statement: Type.String({ description: "The premise itself." }),
  provenance: assumptionProvenanceSchema,
});

const riskMitigationSchema = Type.Object({
  risk: Type.String({ description: "The risk." }),
  mitigation: Type.String({ description: "How the proposal mitigates it." }),
});

const scopeComplexitySchema = Type.Union(
  [Type.Literal("small"), Type.Literal("medium"), Type.Literal("large")],
  { description: "Coarse complexity class of a proposed change." },
);

const estimatedScopeSchema = Type.Object({
  complexity: scopeComplexitySchema,
  modules_touched: Type.Array(Type.String(), {
    description: "`<REPO_ROOT>/…` modules the change would touch.",
  }),
  estimated_ticket_count: Type.Integer({
    minimum: 0,
    description: "Rough number of Stage 3 tickets expected.",
  }),
});

const proposalBodySchema = Type.Object(
  {
    understanding: Type.String({ description: "The author's restatement of the requirement." }),
    architecture_changes: Type.Array(Type.String(), {
      description: "Proposed architectural changes.",
    }),
    interface_and_data_flow: Type.String({
      description: "Interfaces and the data flow between them.",
    }),
    ux_or_interaction_design: Type.String({
      description: "UX or interaction consequences of the change.",
    }),
    assumptions: Type.Array(proposalAssumptionSchema, {
      description: "Explicit premises, each tagged with its provenance.",
    }),
    risks_and_mitigations: Type.Array(riskMitigationSchema, {
      description: "Risks with their mitigations.",
    }),
    estimated_scope: estimatedScopeSchema,
  },
  { description: "A `ProposalBody` shared by WorkerProposal, McpProposal, and SynthesizedProposal." },
);

const realityVerdictSchema = Type.Union(
  [
    Type.Literal("verified"),
    Type.Literal("conflict"),
    Type.Literal("infeasible"),
    Type.Literal("missing_dep"),
  ],
  { description: "The verdict of a Stage 2.3 reality check." },
);

const realityCheckItemSchema = Type.Object({
  assumption: Type.String({ description: "The external assumption being checked." }),
  verdict: realityVerdictSchema,
  code_reference: Type.String({ description: "`<REPO_ROOT>/path:line` evidence for the verdict." }),
  note: Type.String({ description: "Optional explanation (empty string if none)." }),
});

const adoptedIdeaSchema = Type.Object({
  idea: Type.String({ description: "The adopted idea." }),
  rationale: Type.String({ description: "Why it improves the synthesized proposal." }),
});

const rejectedIdeaSchema = Type.Object({
  idea: Type.String({ description: "The rejected idea." }),
  code_reference: Type.String({ description: "`<REPO_ROOT>/path:line` evidence of the conflict." }),
  reason: Type.String({ description: "Why the evidence defeats the idea." }),
});

const ticketDraftItemSchema = Type.Object({
  ticket_id: Type.String({ description: "Ticket identifier, unique within the draft." }),
  title: Type.String({ description: "Short human-facing title." }),
  objective: Type.String({ description: "What the ticket must accomplish." }),
  depends_on: Type.Array(Type.String(), {
    description: "Ticket identifiers this ticket waits on.",
  }),
  owned_paths: Type.Array(Type.String(), {
    description: "Glob patterns this ticket exclusively owns (no overlaps across parallel tickets).",
  }),
  shared_readonly_paths: Type.Array(Type.String(), {
    description: "Paths the ticket may read but not write.",
  }),
  verify_cmds: Type.Array(Type.String(), {
    description: "Commands that must pass before the ticket may reach Succeeded.",
  }),
  acceptance_criteria: Type.Array(Type.String(), {
    description: "Observable criteria the ticket must satisfy.",
  }),
});

const ticketDagDraftSchema = Type.Object({
  brief_id: Type.String({ description: "The requirement this graph implements." }),
  tickets: Type.Array(ticketDraftItemSchema, { description: "The draft tickets." }),
});

const openQuestionSchema = Type.Object({
  question_id: Type.String({
    description: "Question identifier, stable across rounds for the same brief.",
  }),
  question: Type.String({ description: "The question text." }),
  options: Type.Array(Type.String(), { description: "The answers offered to the Commander." }),
  mandatory: Type.Boolean({
    description: "When true, Approve & Freeze Spec stays blocked until answered.",
  }),
  recommended: Type.Optional(
    Type.Union([Type.String(), Type.Null()], {
      default: null,
      description: "Optional recommended option from the exploring agent.",
    }),
  ),
  allow_custom_answer: Type.Optional(
    Type.Boolean({
      default: false,
      description: "Whether the Commander may enter a custom free-text answer in addition to `options`.",
    }),
  ),
  answer: Type.Optional(
    Type.Union([Type.String(), Type.Null()], {
      description: "The Commander's answer, once given (null or omitted before answered).",
    }),
  ),
});

const glossaryEntryDraftSchema = Type.Object(
  {
    term: Type.String({ description: "Canonical domain term." }),
    definition: Type.String({ description: "Concise definition for `GLOSSARY.md`." }),
    section: Type.Optional(
      Type.Union([Type.String(), Type.Null()], {
        description: "Optional section heading in `GLOSSARY.md`.",
      }),
    ),
  },
  { description: "One proposed addition or update to `GLOSSARY.md` produced during Stage 2 `/grill-with-docs`." },
);

const adrDraftSchema = Type.Object(
  {
    filename: Type.String({
      description: "Target filename under `docs/adr/` (e.g. `0016-short-slug.md`).",
    }),
    title: Type.String({ description: "Human-facing ADR title." }),
    status: Type.Optional(
      Type.String({
        default: "",
        description: "ADR status (e.g. `proposed` or `accepted`).",
      }),
    ),
    context: Type.String({ description: "Context and problem statement." }),
    decision: Type.String({ description: "Chosen decision." }),
    consequences: Type.Optional(
      Type.Array(Type.String(), {
        default: [],
        description: "Expected consequences.",
      }),
    ),
  },
  { description: "One proposed Architecture Decision Record (`docs/adr/NNNN-*.md`) drafted during Stage 2." },
);

const domainDocDraftSchema = Type.Object(
  {
    glossary_updates: Type.Optional(
      Type.Array(glossaryEntryDraftSchema, {
        default: [],
        description: "Proposed additions or updates to `GLOSSARY.md`.",
      }),
    ),
    adr_drafts: Type.Optional(
      Type.Array(adrDraftSchema, {
        default: [],
        description: "Proposed Architecture Decision Records under `docs/adr/`.",
      }),
    ),
  },
  { description: "Stage 2 `/grill-with-docs` domain documentation updates (`GLOSSARY.md` + `docs/adr/`)." },
);

const comparisonReportSchema = Type.Object(
  {
    schema_version: Type.String({ description: "Always `1.0.0` (STAGE2_SCHEMA_VERSION)." }),
    project_id: Type.String({ description: "Owning project identifier." }),
    brief_id: Type.String({ description: "The requirement this round belongs to." }),
    proposal_round: Type.Integer({
      minimum: 0,
      description: "1-based Stage 2 round this report was produced in.",
    }),
    parent_round: Type.Optional(
      Type.Union([Type.Integer({ minimum: 0 }), Type.Null()], {
        description: "The round this one supersedes, or null for round 1.",
      }),
    ),
    head_commit_sha: Type.String({ description: "Commit the round explored." }),
    fast_track: Type.Boolean({ description: "Mirrors RequirementBrief::fast_track." }),
    degraded_single_proposal: Type.Optional(
      Type.Boolean({
        default: false,
        description: "True only when external proposal failed and Worker fell back to single proposal.",
      }),
    ),
    worker_proposal: proposalBodySchema,
    mcp_proposal: Type.Optional(
      Type.Union([proposalBodySchema, Type.Null()], {
        description: "The blind external proposal; null in fast-track or degraded single-proposal mode.",
      }),
    ),
    reality_checks: Type.Array(realityCheckItemSchema, {
      description: "Reality checks of the external proposal's assumptions.",
    }),
    mcp_steelman_strengths: Type.Array(Type.String(), {
      description: "Genuine strengths of the external proposal, stated as plain strings.",
    }),
    adopted_from_mcp: Type.Array(adoptedIdeaSchema, {
      description: "External ideas adopted into the synthesis.",
    }),
    rejected_from_mcp: Type.Array(rejectedIdeaSchema, {
      description: "External ideas rejected with `<REPO_ROOT>/path:line` evidence.",
    }),
    synthesized_proposal: proposalBodySchema,
    execution_plan: ticketDagDraftSchema,
    open_questions: Type.Array(openQuestionSchema, {
      description:
        "Normally [] because requirement Q&A is completed in /grill-with-docs before comparison; only include items if a new critical ambiguity emerged during MCP comparison.",
    }),
    domain_doc_draft: Type.Optional(
      Type.Union([domainDocDraftSchema, Type.Null()], {
        default: null,
        description: "Optional `/grill-with-docs` domain doc updates (`GLOSSARY.md` + `docs/adr/`).",
      }),
    ),
  },
  { description: "The complete Stage 2 decision package submitted by the Worker." },
);

const exploreParameters = Type.Object({
  brief_id: Type.String({ description: "The RequirementBrief being explored." }),
  proposal_round: Type.Integer({ minimum: 1, description: "1-based Stage 2 round being explored." }),
  head_commit_sha: Type.String({
    description: "Commit the read-only snapshot worktree is detached at.",
  }),
  repo_facts: sanitizedRepoFactsSchema,
  worker_proposal: proposalBodySchema,
  grill_questions: Type.Optional(
    Type.Array(openQuestionSchema, {
      description:
        "/grill-with-docs questions for the Commander during the multi-round pre-spec Q&A session (pass [] if no open questions remain; Stage 2.1 still pauses for Commander review before blind MCP / comparison).",
    }),
  ),
  exposed_files: Type.Optional(
    Type.Array(Type.String(), {
      description:
        "Additional `<REPO_ROOT>/...` file paths inspected and exposed during this exploration round.",
    }),
  ),
  domain_doc_draft: Type.Optional(
    Type.Union([domainDocDraftSchema, Type.Null()], {
      default: null,
      description: "Optional `/grill-with-docs` domain doc updates (`GLOSSARY.md` + `docs/adr/`).",
    }),
  ),
});

const compareParameters = Type.Object({
  brief_id: Type.String({ description: "The requirement being compared." }),
  proposal_round: Type.Integer({ minimum: 1, description: "1-based Stage 2 round being compared." }),
  head_commit_sha: Type.String({
    description: "Commit the read-only snapshot worktree is detached at.",
  }),
  report: comparisonReportSchema,
});

type ExploreParams = Static<typeof exploreParameters>;
type CompareParams = Static<typeof compareParameters>;

/** `submit_stage2_explore`, registered when `PANEL_PROFILE === "stage2_explore"`. */
export function createSubmitExploreTool(
  options: Stage2SubmitOptions,
): ToolDefinition<typeof exploreParameters, Stage2SubmitDetails> {
  return {
    name: "submit_stage2_explore",
    label: "submit_stage2_explore",
    description: [
      "Submit this Stage 2.1 exploration result: the sanitized repository facts plus your own proposal.",
      "The Worker validates and sanitizes it synchronously. If it answers with violations the call returns as an error naming every offending field path and the fix for each; correct them and call this tool again in the same turn — do not end the turn.",
      "Never include credentials, private IPs/hostnames, absolute local paths, or implementation code bodies (>15 contiguous lines): the sanitizer rejects them.",
    ].join(" "),
    parameters: exploreParameters,
    executionMode: "sequential",
    async execute(
      _toolCallId: string,
      params: ExploreParams,
    ): Promise<ToolExecutionResult<Stage2SubmitDetails>> {
      return await submit(options, {
        toolName: "submit_stage2_explore",
        endpoint: STAGE2_SUBMIT_EXPLORE_ENDPOINT,
        kind: "stage2_submit_explore",
        data: {
          session_id: options.sessionId,
          brief_id: params.brief_id,
          proposal_round: params.proposal_round,
          head_commit_sha: params.head_commit_sha,
          repo_facts: params.repo_facts,
          worker_proposal: params.worker_proposal,
          ...(params.grill_questions !== undefined
            ? { grill_questions: params.grill_questions }
            : {}),
          ...(params.exposed_files !== undefined ? { exposed_files: params.exposed_files } : {}),
          ...(params.domain_doc_draft !== undefined
            ? { domain_doc_draft: params.domain_doc_draft }
            : {}),
        },
        successText:
          "The Worker accepted the exploration submission and scrubbed it for the Hub. Stage 2.1 is complete for this round: conclude Stage 2.1 now and end your turn — do not keep exploring and do not submit again unless the Worker reports a violation.",
      });
    },
  };
}

/** `submit_stage2_compare`, registered when `PANEL_PROFILE === "stage2_compare"`. */
export function createSubmitCompareTool(
  options: Stage2SubmitOptions,
): ToolDefinition<typeof compareParameters, Stage2SubmitDetails> {
  return {
    name: "submit_stage2_compare",
    label: "submit_stage2_compare",
    description: [
      "Submit this Stage 2.3 comparison report, including the synthesized proposal and the TicketDAGDraft execution plan.",
      "The Worker validates the report, the ticket DAG (cycles, owned_paths collisions, <REPO_ROOT>/path:line evidence for every rejected idea) and the sanitizer synchronously. Violations come back as an error naming every field path and its fix; repair and call this tool again in the same turn.",
    ].join(" "),
    parameters: compareParameters,
    executionMode: "sequential",
    async execute(
      _toolCallId: string,
      params: CompareParams,
    ): Promise<ToolExecutionResult<Stage2SubmitDetails>> {
      return await submit(options, {
        toolName: "submit_stage2_compare",
        endpoint: STAGE2_SUBMIT_COMPARE_ENDPOINT,
        kind: "stage2_submit_compare",
        data: {
          session_id: options.sessionId,
          brief_id: params.brief_id,
          proposal_round: params.proposal_round,
          head_commit_sha: params.head_commit_sha,
          report: params.report,
        },
        successText:
          "The Worker accepted the comparison submission and scrubbed it for the Hub. The Commander now decides on the spec gate.",
      });
    },
  };
}

interface Submission {
  readonly toolName: string;
  readonly endpoint: string;
  readonly kind: string;
  readonly data: unknown;
  readonly successText: string;
}

/** One POST, classified into a tool result: success text, or every violation as an error. */
async function submit(
  options: Stage2SubmitOptions,
  submission: Submission,
): Promise<ToolExecutionResult<Stage2SubmitDetails>> {
  if (options.sessionId.trim().length === 0) {
    // Nothing to correct: the Worker would answer 422 "the submission carries no PANEL_SESSION_ID",
    // which is not a violation the model can repair in-turn. Say so instead of spending a turn.
    return {
      content: [
        {
          type: "text",
          text: `${submission.toolName} needs PANEL_SESSION_ID: this session was not spawned by panel-worker, so there is no Stage 2 run to submit to. Stop and report the misconfigured session.`,
        },
      ],
      details: { accepted: false },
      isError: true,
    };
  }

  const outcome = await options.client.post(submission.endpoint, submission.kind, submission.data);

  switch (outcome.kind) {
    case "accepted":
      return {
        content: [{ type: "text", text: submission.successText }],
        details: { accepted: true, response: outcome.body },
      };
    case "violations":
      return {
        content: [{ type: "text", text: formatViolations(submission.toolName, outcome.violations) }],
        details: { accepted: false, violations: outcome.violations },
        isError: true,
      };
    case "rejected":
      return {
        content: [
          {
            type: "text",
            text: `${submission.toolName} could not reach the Worker's validator: ${outcome.message}. Fix the local condition (usually a stale PANEL_IPC_TOKEN or a Worker that is not running) before resubmitting.`,
          },
        ],
        details: { accepted: false },
        isError: true,
      };
    case "transport_error":
      return {
        content: [
          {
            type: "text",
            text: `${submission.toolName} could not reach the Worker: ${outcome.message}. The submission was not validated; stop and report the IPC failure instead of assuming it succeeded.`,
          },
        ],
        details: { accepted: false },
        isError: true,
      };
  }
}
