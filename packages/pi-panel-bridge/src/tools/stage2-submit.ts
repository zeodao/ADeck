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

const proposalBodySchema = Type.Record(Type.String(), Type.Unknown(), {
  description:
    "A `ProposalBody`: understanding, architecture_changes, interface_and_data_flow, ux_or_interaction_design, assumptions[{statement,provenance}], risks_and_mitigations[{risk,mitigation}], estimated_scope{complexity,modules_touched,estimated_ticket_count}.",
});

const exploreParameters = Type.Object({
  brief_id: Type.String({ description: "The RequirementBrief being explored." }),
  proposal_round: Type.Integer({ minimum: 1, description: "1-based Stage 2 round being explored." }),
  head_commit_sha: Type.String({
    description: "Commit the read-only snapshot worktree is detached at.",
  }),
  repo_facts: Type.Record(Type.String(), Type.Unknown(), {
    description:
      "A `SanitizedRepoFacts`: brief_id, head_commit_sha, public_contracts[{path,item_kind,signature}] (signatures only, no bodies), constraints_and_debt[]. Under 24 KB.",
  }),
  worker_proposal: proposalBodySchema,
});

const compareParameters = Type.Object({
  brief_id: Type.String({ description: "The requirement being compared." }),
  proposal_round: Type.Integer({ minimum: 1, description: "1-based Stage 2 round being compared." }),
  head_commit_sha: Type.String({
    description: "Commit the read-only snapshot worktree is detached at.",
  }),
  report: Type.Record(Type.String(), Type.Unknown(), {
    description:
      "A `ComparisonReport`: schema_version, project_id, brief_id, proposal_round, head_commit_sha, fast_track, worker_proposal, reality_checks[], mcp_steelman_strengths[], adopted_from_mcp[], rejected_from_mcp[] (each with a <REPO_ROOT>/path:line code_reference), synthesized_proposal, execution_plan (TicketDAGDraft), open_questions[].",
  }),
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
