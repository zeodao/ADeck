import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { request } from "node:http";
import { homedir } from "node:os";
import { join } from "node:path";

export type AgentRuntimeKind = "pi" | "opencode" | "antigravity";
export type AgentRunState =
  | "starting"
  | "running"
  | "idle"
  | "awaiting_human"
  | "completed"
  | "failed"
  | "aborted";

export interface IpcCoordinates {
  readonly baseUrl: string;
  readonly token: string;
}

export interface ViolationEntry {
  readonly source: string;
  readonly field_path: string;
  readonly code: string;
  readonly message: string;
  readonly remediation_hint: string;
}

export type IpcOutcome =
  | { readonly kind: "accepted"; readonly body: unknown }
  | { readonly kind: "violations"; readonly violations: readonly ViolationEntry[] }
  | { readonly kind: "rejected"; readonly status: number; readonly message: string }
  | { readonly kind: "transport_error"; readonly message: string };

export const DEFAULT_IPC_TIMEOUT_MS = 10_000;
export const HUMAN_ASK_TIMEOUT_MS = 660_000;
export const HOOK_FAIL_OPEN_TIMEOUT_MS = 40;

export function discoverIpcCoordinates(
  env: NodeJS.ProcessEnv = process.env,
  homeOverride?: string,
): IpcCoordinates | undefined {
  if (env.PANEL_SESSION_ID !== undefined && env.PANEL_SESSION_ID.trim().length > 0) {
    return undefined;
  }
  if (env.PANEL_UNMANAGED?.trim() === "0") {
    return undefined;
  }

  const envUrl = env.PANEL_IPC_URL?.trim().replace(/\/+$/, "");
  const envToken = env.PANEL_IPC_TOKEN?.trim();
  if (envUrl && envToken) {
    return { baseUrl: envUrl, token: envToken };
  }

  const home = homeOverride ?? env.HOME?.trim() ?? homedir();
  const panelDir = join(home, ".panel");
  const addrRaw = readTrimmed(join(panelDir, "ipc.addr"));
  const token = readTrimmed(join(panelDir, "ipc.token"));
  if (!addrRaw || !token) {
    return undefined;
  }
  const baseUrl = (/^https?:\/\//i.test(addrRaw) ? addrRaw : `http://${addrRaw}`).replace(/\/+$/, "");
  return { baseUrl, token };
}

function readTrimmed(path: string): string | undefined {
  try {
    const raw = readFileSync(path, "utf8").trim();
    return raw.length > 0 ? raw : undefined;
  } catch {
    return undefined;
  }
}

export function postIpc(
  coords: IpcCoordinates,
  endpoint: string,
  kind: string,
  data: unknown,
  timeoutMs: number = DEFAULT_IPC_TIMEOUT_MS,
): Promise<IpcOutcome> {
  const url = `${coords.baseUrl}${endpoint}`;
  const payload = JSON.stringify({ type: kind, data });

  return new Promise((resolve) => {
    let settled = false;
    const done = (outcome: IpcOutcome) => {
      if (!settled) {
        settled = true;
        resolve(outcome);
      }
    };

    try {
      const parsed = new URL(url);
      const req = request(
        {
          protocol: parsed.protocol,
          hostname: parsed.hostname,
          port: parsed.port,
          path: `${parsed.pathname}${parsed.search}`,
          method: "POST",
          headers: {
            "content-type": "application/json",
            "content-length": Buffer.byteLength(payload),
            "x-panel-ipc-token": coords.token,
          },
          timeout: timeoutMs,
        },
        (res) => {
          const chunks: Buffer[] = [];
          res.on("data", (c) => chunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c)));
          res.on("end", () => {
            const raw = Buffer.concat(chunks).toString("utf8");
            let json: unknown;
            try {
              json = raw.length > 0 ? JSON.parse(raw) : undefined;
            } catch {
              json = undefined;
            }
            const status = res.statusCode ?? 0;
            if (status === 200) {
              done({ kind: "accepted", body: json });
            } else if (status === 422) {
              const dataObj = (json as { data?: { violations?: unknown[] } } | undefined)?.data;
              const violations = Array.isArray(dataObj?.violations)
                ? (dataObj.violations as ViolationEntry[])
                : [];
              done({ kind: "violations", violations });
            } else {
              const msg =
                (json as { message?: string } | undefined)?.message ??
                `HTTP ${status} from ${endpoint}`;
              done({ kind: "rejected", status, message: msg });
            }
          });
        },
      );
      req.on("timeout", () => {
        req.destroy(new Error(`IPC timeout after ${timeoutMs}ms`));
      });
      req.on("error", (err) => {
        done({ kind: "transport_error", message: err.message });
      });
      req.write(payload);
      req.end();
    } catch (err) {
      done({
        kind: "transport_error",
        message: err instanceof Error ? err.message : String(err),
      });
    }
  });
}

export function formatViolations(toolName: string, violations: readonly ViolationEntry[]): string {
  if (violations.length === 0) {
    return `${toolName} rejected (422) with no violation details.`;
  }
  const lines = violations.map(
    (v) => `[${v.source}] ${v.field_path}: ${v.message} (Hint: ${v.remediation_hint})`,
  );
  return `${toolName} validation failed (422). Fix these fields and retry:\n${lines.join("\n")}`;
}

