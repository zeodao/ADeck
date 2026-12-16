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
import { basename } from "node:path";

import type { BridgeConfig } from "./config.ts";
import { isManagedSession } from "./config.ts";
import type { IpcTransport } from "./ipc-client.ts";

/** `POST /ipc/v1/unmanaged/heartbeat`. */
export const UNMANAGED_HEARTBEAT_ENDPOINT = "/ipc/v1/unmanaged/heartbeat";

/**
 * How long the final heartbeat may hold the session open on exit.
 *
 * The `"completed"` report is the one heartbeat that must actually arrive — it is what takes the
 * terminal out of `FleetMonitor`'s running list (`docs/specs/production-hardening-and-fixes.md`
 * P2-8) — so `stop()` awaits it instead of leaving it to the event loop. The wait is bounded, and
 * short: a Worker that is gone must never delay a `pi` exit.
 */
export const DEFAULT_FINAL_FLUSH_TIMEOUT_MS = 2_000;

/** `panel-protocol::AgentRunState`. */
export type AgentRunState =
  | "starting"
  | "running"
  | "idle"
  | "awaiting_human"
  | "completed"
  | "failed"
  | "aborted";

/** What one heartbeat reports; the `UnmanagedHeartbeatRequest` payload of `panel-protocol`. */
export interface UnmanagedHeartbeat {
  readonly session_id: string;
  readonly agent_kind: "pi";
  readonly pid: number;
  readonly cwd: string;
  readonly session_label: string;
  readonly state: AgentRunState;
  readonly active_tool: string | null;
  readonly tool_call_id?: string | null;
  readonly tool_started_at_ms?: number | null;
  readonly last_turn_duration_ms?: number | null;
  readonly turn_summary?: string | null;
  /** Pi's own session identity, `sessionManager.getSessionFile() ?? getSessionId()`; omitted when unknown. */
  readonly agent_session_id?: string;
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
  /** Overrides how long `stop()` waits for the final heartbeat; defaults to 2 s. */
  readonly finalFlushTimeoutMs?: number;
}

/** Reports one manually started `pi` session's life to the Worker. */
export class UnmanagedHeartbeatProbe {
  /** False in a managed session: the L2 driver owns the telemetry channel. */
  readonly enabled: boolean;

  readonly sessionId: string;

  private readonly client: IpcTransport | undefined;
  private readonly cwd: string;
  private readonly pid: number;
  private readonly sessionLabel: string;
  private readonly intervalMs: number;
  private readonly now: () => number;
  private readonly finalFlushTimeoutMs: number;

  private seqId = 0;
  private state: AgentRunState = "starting";
  private activeTool: string | null = null;
  private toolCallId: string | null = null;
  private toolStartedAtMs: number | null = null;
  private lastTurnDurationMs: number | null = null;
  private turnSummary: string | null = null;
  private agentSessionId: string | null = null;
  private timer: NodeJS.Timeout | undefined;
  private stopped = false;

  constructor(options: UnmanagedHeartbeatProbeOptions) {
    const { config } = options;
    this.enabled =
      !isManagedSession(config) &&
      !config.isSubagentChild &&
      config.unmanagedEnabled &&
      options.client !== undefined;
    this.sessionId = `unmanaged-${randomUUID()}`;
    this.client = options.client;
    this.cwd = config.cwd;
    this.pid = config.pid;
    this.sessionLabel = basename(config.cwd) || "pi-session";
    this.intervalMs = options.intervalMs ?? config.heartbeatIntervalMs;
    this.now = options.now ?? Date.now;
    this.finalFlushTimeoutMs = options.finalFlushTimeoutMs ?? DEFAULT_FINAL_FLUSH_TIMEOUT_MS;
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
    this.lastTurnDurationMs = null;
    this.turnSummary = null;
    this.post("running");
  }

  /** The agent finished a turn and entered interactive `idle`. */
  reportIdle(turnDurationMs?: number, turnSummary?: string): void {
    this.activeTool = null;
    this.toolCallId = null;
    this.toolStartedAtMs = null;
    this.lastTurnDurationMs = turnDurationMs ?? null;
    this.turnSummary = turnSummary ?? null;
    this.post("idle");
  }

