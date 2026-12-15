// `notify_human` — non-blocking notification from an unmanaged session to Attention Inbox.

import { type Static, Type } from "typebox";

import type { IpcTransport, ViolationEntry } from "../ipc-client.ts";
import type { ToolDefinition, ToolExecutionResult } from "../pi-api.ts";
import { formatViolations } from "../violations.ts";

/** `POST /ipc/v1/unmanaged/notify`. */
export const UNMANAGED_NOTIFY_ENDPOINT = "/ipc/v1/unmanaged/notify";

export interface NotifyHumanDetails {
  readonly notification_id?: string;
  readonly violations?: readonly ViolationEntry[];
}

export interface NotifyHumanOptions {
  readonly client: IpcTransport;
  readonly sessionId: string;
  readonly agentKind?: "pi" | "opencode" | "antigravity";
  readonly cwd?: string;
  readonly sessionLabel?: string;
}

const notifyHumanParameters = Type.Object({
  title: Type.String({
    minLength: 1,
    description: "Short notification title shown in Attention Inbox.",
  }),
  message: Type.String({
    minLength: 1,
    description: "Concise status or summary message for the Commander.",
  }),
});

type NotifyHumanParams = Static<typeof notifyHumanParameters>;

export function createNotifyHumanTool(
  options: NotifyHumanOptions,
): ToolDefinition<typeof notifyHumanParameters, NotifyHumanDetails> {
  return {
    name: "notify_human",
    label: "notify_human",
    description:
      "Send a non-blocking notification card to the Commander's Attention Inbox (subject to L1-L3 sanitization).",
    parameters: notifyHumanParameters,
    executionMode: "sequential",
    async execute(
      _toolCallId: string,
      params: NotifyHumanParams,
    ): Promise<ToolExecutionResult<NotifyHumanDetails>> {
      const outcome = await options.client.post(UNMANAGED_NOTIFY_ENDPOINT, "unmanaged_notify", {
        session_id: options.sessionId,
        ...(options.agentKind === undefined ? {} : { agent_kind: options.agentKind }),
        ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
        ...(options.sessionLabel === undefined ? {} : { session_label: options.sessionLabel }),
        title: params.title,
        message: params.message,
        reported_at_ms: Date.now(),
      });

      switch (outcome.kind) {
        case "accepted": {
          const data = (outcome.body as { data?: { notification_id?: string } } | undefined)?.data;
          const notificationId = data?.notification_id;
          return {
            content: [
              {
                type: "text",
                text: notificationId
                  ? `Notification sent (${notificationId}).`
                  : "Notification sent.",
              },
            ],
            details: notificationId ? { notification_id: notificationId } : {},
          };
        }
        case "violations":
          return {
            content: [{ type: "text", text: formatViolations("notify_human", outcome.violations) }],
            details: { violations: outcome.violations },
            isError: true,
          };
        case "rejected":
          return {
            content: [{ type: "text", text: `notify_human rejected: ${outcome.message}` }],
            details: {},
            isError: true,
          };
        case "transport_error":
          // Fail open without blocking local work when panel-worker is offline.
          return {
            content: [
              {
                type: "text",
                text: `panel-worker is unreachable (${outcome.message}); continuing locally without blocking.`,
              },
            ],
            details: {},
          };
      }
    },
  };
}
