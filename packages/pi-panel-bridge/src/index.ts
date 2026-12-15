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

import { basename } from "node:path";

import type { BridgeConfig } from "./config.ts";
import { isManagedSession, loadBridgeConfig } from "./config.ts";
import { PanelIpcClient, missingIpcTransport, type IpcTransport } from "./ipc-client.ts";
import type { BridgeHost } from "./pi-api.ts";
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
  registerLifecycle(host, probe, options.now ?? Date.now);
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

/** Wires the unmanaged probe to the lifecycle events. Inert in a managed session. */
function registerLifecycle(
  host: BridgeHost,
  probe: UnmanagedHeartbeatProbe,
  now: () => number,
): void {
  let turnStartedAtMs: number | undefined;
  host.on("session_start", () => {
    probe.start();
  });
  host.on("agent_start", () => {
    turnStartedAtMs = now();
    probe.reportRunning();
  });
  host.on("agent_end", () => {
    const durationMs = turnStartedAtMs === undefined ? undefined : Math.max(0, now() - turnStartedAtMs);
    turnStartedAtMs = undefined;
    probe.reportIdle(durationMs);
  });
  host.on("tool_execution_start", (event) => {
    probe.reportActiveTool(event.toolName, event.toolCallId);
  });
  host.on("tool_execution_end", () => {
    probe.reportActiveTool(undefined);
  });
  host.on("session_shutdown", async () => {
    await probe.stop("completed");
  });
}

/** The IPC transport the environment describes. */
function transportFor(config: BridgeConfig): IpcTransport {
  if (config.ipcUrl === undefined || config.ipcToken === undefined) {
    return missingIpcTransport(
      "PANEL_IPC_URL/PANEL_IPC_TOKEN are not set, so this session has no panel-worker IPC endpoint",
    );
  }
  return new PanelIpcClient({ baseUrl: config.ipcUrl, token: config.ipcToken });
}