  /**
   * Captures pi's session identity (`getSessionFile() ?? getSessionId()`, see `registerLifecycle`).
   *
   * Only a trimmed non-empty string is kept: a ctx that happens to lack a session manager must not
   * erase what an earlier turn captured, and a blank id would be a 422 on the wire anyway. In a
   * managed session the setter is harmless — the probe is disabled and posts nothing.
   */
  setAgentSessionId(id: string | undefined): void {
    const trimmed = id?.trim();
    if (trimmed !== undefined && trimmed.length > 0) {
      this.agentSessionId = trimmed;
    }
  }

  /** The tool now executing, or `undefined` when the tool finished. */
  reportActiveTool(toolName: string | undefined, toolCallId?: string): void {
    if (toolName === undefined) {
      this.activeTool = null;
      this.toolCallId = null;
      this.toolStartedAtMs = null;
      this.post(this.state);
    } else {
      this.activeTool = toolName;
      this.toolCallId = toolCallId ?? null;
      this.toolStartedAtMs = this.now();
      this.post("running");
    }
  }

  /** `ask_human_decision` is blocking on the Commander. */
  reportAwaitingHuman(): void {
    this.post("awaiting_human");
  }

  /** The Commander answered; the session is working again. */
  reportAnswered(): void {
    this.post("running");
  }

  /**
   * The session is ending: report the final state once, **await** it, then stop the timer.
   *
   * The timer is cleared first so no periodic tick can interleave, and `stopped` is set before the
   * final report is sent so nothing else can queue behind it. The report itself is awaited with a
   * short bounded deadline: `pi` is exiting, and a terminal state that never arrived leaves the
   * session `running` in `FleetMonitor` forever.
   */
  async stop(finalState: AgentRunState): Promise<void> {
    if (!this.enabled) {
      this.stopped = true;
      return;
    }
    if (this.timer !== undefined) {
      clearInterval(this.timer);
      this.timer = undefined;
    }
    this.state = finalState;
    const finalHeartbeat = this.snapshot(finalState);
    this.stopped = true;
    await this.flush(finalHeartbeat);
  }

  /** The next heartbeat payload; exported for the `pi.on(...)` wiring to stay obvious. */
  snapshot(state: AgentRunState): UnmanagedHeartbeat {
    this.seqId += 1;
    return {
      session_id: this.sessionId,
      agent_kind: "pi",
      pid: this.pid,
      cwd: this.cwd,
      session_label: this.sessionLabel,
      state,
      active_tool: this.activeTool,
      ...(this.toolCallId === null ? {} : { tool_call_id: this.toolCallId }),
      ...(this.toolStartedAtMs === null ? {} : { tool_started_at_ms: this.toolStartedAtMs }),
      ...(this.lastTurnDurationMs === null ? {} : { last_turn_duration_ms: this.lastTurnDurationMs }),
      ...(this.turnSummary === null ? {} : { turn_summary: this.turnSummary }),
      ...(this.agentSessionId === null ? {} : { agent_session_id: this.agentSessionId }),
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
    // watching this terminal right now. `stop()` is the exception — it awaits, because the final
    // state is the one that has to arrive.
    void this.client.post(UNMANAGED_HEARTBEAT_ENDPOINT, "unmanaged_heartbeat", heartbeat);
  }

  /** Sends one heartbeat and waits for it, but never longer than the final-flush deadline. */
  private async flush(heartbeat: UnmanagedHeartbeat): Promise<void> {
    const client = this.client;
    if (client === undefined) {
      return;
    }
    const posted = client
      .post(UNMANAGED_HEARTBEAT_ENDPOINT, "unmanaged_heartbeat", heartbeat)
      .then(() => undefined, () => undefined);
    const deadline = new Promise<void>((resolveDeadline) => {
      const timer = setTimeout(resolveDeadline, this.finalFlushTimeoutMs);
      timer.unref?.();
    });
    await Promise.race([posted, deadline]);
  }
}
