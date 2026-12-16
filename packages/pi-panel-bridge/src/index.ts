// `pi-panel-bridge` — the L1 extension `pi` loads.
//
// The module's whole job is the split in `docs/specs/m6-agent-plugins.md` §Implementation Decisions
// 1: inject the control-plane tools a profile is allowed to have, block what the profile may not do,
// and stay *silent* whenever `panel-worker` is already watching the session.
//
// * `stage2_explore` → `git_ro_query` + `submit_stage2_explore`
// * `stage2_compare` → `git_ro_query` + `submit_stage2_compare`
// * `implement_flow_orchestrator` → `ask_human_decision` (parent orchestrator only; `pi-subagents`
//   child processes register no orchestrator tools and emit no lifecycle events)
// * no `PANEL_PROFILE` (a developer's own terminal) → no control-plane tools; only the unmanaged
//   heartbeat probe runs.
//
// Tools are registered from the factory (they are static per profile), while the heartbeat probe
// starts and stops from lifecycle events — `pi`'s docs are explicit that the factory must not open
// timers or sockets because some invocations load extensions without starting a session.

import { basename, isAbsolute, relative, resolve } from "node:path";

import type { BridgeConfig } from "./config.ts";
import { isManagedSession, loadBridgeConfig, readPublishedIpc } from "./config.ts";
import { PanelIpcClient, missingIpcTransport, type IpcTransport } from "./ipc-client.ts";
import { normalizeRepoPath, pathIsOwned } from "./owned-paths.ts";
import type { BridgeHost, ToolCallEventResult } from "./pi-api.ts";
import { createGitRoQueryTool } from "./tools/git-ro-query.ts";
import { createHumanAskTool } from "./tools/human-ask.ts";
import { createNotifyHumanTool } from "./tools/notify-human.ts";
import { createSubmitCompareTool, createSubmitExploreTool } from "./tools/stage2-submit.ts";
import { UnmanagedHeartbeatProbe } from "./unmanaged-heartbeat.ts";

export interface BridgeExtensionOptions {
  /** The environment to read; `process.env` by default. */
  readonly env?: NodeJS.ProcessEnv;
  /** The working directory every path is resolved against; `process.cwd()` by default. */
  readonly cwd?: string;
  /** Overrides the IPC transport (tests inject one that talks to a fake Worker). */
  readonly client?: IpcTransport;
  /** Overrides `PANEL_HEARTBEAT_INTERVAL_MS`. */
  readonly heartbeatIntervalMs?: number;
  /** Clock for heartbeat timestamps. */
  readonly now?: () => number;
  /** Overrides `process.pid` (tests use this to simulate orchestrator vs. subagent PIDs). */
  readonly pid?: number;
}

/** The extension factory `pi` calls with its `ExtensionAPI`. */
export default function piPanelBridge(host: BridgeHost, options: BridgeExtensionOptions = {}): void {
  const config = loadBridgeConfig(options.env ?? process.env, {
    cwd: options.cwd,
    ...(options.pid === undefined ? {} : { pid: options.pid }),
  });
  if (config.isSubagentChild) {
    // Spawned `pi-subagents` child processes (`coder`, `reviewer`, `final-reviewer`) inherit the
    // parent's `PANEL_*` environment, so they must register no orchestrator tools and no
    // lifecycle hooks that could emit spurious `session_shutdown` events.
    return;
  }

  const client = options.client ?? transportFor(config);
  const probe = new UnmanagedHeartbeatProbe({
    config,
    client,
    ...(options.heartbeatIntervalMs === undefined ? {} : { intervalMs: options.heartbeatIntervalMs }),
    ...(options.now === undefined ? {} : { now: options.now }),
  });

  registerProfileTools(host, config, client, probe);
  registerLifecycle(host, config, client, probe, options.now ?? Date.now);
}

/** Registers the tools the session's role profile is allowed to have. */
function registerProfileTools(
  host: BridgeHost,
  config: BridgeConfig,
  client: IpcTransport,
  probe: UnmanagedHeartbeatProbe,
): void {
  const sessionId = config.sessionId ?? "";
  switch (config.profile) {
    case "stage2_explore":
      host.registerTool(createGitRoQueryTool({ cwd: config.cwd }));
      host.registerTool(createSubmitExploreTool({ client, sessionId }));
      break;
    case "stage2_compare":
      host.registerTool(createGitRoQueryTool({ cwd: config.cwd }));
      host.registerTool(createSubmitCompareTool({ client, sessionId }));
      break;
    case "stage2_grill":
      registerStage2GrillDocWriteGuard(host, config);
      break;
    case "implement_flow_orchestrator":
      host.registerTool(
        createHumanAskTool({
          client,
          sessionId,
          ...(config.ticketId === undefined ? {} : { ticketId: config.ticketId }),
          onAwaitingHuman: () => probe.reportAwaitingHuman(),
          onAnswered: () => probe.reportAnswered(),
        }),
      );
      break;
    default:
      if (!isManagedSession(config) && config.unmanagedEnabled) {
        const sessionLabel = basename(config.cwd) || "pi-session";
        host.registerTool(
          createHumanAskTool({
            client,
            sessionId: probe.sessionId,
            agentKind: "pi",
            cwd: config.cwd,
            sessionLabel,
            unmanagedReconnect: true,
            onAwaitingHuman: () => probe.reportAwaitingHuman(),
            onAnswered: () => probe.reportAnswered(),
          }),
        );
        host.registerTool(
          createNotifyHumanTool({
            client,
            sessionId: probe.sessionId,
            agentKind: "pi",
            cwd: config.cwd,
            sessionLabel,
          }),
        );
      }
      break;
  }
}

