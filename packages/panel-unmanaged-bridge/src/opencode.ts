import { randomUUID } from "node:crypto";
import { basename } from "node:path";

import {
  type AgentRunState,
  discoverIpcCoordinates,
  executeAskHumanDecision,
  executeNotifyHuman,
  type IpcCoordinates,
  postIpc,
} from "./transport.ts";

export interface OpenCodePluginOptions {
  readonly env?: NodeJS.ProcessEnv;
  readonly homeDir?: string;
  readonly cwd?: string;
  readonly pid?: number;
  readonly now?: () => number;
  readonly heartbeatIntervalMs?: number;
}

export interface OpenCodeToolDef {
  readonly description: string;
  readonly parameters: Record<string, unknown>;
  execute(args: Record<string, unknown>, context?: { readonly sessionID?: string }): Promise<string>;
}

export interface OpenCodePluginResult {
  readonly tool: {
    readonly ask_human_decision: OpenCodeToolDef;
    readonly notify_human: OpenCodeToolDef;
  };
  event(input: {
    readonly event: {
      readonly type: string;
      readonly properties?: Record<string, unknown>;
    };
  }): Promise<void>;
  readonly "tool.execute.before": (input: {
    readonly tool: string;
    readonly sessionID?: string;
    readonly callID?: string;
  }) => Promise<void>;
  readonly "tool.execute.after": (input: {
    readonly tool: string;
    readonly sessionID?: string;
    readonly callID?: string;
  }) => Promise<void>;
  shutdown(): Promise<void>;
}

