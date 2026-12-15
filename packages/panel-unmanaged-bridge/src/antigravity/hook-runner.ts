import { readFileSync } from "node:fs";
import { basename } from "node:path";
import { fileURLToPath } from "node:url";

import {
  type AgentRunState,
  discoverIpcCoordinates,
  HOOK_FAIL_OPEN_TIMEOUT_MS,
  postIpc,
} from "../transport.ts";

export type AntigravityHookEventName =
  | "SessionStart"
  | "PreInvocation"
  | "PreToolUse"
  | "PostToolUse"
  | "Stop";

export interface AntigravityHookPayload {
  readonly hook_event_name?: AntigravityHookEventName | string;
  readonly conversationId?: string;
  readonly session_id?: string;
  readonly cwd?: string;
  readonly lastUserInput?: string;
  readonly tool_name?: string;
  readonly tool_call_id?: string;
  readonly stop_reason?: string;
  readonly turn_duration_ms?: number;
}

export interface HookRunnerOptions {
  readonly env?: NodeJS.ProcessEnv;
  readonly homeDir?: string;
  readonly pid?: number;
  readonly now?: () => number;
  readonly timeoutMs?: number;
}

function sanitizeLabel(raw: string | undefined, cwd: string): string {
  if (!raw) {
    return basename(cwd) || "antigravity";
  }
  const singleLine = raw.replace(/[\r\n]+/g, " ").trim();
  if (!singleLine) {
    return basename(cwd) || "antigravity";
  }
  return singleLine.length > 64 ? `${singleLine.slice(0, 61)}...` : singleLine;
}

export async function processAntigravityHook(
  payload: AntigravityHookPayload,
  options: HookRunnerOptions = {},
): Promise<Record<string, unknown>> {
  const coords = discoverIpcCoordinates(options.env ?? process.env, options.homeDir);
  if (!coords) {
    return {};
  }

  const now = (options.now ?? Date.now)();
  const sessionId =
    payload.conversationId?.trim() || payload.session_id?.trim() || `agy-hook-${process.ppid}`;
  const cwd = payload.cwd?.trim() || process.cwd();
  const sessionLabel = sanitizeLabel(payload.lastUserInput, cwd);
  const pid = options.pid ?? process.ppid;
  const seqId = Math.max(1, now);
  const timeoutMs = options.timeoutMs ?? HOOK_FAIL_OPEN_TIMEOUT_MS;

  let state: AgentRunState = "running";
  let activeTool: string | null = null;
  let toolStartedAtMs: number | undefined;
  let lastTurnDurationMs: number | undefined;

  switch (payload.hook_event_name) {
    case "SessionStart":
      state = "starting";
      break;
    case "PreInvocation":
      state = "running";
      break;
    case "PreToolUse":
      state = "running";
      activeTool = payload.tool_name?.trim() || "tool";
      toolStartedAtMs = now;
      break;
    case "PostToolUse":
      state = "running";
      activeTool = null;
      break;
    case "Stop":
      if (payload.stop_reason === "NO_TOOL_CALL" || payload.stop_reason === undefined) {
        state = "idle";
        lastTurnDurationMs = payload.turn_duration_ms ?? 0;
      } else {
        state = "running";
      }
      break;
    default:
      state = "running";
      break;
  }

  // Fail-open quickly so Antigravity is never blocked when panel-worker is offline.
  await postIpc(
    coords,
    "/ipc/v1/unmanaged/heartbeat",
    "unmanaged_heartbeat",
    {
      session_id: sessionId,
      agent_kind: "antigravity",
      pid,
      cwd,
      session_label: sessionLabel,
      state,
      active_tool: activeTool,
      ...(payload.tool_call_id ? { tool_call_id: payload.tool_call_id } : {}),
      ...(toolStartedAtMs === undefined ? {} : { tool_started_at_ms: toolStartedAtMs }),
      ...(lastTurnDurationMs === undefined ? {} : { last_turn_duration_ms: lastTurnDurationMs }),
      seq_id: seqId,
      reported_at_ms: now,
    },
    timeoutMs,
  );

  // Strict protojson output expected by Antigravity hooks.json.
  return {};
}

async function main(): Promise<void> {
  try {
    const raw = readFileSync(0, "utf8").trim();
    const payload = raw ? (JSON.parse(raw) as AntigravityHookPayload) : {};
    const out = await processAntigravityHook(payload);
    process.stdout.write(`${JSON.stringify(out)}\n`);
  } catch {
    process.stdout.write("{}\n");
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  void main();
}