/** Wires the unmanaged probe and remote-reply poller to lifecycle events. Inert in a managed session. */
function registerLifecycle(
  host: BridgeHost,
  config: BridgeConfig,
  client: IpcTransport,
  probe: UnmanagedHeartbeatProbe,
  now: () => number,
): void {
  let turnStartedAtMs: number | undefined;
  let pollerStopped = false;
  let pollerStarted = false;
  let backoffTimer: NodeJS.Timeout | undefined;

  const startRemoteReplyPoller = (): void => {
    if (
      pollerStarted ||
      pollerStopped ||
      isManagedSession(config) ||
      !config.unmanagedEnabled ||
      typeof host.sendUserMessage !== "function"
    ) {
      return;
    }
    pollerStarted = true;
    const sendUserMessage = host.sendUserMessage.bind(host);
    void (async () => {
      let backoffMs = 1_000;
      while (!pollerStopped) {
        const outcome = await client.post(
          "/ipc/v1/unmanaged/poll-input",
          "unmanaged_poll_input",
          { session_id: probe.sessionId, wait_ms: 15_000 },
          { timeoutMs: 25_000 },
        );
        if (pollerStopped) {
          break;
        }
        if (outcome.kind === "accepted") {
          backoffMs = 1_000;
          const data = asRecord(asRecord(outcome.body)?.["data"]);
          const messages = Array.isArray(data?.["messages"])
            ? data["messages"].filter((m): m is string => typeof m === "string" && m.length > 0)
            : [];
          for (const msg of messages) {
            if (pollerStopped) {
              break;
            }
            sendUserMessage(msg, { deliverAs: "followUp" });
          }
          continue;
        }
        await sleepUnref(backoffMs, (timer) => {
          backoffTimer = timer;
        });
        backoffMs = Math.min(backoffMs * 2, 5_000);
      }
    })();
  };

  host.on("session_start", (_event, ctx) => {
    captureAgentSessionId(probe, ctx);
    probe.start();
    startRemoteReplyPoller();
  });
  host.on("agent_start", (_event, ctx) => {
    captureAgentSessionId(probe, ctx);
    turnStartedAtMs = now();
    probe.reportRunning();
  });
  host.on("agent_end", (event, ctx) => {
    captureAgentSessionId(probe, ctx);
    const durationMs = turnStartedAtMs === undefined ? undefined : Math.max(0, now() - turnStartedAtMs);
    turnStartedAtMs = undefined;
    const lastAssistantMessage = extractLastAssistantMessage(event?.messages);
    probe.reportIdle(durationMs, lastAssistantMessage);
  });
  host.on("tool_execution_start", (event) => {
    probe.reportActiveTool(event.toolName, event.toolCallId);
  });
  host.on("tool_execution_end", () => {
    probe.reportActiveTool(undefined);
  });
  host.on("session_shutdown", async () => {
    pollerStopped = true;
    if (backoffTimer !== undefined) {
      clearTimeout(backoffTimer);
      backoffTimer = undefined;
    }
    await probe.stop("completed");
  });
}

/**
 * Captures pi's session identity off a lifecycle event's ctx and hands it to the probe, so every
 * unmanaged heartbeat can carry it (`panel-protocol::UnmanagedHeartbeatRequest::agent_session_id`).
 *
 * The Worker gates idle heartbeats on this identity when active pi-subagents runs exist (ticket 05),
 * which is why the file path is preferred over the bare uuid — `pi-subagents` writes both forms into
 * `status.json` and the worker matches either. Read defensively with optional chaining: a ctx
 * without a session manager (some harnesses pass `{}`) must neither crash the hook nor fabricate a
 * value, in which case the field is simply omitted and the worker keeps its ungated behaviour.
 */
function captureAgentSessionId(probe: UnmanagedHeartbeatProbe, context: unknown): void {
  const sessionManager = asRecord(asRecord(context)?.["sessionManager"]);
  for (const methodName of ["getSessionFile", "getSessionId"] as const) {
    const method = sessionManager?.[methodName];
    if (typeof method !== "function") {
      continue;
    }
    const value = (method as () => unknown).call(sessionManager);
    if (typeof value === "string" && value.trim().length > 0) {
      probe.setAgentSessionId(value);
      return;
    }
  }
}