export async function createOpenCodePanelPlugin(
  ctx: { readonly directory?: string; readonly worktree?: string } = {},
  options: OpenCodePluginOptions = {},
): Promise<OpenCodePluginResult> {
  const env = options.env ?? process.env;
  const cwd = options.cwd ?? ctx.worktree ?? ctx.directory ?? process.cwd();
  const pid = options.pid ?? process.pid;
  const now = options.now ?? Date.now;
  const sessionLabel = basename(cwd) || "opencode";
  const coordsResolver = (): IpcCoordinates | undefined => discoverIpcCoordinates(env, options.homeDir);

  let sessionId = `opencode-${randomUUID()}`;
  let seqId = 0;
  let state: AgentRunState = "starting";
  let activeTool: string | null = null;
  let toolCallId: string | null = null;
  let toolStartedAtMs: number | null = null;
  let turnStartedAtMs: number | undefined;
  let stopped = false;
  const assistantMessageIds = new Set<string>();
  const assistantParts = new Map<string, Map<string, string>>();
  let latestAssistantMessageId: string | undefined;

  const extractTurnSummary = (fallbackSummary: unknown): string | undefined => {
    const orderedIds = [...assistantMessageIds];
    for (let i = orderedIds.length - 1; i >= 0; i -= 1) {
      const msgId = orderedIds[i];
      if (!msgId) {
        continue;
      }
      const parts = assistantParts.get(msgId);
      if (!parts || parts.size === 0) {
        continue;
      }
      const joined = [...parts.values()]
        .map((t) => t.trim())
        .filter((t) => t.length > 0)
        .join("\n");
      if (joined.length > 0) {
        return joined;
      }
    }
    return typeof fallbackSummary === "string" && fallbackSummary.trim().length > 0
      ? fallbackSummary.trim()
      : undefined;
  };

  const resetTurnBuffer = (): void => {
    assistantMessageIds.clear();
    assistantParts.clear();
    latestAssistantMessageId = undefined;
  };

  const sendHeartbeat = async (
    nextState: AgentRunState,
    extra: {
      readonly last_turn_duration_ms?: number;
      readonly turn_summary?: string;
    } = {},
  ): Promise<void> => {
    const coords = coordsResolver();
    if (!coords) {
      return;
    }
    state = nextState;
    seqId += 1;
    await postIpc(coords, "/ipc/v1/unmanaged/heartbeat", "unmanaged_heartbeat", {
      session_id: sessionId,
      agent_kind: "opencode",
      pid,
      cwd,
      session_label: sessionLabel,
      state: nextState,
      active_tool: activeTool,
      ...(toolCallId === null ? {} : { tool_call_id: toolCallId }),
      ...(toolStartedAtMs === null ? {} : { tool_started_at_ms: toolStartedAtMs }),
      ...(extra.last_turn_duration_ms === undefined
        ? {}
        : { last_turn_duration_ms: extra.last_turn_duration_ms }),
      ...(extra.turn_summary === undefined ? {} : { turn_summary: extra.turn_summary }),
      seq_id: seqId,
      reported_at_ms: now(),
    });
  };

  const timer = setInterval(() => {
    if (!stopped) {
      void sendHeartbeat(state);
    }
  }, options.heartbeatIntervalMs ?? 15_000);
  timer.unref?.();

  const shutdown = async (): Promise<void> => {
    if (stopped) {
      return;
    }
    stopped = true;
    clearInterval(timer);
    activeTool = null;
    toolCallId = null;
    toolStartedAtMs = null;
    await sendHeartbeat("completed");
  };

  return {
    tool: {
      ask_human_decision: {
        description:
          "Ask the Commander a structured decision in Attention Inbox and wait for the chosen option.",
        parameters: {
          type: "object",
          required: ["question", "options", "recommended_option", "context"],
          properties: {
            question: { type: "string" },
            options: { type: "array", items: { type: "string" }, minItems: 1 },
            recommended_option: { type: "string" },
            context: { type: "string" },
          },
        },
        async execute(args, toolCtx) {
          const sid = toolCtx?.sessionID?.trim() || sessionId;
          sessionId = sid;
          await sendHeartbeat("awaiting_human");
          const result = await executeAskHumanDecision(coordsResolver(), {
            sessionId: sid,
            agentKind: "opencode",
            cwd,
            sessionLabel,
            question: String(args.question ?? ""),
            options: Array.isArray(args.options) ? args.options.map(String) : [],
            recommended_option: String(args.recommended_option ?? ""),
            context: String(args.context ?? ""),
            resolveCoords: coordsResolver,
          });
          await sendHeartbeat("running");
          if (result.isError) {
            throw new Error(result.text);
          }
          return result.text;
        },
      },
      notify_human: {
        description:
          "Send a non-blocking notification card to the Commander's Attention Inbox (L1-L3 sanitized).",
        parameters: {
          type: "object",
          required: ["title", "message"],
          properties: {
            title: { type: "string" },
            message: { type: "string" },
          },
        },
        async execute(args, toolCtx) {
          const sid = toolCtx?.sessionID?.trim() || sessionId;
          sessionId = sid;
          const result = await executeNotifyHuman(coordsResolver(), {
            sessionId: sid,
            agentKind: "opencode",
            cwd,
            sessionLabel,
            title: String(args.title ?? ""),
            message: String(args.message ?? ""),
          });
          if (result.isError) {
            throw new Error(result.text);
          }
          return result.text;
        },
      },
    },

    async event({ event }) {
      const info =
        typeof event.properties?.info === "object" && event.properties.info !== null
          ? (event.properties.info as Record<string, unknown>)
          : undefined;
      const propSessionId =
        typeof event.properties?.sessionID === "string"
          ? event.properties.sessionID
          : typeof info?.sessionID === "string"
            ? info.sessionID
            : event.type.startsWith("session.") && typeof info?.id === "string"
              ? info.id
              : undefined;
      if (propSessionId) {
        sessionId = propSessionId;
      }

      switch (event.type) {
        case "session.created":
          await sendHeartbeat("starting");
          break;
        case "message.updated": {
          if (turnStartedAtMs === undefined) {
            turnStartedAtMs = now();
          }
          if (info?.role === "assistant" && typeof info.id === "string") {
            assistantMessageIds.add(info.id);
            latestAssistantMessageId = info.id;
            if (Array.isArray(info.parts)) {
              const map = assistantParts.get(info.id) ?? new Map<string, string>();
              info.parts.forEach((rawPart, idx) => {
                if (typeof rawPart === "object" && rawPart !== null) {
                  const p = rawPart as Record<string, unknown>;
                  if (p.type === "text" && typeof p.text === "string") {
                    const partId = typeof p.id === "string" ? p.id : `idx-${idx}`;
                    map.set(partId, p.text);
                  }
                }
              });
              assistantParts.set(info.id, map);
            }
          }
          await sendHeartbeat("running");
          break;
        }
        case "message.part.updated": {
          if (turnStartedAtMs === undefined) {
            turnStartedAtMs = now();
          }
          const part =
            typeof event.properties?.part === "object" && event.properties.part !== null
              ? (event.properties.part as Record<string, unknown>)
              : (event.properties as Record<string, unknown> | undefined);
          const msgId =
            typeof part?.messageID === "string"
              ? part.messageID
              : typeof event.properties?.messageID === "string"
                ? event.properties.messageID
                : latestAssistantMessageId;
          if (
            msgId &&
            part?.type === "text" &&
            typeof part.text === "string" &&
            (assistantMessageIds.has(msgId) || part.role === "assistant")
          ) {
            assistantMessageIds.add(msgId);
            const map = assistantParts.get(msgId) ?? new Map<string, string>();
            const partId = typeof part.id === "string" ? part.id : `part-${map.size}`;
            map.set(partId, part.text);
            assistantParts.set(msgId, map);
          }
          break;
        }
        case "session.updated":
          if (turnStartedAtMs === undefined) {
            turnStartedAtMs = now();
          }
          await sendHeartbeat("running");
          break;
        case "session.idle": {
          const durationMs =
            turnStartedAtMs === undefined ? 0 : Math.max(0, now() - turnStartedAtMs);
          turnStartedAtMs = undefined;
          activeTool = null;
          toolCallId = null;
          toolStartedAtMs = null;
          const summary = extractTurnSummary(event.properties?.summary);
          resetTurnBuffer();
          await sendHeartbeat("idle", {
            last_turn_duration_ms: durationMs,
            ...(summary === undefined ? {} : { turn_summary: summary }),
          });
          break;
        }
        case "session.deleted":
          await shutdown();
          break;
        default:
          break;
      }
    },

    "tool.execute.before": async (input) => {
      if (input.sessionID) {
        sessionId = input.sessionID;
      }
      if (turnStartedAtMs === undefined) {
        turnStartedAtMs = now();
      }
      activeTool = input.tool;
      toolCallId = input.callID ?? null;
      toolStartedAtMs = now();
      await sendHeartbeat("running");
    },

    "tool.execute.after": async (input) => {
      if (input.sessionID) {
        sessionId = input.sessionID;
      }
      activeTool = null;
      toolCallId = null;
      toolStartedAtMs = null;
      await sendHeartbeat("running");
    },

    shutdown,
  };
}

export default createOpenCodePanelPlugin;
