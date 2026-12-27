// `ask_human_decision` — a Stage 3 agent's structured question for the Commander.
//
// Genuine ambiguity during implementation must not be guessed at, and it must not be asked as prose
// in a terminal nobody is watching. The tool posts to `POST /ipc/v1/human/ask`, which blocks until
// the Commander resolves the resulting `AttentionCard` in `panel-web` and answers with an
// `AttentionResolution` (`GLOSSARY.md` §5 `Agent Ask Identity`, `docs/adr/0006-…`).
//
// Two outcomes deserve care:
//
// * `resolution_kind: "superseded"` means no decision was made — `local_ipc` returns one when the ask
//   timed out or a new round obsoleted the card. That is reported as `isError: true` so the agent
//   never proceeds as if a human had chosen something.
// * a `422` is the Worker refusing the ask itself (no options, a recommendation outside the offered
//   options, a sanitizer leak). Same in-turn repair contract as the Stage 2 submissions.

import { randomUUID } from "node:crypto";
import { type Static, Type } from "typebox";

import { HUMAN_ASK_TIMEOUT_MS, type IpcTransport, type ViolationEntry } from "../ipc-client.ts";
import type { ToolDefinition, ToolExecutionResult } from "../pi-api.ts";
import { formatViolations } from "../violations.ts";

/** `POST /ipc/v1/human/ask`. */
export const HUMAN_ASK_ENDPOINT = "/ipc/v1/human/ask";

/** One answer the Commander recorded to a mandatory open question. */
export interface QuestionAnswer {
  readonly question_id: string;
  readonly answer: string;
}

/** `panel-protocol::AttentionResolution` — what the Commander decided. */
export interface AttentionResolution {
  readonly card_id: string;
  readonly resolution_kind: "resolved" | "superseded" | (string & {});
  readonly chosen_option_id?: string | null;
  readonly open_question_answers?: readonly QuestionAnswer[];
  readonly note?: string;
  readonly resolved_by?: string;
  readonly resolved_at_ms?: number;
}

/** What the ask tool hands back. */
export interface HumanAskDetails {
  readonly resolution?: AttentionResolution;
  readonly violations?: readonly ViolationEntry[];
}

/** What the ask tool needs. */
export interface HumanAskOptions {
  readonly client: IpcTransport;
  /** `PANEL_SESSION_ID` or unmanaged session id; the ask is addressed back to this session. */
  readonly sessionId: string;
  readonly ticketId?: string;
  /** Runtime of the asking unmanaged session (`"pi"`). */
  readonly agentKind?: "pi" | "opencode" | "antigravity";
  /** Working directory of the asking unmanaged session. */
  readonly cwd?: string;
  /** Human-readable session label. */
  readonly sessionLabel?: string;
  /** When true, generates an idempotent `client_ask_id` and retries on transient transport drop. */
  readonly unmanagedReconnect?: boolean;
  /** Called while the ask waits, so an unmanaged probe can report `awaiting_human`. */
  readonly onAwaitingHuman?: () => void;
  /** Called once the Worker answers, so the probe can report the session is running again. */
  readonly onAnswered?: () => void;
  /** How long to wait for the Commander; `local_ipc` itself waits 600 s. */
  readonly timeoutMs?: number;
}

const humanAskParameters = Type.Object({
  question: Type.String({
    description: "The single decision the Commander has to make. State it as a question, not as a status report.",
  }),
  options: Type.Array(Type.String(), {
    minItems: 1,
    description: "The answers offered. Every entry must be a non-empty label the Commander can pick.",
  }),
  recommended_option: Type.String({
    description: "The option you recommend; must be one of `options` verbatim.",
  }),
  context: Type.String({
    description: "The repository context the Commander needs to decide: what you found, what is ambiguous, and what each option costs.",
  }),
});

type HumanAskParams = Static<typeof humanAskParameters>;

