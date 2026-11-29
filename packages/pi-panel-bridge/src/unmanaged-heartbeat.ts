// The unmanaged-session heartbeat probe.
//
// This is the *only* telemetry L1 ever sends, and only when it is allowed to
// (`docs/specs/m6-agent-plugins.md` §Implementation Decisions 1): a managed session's life is already
// on `pi --mode rpc`'s JSONL stream, so posting it again would hand `panel-worker` two sources for
// one session and produce exactly the duplicate counting and state flapping the module exists to
// avoid. The gate is one predicate — [`isManagedSession`] — and when it is true the probe holds no
// timer and makes no request at all.
//
// In a developer's own terminal the probe reports what `FleetMonitor` needs (`GLOSSARY.md` §1
// `UnmanagedAgentSession`): the session id it derived, the worktree it runs in, the run state
// (`AgentRunState`), the tool currently executing, a strictly increasing `seq_id`, and an
// observation timestamp. The Worker rejects a `seq_id` that does not advance and answers `422`
// (crates/panel-worker/src/local_ipc.rs), so sequence numbering is the one piece of state here that
// must never be reused.

import { randomUUID } from "node:crypto";

import type { BridgeConfig } from "./config.ts";
import { isManagedSession } from "./config.ts";
import type { IpcTransport } from "./ipc-client.ts";

/** `POST /ipc/v1/unmanaged/heartbeat`. */
export const UNMANAGED_HEARTBEAT_ENDPOINT = "/ipc/v1/unmanaged/heartbeat";

/** `panel-protocol::AgentRunState`. */
export type AgentRunState = "starting" | "running" | "awaiting_human" | "completed" | "failed" | "aborted";

/** What one heartbeat reports; the `UnmanagedHeartbeatRequest` payload of `panel-protocol`. */
export interface UnmanagedHeartbeat {
  readonly session_id: string;
  readonly cwd: string;
  readonly state: AgentRunState;
  readonly active_tool: string | null;
  readonly seq_id: number;
  readonly reported_at_ms: number;
}

/** What the probe needs. */
export interface UnmanagedHeartbeatProbeOptions {
  readonly config: BridgeConfig;
  /** Required for an unmanaged session; a managed session never uses it. */
  readonly client?: IpcTransport;
  /** Overrides `PANEL_HEARTBEAT_INTERVAL_MS` (tests use a short tick). */
  readonly intervalMs?: number;
  /** Clock, injectable so a test can pin `reported_at_ms`. */
  readonly now?: () => number;
  /** Id factory, so the derived id is deterministic in tests. */
  readonly newSessionId?: () => string;
}

/** Reports one manually started `pi` session's life to the Worker. */
export class UnmanagedHeartbeatProbe {
  /** False in a managed session: the L2 driver owns the telemetry channel. */
  readonly enabled: boolean;

  readonly sessionId: string;

  private readonly client: IpcTransport | undefined;
  private readonly cwd: string;
  private readonly intervalMs: number;
  private readonly now: () => number;

  private seqId = 0;
  private state: AgentRunState = "starting";
  private activeTool: string | null = null;
  private timer: NodeJS.Timeout | undefined;
  private stopped = false;

  constructor(options: UnmanagedHeartbeatProbeOptions) {
    const { config } = options;
    this.enabled = !isManagedSession(config) && options.client !== undefined;
    this.sessionId = options.newSessionId?.() ?? `unmanaged-${randomUUID()}`;
    this.client = options.client;
    this.cwd = config.cwd;
    this.intervalMs = options.intervalMs ?? config.heartbeatIntervalMs;
    this.now = options.now ?? Date.now;
  }

  /** Session start: one report, then a periodic tick for as long as the session lives. */
  start(): void {
    if (!this.enabled || this.stopped) {
      return;
    }
    this.post("starting");
    this.timer = setInterval(() => {
      this.post(this.state);
    }, this.intervalMs);
    // A probe must never be the reason `pi` fails to exit.
    this.timer.unref?.();
  }

  /** The agent started working. */
  reportRunning(): void {
    this.post("running");
  }

  /** The tool now executing, or `undefined` when the tool finished. */
  reportActiveTool(toolName: string | undefined): void {
    this.activeTool = toolName ?? null;
    this.post(toolName === undefined ? this.state : "running");
  }

  /** `ask_human_decision` is blocking on the Commander. */
  reportAwaitingHuman(): void {
    this.post("awaiting_human");
  }

  /** The Commander answered; the session is working again. */
  reportAnswered(): void {
    this.post("running");
  }

  /** The session is ending: report the final state once and stop the timer. */
  async stop(finalState: AgentRunState): Promise<void> {
    if (!this.enabled) {
      this.stopped = true;
      return;
    }
    if (this.timer !== undefined) {
      clearInterval(this.timer);
      this.timer = undefined;
    }
    this.post(finalState);
    this.stopped = true;
    // Give the last request a chance to leave; the process may exit immediately afterwards.
    await new Promise((resolve) => setImmediate(resolve));
  }

  /** The next heartbeat payload; exported for the `pi.on(...)` wiring to stay obvious. */
  snapshot(state: AgentRunState): UnmanagedHeartbeat {
    this.seqId += 1;
    return {
      session_id: this.sessionId,
      cwd: this.cwd,
      state,
      active_tool: this.activeTool,
      seq_id: this.seqId,
      reported_at_ms: this.now(),
    };
  }

  private post(state: AgentRunState): void {
    if (!this.enabled || this.stopped || this.client === undefined) {
      return;
    }
    this.state = state;
    const heartbeat = this.snapshot(state);
    // Fire and forget: a heartbeat must never block an agent turn or fail an extension hook. The
    // Worker rejects a stale `seq_id` on its own, and an unreachable daemon simply means nobody is
    // watching this terminal right now.
    void this.client.post(UNMANAGED_HEARTBEAT_ENDPOINT, "unmanaged_heartbeat", heartbeat);
  }
}