export interface AskHumanArgs {
  readonly sessionId: string;
  readonly agentKind: AgentRuntimeKind;
  readonly cwd: string;
  readonly sessionLabel: string;
  readonly question: string;
  readonly options: readonly string[];
  readonly recommended_option: string;
  readonly context: string;
  readonly clientAskId?: string;
  readonly retryDelayMs?: number;
  readonly maxReconnectAttempts?: number;
  readonly resolveCoords?: () => IpcCoordinates | undefined;
}

export interface ToolResult {
  readonly text: string;
  readonly isError: boolean;
  readonly resolution?: unknown;
  readonly notificationId?: string;
}

export async function executeAskHumanDecision(
  coords: IpcCoordinates | undefined,
  args: AskHumanArgs,
): Promise<ToolResult> {
  if (!Array.isArray(args.options) || args.options.length === 0) {
    return {
      text: "ask_human_decision requires non-empty `options` (at least 1 option).",
      isError: true,
    };
  }
  if (!args.options.includes(args.recommended_option)) {
    return {
      text: `ask_human_decision requires \`recommended_option\` (${args.recommended_option}) to match one of \`options\`.`,
      isError: true,
    };
  }

  let activeCoords = coords ?? args.resolveCoords?.();
  if (!activeCoords) {
    return {
      text: "panel-worker IPC is unavailable; cannot ask_human_decision.",
      isError: true,
    };
  }

  const clientAskId = args.clientAskId ?? `ask-${randomUUID()}`;
  const payload = {
    session_id: args.sessionId,
    client_ask_id: clientAskId,
    agent_kind: args.agentKind,
    cwd: args.cwd,
    session_label: args.sessionLabel,
    ticket_id: null,
    question: args.question,
    options: args.options,
    recommended_option: args.recommended_option,
    context: args.context,
  };

  const maxAttempts = (args.maxReconnectAttempts ?? 2) + 1;
  const retryDelayMs = args.retryDelayMs ?? 300;
  let outcome: IpcOutcome = { kind: "transport_error", message: "not attempted" };

  for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
    outcome = await postIpc(
      activeCoords,
      "/ipc/v1/human/ask",
      "human_ask",
      payload,
      HUMAN_ASK_TIMEOUT_MS,
    );
    if (outcome.kind !== "transport_error") {
      break;
    }
    if (attempt + 1 < maxAttempts) {
      await new Promise((r) => setTimeout(r, retryDelayMs));
      activeCoords = args.resolveCoords?.() ?? activeCoords;
    }
  }

  switch (outcome.kind) {
    case "accepted": {
      const res = (outcome.body as { data?: { resolution?: { resolution_kind?: string; chosen_option_id?: string | null; note?: string } } } | undefined)?.data?.resolution;
      if (!res) {
        return { text: "Worker returned no AttentionResolution.", isError: true };
      }
      if (res.resolution_kind === "superseded") {
        return {
          text: `Decision superseded: ${res.note ?? "no answer received"}`,
          isError: true,
          resolution: res,
        };
      }
      if (res.chosen_option_id === "custom_decision") {
        return {
          text: `Commander custom directive (instead of offered options): ${(res.note ?? "").trim()}`,
          isError: false,
          resolution: res,
        };
      }
      const chosen = res.chosen_option_id ?? "(none)";
      const note = res.note ? ` Note: ${res.note}` : "";
      return {
        text: `Commander chose: ${chosen}.${note}`,
        isError: false,
        resolution: res,
      };
    }
    case "violations":
      return {
        text: formatViolations("ask_human_decision", outcome.violations),
        isError: true,
      };
    case "rejected":
      return {
        text: `ask_human_decision rejected (${outcome.status}): ${outcome.message}`,
        isError: true,
      };
    case "transport_error":
      return {
        text: `ask_human_decision failed to reach panel-worker: ${outcome.message}`,
        isError: true,
      };
  }
}

export interface NotifyHumanArgs {
  readonly sessionId: string;
  readonly agentKind: AgentRuntimeKind;
  readonly cwd: string;
  readonly sessionLabel: string;
  readonly title: string;
  readonly message: string;
}

export async function executeNotifyHuman(
  coords: IpcCoordinates | undefined,
  args: NotifyHumanArgs,
): Promise<ToolResult> {
  if (!coords) {
    return {
      text: "panel-worker is not running; notification skipped without blocking.",
      isError: false,
    };
  }
  const outcome = await postIpc(coords, "/ipc/v1/unmanaged/notify", "unmanaged_notify", {
    session_id: args.sessionId,
    agent_kind: args.agentKind,
    cwd: args.cwd,
    session_label: args.sessionLabel,
    title: args.title,
    message: args.message,
    reported_at_ms: Date.now(),
  });

  switch (outcome.kind) {
    case "accepted": {
      const notificationId = (outcome.body as { data?: { notification_id?: string } } | undefined)
        ?.data?.notification_id;
      return {
        text: notificationId ? `Notification sent (${notificationId}).` : "Notification sent.",
        isError: false,
        notificationId,
      };
    }
    case "violations":
      return {
        text: formatViolations("notify_human", outcome.violations),
        isError: true,
      };
    case "rejected":
      return {
        text: `notify_human rejected (${outcome.status}): ${outcome.message}`,
        isError: true,
      };
    case "transport_error":
      return {
        text: `panel-worker unreachable (${outcome.message}); continuing locally.`,
        isError: false,
      };
  }
}