/** `ask_human_decision`, registered for `implement_flow_orchestrator` sessions. */
export function createHumanAskTool(
  options: HumanAskOptions,
): ToolDefinition<typeof humanAskParameters, HumanAskDetails> {
  return {
    name: "ask_human_decision",
    label: "ask_human_decision",
    description: [
      "Ask the Commander a structured decision and wait for the answer.",
      "Use it when the ticket is genuinely ambiguous and guessing would be expensive: offer concrete options, recommend one, and give the context needed to choose.",
      "The call blocks until the Commander resolves the decision card in panel-web, then returns the chosen option.",
    ].join(" "),
    parameters: humanAskParameters,
    executionMode: "sequential",
    async execute(
      _toolCallId: string,
      params: HumanAskParams,
    ): Promise<ToolExecutionResult<HumanAskDetails>> {
      if (options.sessionId.trim().length === 0) {
        return {
          content: [
            {
              type: "text",
              text: "ask_human_decision needs PANEL_SESSION_ID: an ask is delivered back to the session that asked, and this pi session was not spawned by panel-worker. Stop and report the misconfigured session.",
            },
          ],
          details: {},
          isError: true,
        };
      }

      options.onAwaitingHuman?.();
      const clientAskId = options.unmanagedReconnect ? `ask-${randomUUID()}` : undefined;
      const payload = {
        session_id: options.sessionId,
        ...(clientAskId === undefined ? {} : { client_ask_id: clientAskId }),
        ...(options.agentKind === undefined ? {} : { agent_kind: options.agentKind }),
        ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
        ...(options.sessionLabel === undefined ? {} : { session_label: options.sessionLabel }),
        ticket_id: options.ticketId ?? null,
        question: params.question,
        options: params.options,
        recommended_option: params.recommended_option,
        context: params.context,
      };
      let outcome = await options.client.post(
        HUMAN_ASK_ENDPOINT,
        "human_ask",
        payload,
        { timeoutMs: options.timeoutMs ?? HUMAN_ASK_TIMEOUT_MS },
      );
      if (outcome.kind === "transport_error" && clientAskId !== undefined) {
        await new Promise((resolve) => setTimeout(resolve, 1_000));
        outcome = await options.client.post(
          HUMAN_ASK_ENDPOINT,
          "human_ask",
          payload,
          { timeoutMs: options.timeoutMs ?? HUMAN_ASK_TIMEOUT_MS },
        );
      }
      options.onAnswered?.();

      switch (outcome.kind) {
        case "accepted": {
          const resolution = extractResolution(outcome.body);
          if (resolution === undefined) {
            return {
              content: [
                {
                  type: "text",
                  text: "The Worker answered the ask without an `AttentionResolution`; treat the decision as unknown and stop.",
                },
              ],
              details: {},
              isError: true,
            };
          }
          const answerText = describeResolution(resolution);
          if (resolution.resolution_kind === "superseded") {
            return {
              content: [{ type: "text", text: answerText }],
              details: { resolution },
              isError: true,
            };
          }
          return { content: [{ type: "text", text: answerText }], details: { resolution } };
        }
        case "violations":
          return {
            content: [{ type: "text", text: formatViolations("ask_human_decision", outcome.violations) }],
            details: { violations: outcome.violations },
            isError: true,
          };
        case "rejected":
          return {
            content: [
              {
                type: "text",
                text: `ask_human_decision could not reach the Worker's decision inbox: ${outcome.message}. Do not guess an answer; report the IPC failure.`,
              },
            ],
            details: {},
            isError: true,
          };
        case "transport_error":
          return {
            content: [
              {
                type: "text",
                text: `ask_human_decision could not reach the Worker: ${outcome.message}. No human saw this question; stop and report the IPC failure.`,
              },
            ],
            details: {},
            isError: true,
          };
      }
    },
  };
}

/** The Commander's answer, phrased so the model can act on it without re-reading the payload. */
export function describeResolution(resolution: AttentionResolution): string {
  if (resolution.resolution_kind === "superseded") {
    return [
      "The question left the Commander's inbox without a decision (superseded) — no human answered.",
      `Note from the Worker: ${resolution.note ?? "(none)"}`,
      "Do not proceed as if a choice had been made: stop and report what is blocked.",
    ].join("\n");
  }

  const note = resolution.note?.trim();
  const isCustomDecision = resolution.chosen_option_id === "custom_decision";
  const lines = [
    isCustomDecision
      ? `Commander custom directive (instead of offered options): ${note || "(empty directive)"}`
      : `Commander decision: ${resolution.chosen_option_id ?? "(no option chosen)"}`,
    `Resolved by ${resolution.resolved_by ?? "unknown"} at ${resolution.resolved_at_ms ?? 0} (card ${resolution.card_id}).`,
  ];
  const answers = resolution.open_question_answers ?? [];
  if (answers.length > 0) {
    lines.push("Answers to the open questions:");
    for (const answer of answers) {
      lines.push(`  - ${answer.question_id}: ${answer.answer}`);
    }
  }
  if (!isCustomDecision && note !== undefined && note.length > 0) {
    lines.push(`Commander note: ${note}`);
  }
  return lines.join("\n");
}

function extractResolution(body: unknown): AttentionResolution | undefined {
  const record = typeof body === "object" && body !== null ? (body as Record<string, unknown>) : undefined;
  const data = record?.["data"];
  const dataRecord = typeof data === "object" && data !== null ? (data as Record<string, unknown>) : undefined;
  const resolution = dataRecord?.["resolution"];
  if (typeof resolution !== "object" || resolution === null) {
    return undefined;
  }
  const candidate = resolution as Record<string, unknown>;
  if (typeof candidate["card_id"] !== "string" || typeof candidate["resolution_kind"] !== "string") {
    return undefined;
  }
  return resolution as unknown as AttentionResolution;
}
