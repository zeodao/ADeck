import { closeSync, fstatSync, openSync, readFileSync, readSync } from "node:fs";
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
  readonly hookEventName?: AntigravityHookEventName | string;
  readonly hook_event_name?: AntigravityHookEventName | string;
  readonly conversationId?: string;
  readonly session_id?: string;
  readonly cwd?: string;
  readonly lastUserInput?: string;
  readonly toolCall?: {
    readonly id?: string;
    readonly name?: string;
  };
  readonly tool_name?: string;
  readonly tool_call_id?: string;
  readonly terminationReason?: string;
  readonly stop_reason?: string;
  readonly fullyIdle?: boolean;
  readonly transcriptPath?: string;
  readonly transcript_path?: string;
  readonly turnDurationMs?: number;
  readonly turn_duration_ms?: number;
}

export interface HookRunnerOptions {
  readonly env?: NodeJS.ProcessEnv;
  readonly homeDir?: string;
  readonly pid?: number;
  readonly now?: () => number;
  readonly timeoutMs?: number;
}

const MAX_TRANSCRIPT_TAIL_BYTES = 256 * 1024;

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

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : undefined;
}

function extractTextFromEntry(entry: Record<string, unknown>): string | undefined {
  const role =
    typeof entry.role === "string"
      ? entry.role
      : typeof entry.type === "string"
        ? entry.type
        : undefined;
  const nestedMsg = asRecord(entry.message);
  const effectiveRole = role ?? (typeof nestedMsg?.role === "string" ? nestedMsg.role : undefined);
  if (effectiveRole !== undefined && effectiveRole !== "assistant" && effectiveRole !== "model") {
    return undefined;
  }

  const content = entry.content ?? nestedMsg?.content ?? entry.text ?? entry.response;
  if (typeof content === "string") {
    const trimmed = content.trim();
    return trimmed.length > 0 ? trimmed : undefined;
  }
  const parts = Array.isArray(content)
    ? content
    : Array.isArray(entry.parts)
      ? entry.parts
      : Array.isArray(nestedMsg?.parts)
        ? nestedMsg.parts
        : undefined;
  if (parts) {
    const texts: string[] = [];
    for (const rawPart of parts) {
      const part = asRecord(rawPart);
      if (!part) {
        continue;
      }
      if (part.thought === true || part.type === "thinking" || part.type === "redacted_thinking") {
        continue;
      }
      if (part.type === "text" || part.type === undefined) {
        if (typeof part.text === "string" && part.text.trim().length > 0) {
          texts.push(part.text.trim());
        }
      }
    }
    if (texts.length > 0) {
      return texts.join("\n");
    }
  }
  return undefined;
}

export function extractLastAssistantFromTranscript(transcriptPath: string | undefined): string | undefined {
  if (!transcriptPath || !transcriptPath.trim()) {
    return undefined;
  }
  let fd: number | undefined;
  try {
    fd = openSync(transcriptPath.trim(), "r");
    const size = fstatSync(fd).size;
    if (size <= 0) {
      return undefined;
    }
    const readSize = Math.min(size, MAX_TRANSCRIPT_TAIL_BYTES);
    const offset = Math.max(0, size - readSize);
    const buf = Buffer.allocUnsafe(readSize);
    const bytesRead = readSync(fd, buf, 0, readSize, offset);
    const tail = buf.subarray(0, bytesRead).toString("utf8");
    const lines = tail.split(/\r?\n/);
    // If we started mid-line, drop the partial first line.
    const startIdx = offset > 0 ? 1 : 0;
    for (let i = lines.length - 1; i >= startIdx; i -= 1) {
      const line = lines[i]?.trim();
      if (!line) {
        continue;
      }
      try {
        const parsed = asRecord(JSON.parse(line));
        if (!parsed) {
          continue;
        }
        const text = extractTextFromEntry(parsed);
        if (text) {
          return text;
        }
      } catch {
        // Ignore malformed tail lines.
      }
    }
  } catch {
    return undefined;
  } finally {
    if (fd !== undefined) {
      try {
        closeSync(fd);
      } catch {
        // ignore
      }
    }
  }
  return undefined;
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
  const hookEventName = payload.hookEventName ?? payload.hook_event_name;
  const terminationReason = payload.terminationReason ?? payload.stop_reason;
  const toolName = payload.toolCall?.name?.trim() || payload.tool_name?.trim();
  const toolCallId = payload.toolCall?.id?.trim() || payload.tool_call_id?.trim();
  const transcriptPath = payload.transcriptPath ?? payload.transcript_path;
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
  let turnSummary: string | undefined;

  switch (hookEventName) {
    case "SessionStart":
      state = "starting";
      break;
    case "PreInvocation":
      state = "running";
      break;
    case "PreToolUse":
      state = "running";
      activeTool = toolName || "tool";
      toolStartedAtMs = now;
      break;
    case "PostToolUse":
      state = "running";
      activeTool = null;
      break;
    case "Stop":
      if (
        terminationReason === "NO_TOOL_CALL" ||
        terminationReason === undefined ||
        payload.fullyIdle === true
      ) {
        state = "idle";
        lastTurnDurationMs = payload.turnDurationMs ?? payload.turn_duration_ms ?? 0;
        turnSummary = extractLastAssistantFromTranscript(transcriptPath);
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
      ...(toolCallId ? { tool_call_id: toolCallId } : {}),
      ...(toolStartedAtMs === undefined ? {} : { tool_started_at_ms: toolStartedAtMs }),
      ...(lastTurnDurationMs === undefined ? {} : { last_turn_duration_ms: lastTurnDurationMs }),
      ...(turnSummary === undefined ? {} : { turn_summary: turnSummary }),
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