/** Extracts the final visible assistant text from `AgentEndEvent.messages`. */
export function extractLastAssistantMessage(messages: readonly unknown[] | undefined): string | undefined {
  if (!Array.isArray(messages)) {
    return undefined;
  }
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const msg = asRecord(messages[i]);
    if (msg?.["role"] !== "assistant") {
      continue;
    }
    const content = msg["content"];
    if (typeof content === "string") {
      const trimmed = content.trim();
      if (trimmed.length > 0) {
        return trimmed;
      }
      continue;
    }
    if (Array.isArray(content)) {
      const textParts: string[] = [];
      for (const block of content) {
        const part = asRecord(block);
        if (part?.["type"] === "text" && typeof part["text"] === "string") {
          const text = part["text"].trim();
          if (text.length > 0) {
            textParts.push(text);
          }
        }
      }
      if (textParts.length > 0) {
        return textParts.join("\n");
      }
    }
  }
  return undefined;
}

function registerStage2GrillDocWriteGuard(host: BridgeHost, config: BridgeConfig): void {
  const scratchScope = config.briefId !== undefined ? `.scratch/${config.briefId}/**` : ".scratch/**";
  const writeToolNames = new Set(["write", "edit", "multi_edit"]);

  host.on("tool_call", (event): ToolCallEventResult | undefined => {
    if (!writeToolNames.has(event.toolName)) {
      return undefined;
    }
    const targetPaths = extractWriteTargetPaths(asRecord(event.input));
    if (targetPaths.length === 0) {
      return {
        block: true,
        reason: `Stage 2 Grill 阶段禁止修改业务代码（目标路径缺失）；仅允许写入 GLOSSARY.md、docs/adr/** 与 ${scratchScope}。`,
      };
    }
    for (const rawPath of targetPaths) {
      const normalized = normalizeTargetToCwdRelative(config.cwd, rawPath);
      if (normalized === undefined || !pathIsOwned(config.ownedPaths, normalized)) {
        return {
          block: true,
          reason: `Stage 2 Grill 阶段禁止修改业务代码（目标路径：${rawPath}）；仅允许写入 GLOSSARY.md、docs/adr/** 与 ${scratchScope}。`,
        };
      }
    }
    return undefined;
  });
}

function extractWriteTargetPaths(input: Record<string, unknown> | undefined): string[] {
  if (input === undefined) {
    return [];
  }
  const paths: string[] = [];
  for (const key of ["path", "file_path", "filePath"]) {
    const val = input[key];
    if (typeof val === "string" && val.trim().length > 0) {
      paths.push(val.trim());
    }
  }
  if (Array.isArray(input["edits"])) {
    for (const entry of input["edits"]) {
      const rec = asRecord(entry);
      if (rec === undefined) {
        continue;
      }
      for (const key of ["path", "file_path", "filePath"]) {
        const val = rec[key];
        if (typeof val === "string" && val.trim().length > 0) {
          paths.push(val.trim());
        }
      }
    }
  }
  return paths;
}

function normalizeTargetToCwdRelative(cwd: string, rawPath: string): string | undefined {
  const trimmed = rawPath.trim();
  if (trimmed.length === 0) {
    return undefined;
  }
  if (isAbsolute(trimmed)) {
    const resolvedCwd = resolve(cwd);
    const resolvedTarget = resolve(trimmed);
    const rel = relative(resolvedCwd, resolvedTarget).replaceAll("\\", "/");
    if (rel.length === 0 || rel === "." || rel.startsWith("..") || isAbsolute(rel)) {
      return undefined;
    }
    return normalizeRepoPath(rel);
  }
  return normalizeRepoPath(trimmed);
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : undefined;
}

function sleepUnref(ms: number, onTimer: (timer: NodeJS.Timeout) => void): Promise<void> {
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms);
    timer.unref?.();
    onTimer(timer);
  });
}

/** The IPC transport the environment describes. */
function transportFor(config: BridgeConfig): IpcTransport {
  if (isManagedSession(config) || config.ipcFromEnv) {
    if (config.ipcUrl === undefined || config.ipcToken === undefined) {
      return missingIpcTransport(
        "PANEL_IPC_URL/PANEL_IPC_TOKEN are not set, so this session has no panel-worker IPC endpoint",
      );
    }
    return new PanelIpcClient({ baseUrl: config.ipcUrl, token: config.ipcToken });
  }
  return {
    post(endpoint, kind, data, options) {
      const published = readPublishedIpc(config.homeDir);
      if (published.url === undefined || published.token === undefined) {
        return Promise.resolve({
          kind: "transport_error",
          message: "panel-worker local IPC is not available (~/.panel/ipc.addr or ipc.token missing)",
        });
      }
      return new PanelIpcClient({ baseUrl: published.url, token: published.token }).post(
        endpoint,
        kind,
        data,
        options,
      );
    },
  };
}
