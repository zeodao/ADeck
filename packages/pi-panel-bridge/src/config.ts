// Everything `pi-panel-bridge` knows about the session it is loaded into.
//
// `panel-worker`'s `PiDriver` injects these variables when it spawns a managed session
// (`docs/specs/m6-agent-plugins.md` §Implementation Decisions 2); in a developer's own terminal they
// are simply absent, which is exactly how the bridge tells the two channels apart (`GLOSSARY.md` §1
// `ManagedAgentSession` / `UnmanagedAgentSession`).

import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

/** Injected for managed sessions only; its presence mutes every lifecycle heartbeat. */
export const PANEL_SESSION_ID_ENV = "PANEL_SESSION_ID";

/** The role profile the session is constrained to. */
export const PANEL_PROFILE_ENV = "PANEL_PROFILE";

/** Comma-separated owned path globs injected by `panel-worker`. */
export const PANEL_OWNED_PATHS_ENV = "PANEL_OWNED_PATHS";

/** `http://127.0.0.1:<port>` of the Worker's `local_ipc` server. */
export const PANEL_IPC_URL_ENV = "PANEL_IPC_URL";

/** The `0600` `~/.panel/ipc.token` value every IPC request must carry. */
export const PANEL_IPC_TOKEN_ENV = "PANEL_IPC_TOKEN";

/**
 * The parent orchestrator's PID, when `panel-worker` (or the orchestrator) sets it.
 *
 * Spawned `pi-subagents` child processes inherit `PANEL_*` from the parent `pi`, so comparing
 * `process.pid` against `PANEL_ORCHESTRATOR_PID` lets the bridge tell the parent orchestrator
 * apart from its child processes (`coder`, `reviewer`, `final-reviewer`).
 */
export const PANEL_ORCHESTRATOR_PID_ENV = "PANEL_ORCHESTRATOR_PID";

/** Set to `"1"` by `pi-subagents` in spawned child processes. */
export const PI_SUBAGENT_CHILD_ENV = "PI_SUBAGENT_CHILD";

/** The ticket a session is implementing, when the Worker knows it. */
export const PANEL_TICKET_ID_ENV = "PANEL_TICKET_ID";

/**
 * The `RequirementBrief` that owns the ticket, when the Worker knows it.
 *
 * The Tier 2 gate scopes its blocking waiter and its one-shot grant by `(brief_id, ticket_id)`, so
 * two concurrent briefs that declare the same `ticket_id` never share an approval
 * (`docs/adr/0011-…`, `docs/adr/0013-…`). `PiDriver` injects it beside `PANEL_TICKET_ID`.
 */
export const PANEL_BRIEF_ID_ENV = "PANEL_BRIEF_ID";

/** Set to `"0"` to opt out of unmanaged `pi` auto-onboarding (`ADR-0018`). */
export const PANEL_UNMANAGED_ENV = "PANEL_UNMANAGED";

/** How often an unmanaged session reports a heartbeat when nothing else happens. */
export const PANEL_HEARTBEAT_INTERVAL_MS_ENV = "PANEL_HEARTBEAT_INTERVAL_MS";

/** The interval an unmanaged probe defaults to, in milliseconds. */
export const DEFAULT_HEARTBEAT_INTERVAL_MS = 15_000;

/** The directory `local_ipc` publishes its loopback endpoint in, under the developer's home. */
export const PANEL_DIR_NAME = ".panel";

/** `~/.panel/ipc.addr`: the loopback base URL `local_ipc` is listening on, mode `0600`. */
export const IPC_ADDR_FILE = "ipc.addr";

/** `~/.panel/ipc.token`: the `X-Panel-Ipc-Token` value every request must carry, mode `0600`. */
export const IPC_TOKEN_FILE = "ipc.token";

/** The role profiles `PiDriver` can inject. */
export type PanelProfile =
  | "stage2_explore"
  | "stage2_compare"
  | "stage2_grill"
  | "implement_flow_orchestrator";

/** A parsed, immutable view of the environment. */
export interface BridgeConfig {
  /** Absolute working directory the session runs in: the worktree root for managed sessions. */
  readonly cwd: string;
  /** `PANEL_SESSION_ID`, or `undefined` in a developer's terminal. */
  readonly sessionId: string | undefined;
  /** `PANEL_TICKET_ID`, when a ticket-scoped session carries one. */
  readonly ticketId: string | undefined;
  /** `PANEL_BRIEF_ID`, when the ticket's owning brief is known. */
  readonly briefId: string | undefined;
  /** The home directory `~` expands against, and where `~/.panel` is read from. */
  readonly homeDir: string;
  /** `PANEL_PROFILE`, or `undefined` when the session declares none. */
  readonly profile: PanelProfile | undefined;
  /** Owned path globs (`PANEL_OWNED_PATHS`, or `stage2_grill` default doc allowlist). */
  readonly ownedPaths: readonly string[];
  /** `PANEL_IPC_URL`, without a trailing slash. */
  readonly ipcUrl: string | undefined;
  /** `PANEL_IPC_TOKEN`. */
  readonly ipcToken: string | undefined;
  /** True when `PANEL_IPC_URL` or `PANEL_IPC_TOKEN` was explicitly injected via environment. */
  readonly ipcFromEnv: boolean;
  /** `PANEL_ORCHESTRATOR_PID`, when set. */
  readonly orchestratorPid: number | undefined;
  /** True when running inside a `pi-subagents` child process rather than the parent orchestrator. */
  readonly isSubagentChild: boolean;
  /** False when `PANEL_UNMANAGED=0` explicitly opts out of unmanaged reporting/tools. */
  readonly unmanagedEnabled: boolean;
  /** Process ID for workstation liveness supervision. */
  readonly pid: number;
  /** How often the unmanaged probe reports while idle. */
  readonly heartbeatIntervalMs: number;
}

/** True when this session was spawned and is driven by `panel-worker`. */
export function isManagedSession(config: BridgeConfig): boolean {
  return config.sessionId !== undefined || config.profile === "stage2_grill";
}

/** Where `local_ipc` publishes its endpoint for a developer's own `pi` to find. */
export interface PanelIpcPaths {
  /** `~/.panel`, created by `local_ipc` with mode `0700`. */
  readonly panelDir: string;
  /** `~/.panel/ipc.addr` — the bound loopback base URL. */
  readonly addrFile: string;
  /** `~/.panel/ipc.token` — the IPC token. */
  readonly tokenFile: string;
}

/** The `~/.panel` paths `local_ipc` publishes into, given a home directory. */
export function panelIpcPaths(home: string): PanelIpcPaths {
  const panelDir = join(home, PANEL_DIR_NAME);
  return {
    panelDir,
    addrFile: join(panelDir, IPC_ADDR_FILE),
    tokenFile: join(panelDir, IPC_TOKEN_FILE),
  };
}

/** Reads the `PANEL_*` environment into a `BridgeConfig`. */
export function loadBridgeConfig(
  env: NodeJS.ProcessEnv = process.env,
  options: { readonly cwd?: string; readonly homeDir?: string; readonly pid?: number } = {},
): BridgeConfig {
  const pid = options.pid ?? process.pid;
  const profile = parseProfile(env[PANEL_PROFILE_ENV]);
  const home = options.homeDir ?? nonEmpty(env.HOME) ?? homedir();
  const sessionId = nonEmpty(env[PANEL_SESSION_ID_ENV]);
  const injectedUrl = stripTrailingSlash(nonEmpty(env[PANEL_IPC_URL_ENV]));
  const injectedToken = nonEmpty(env[PANEL_IPC_TOKEN_ENV]);
  const orchestratorPidRaw = nonEmpty(env[PANEL_ORCHESTRATOR_PID_ENV]);
  const orchestratorPid = orchestratorPidRaw !== undefined ? Number(orchestratorPidRaw) : undefined;
  const isSubagentChild =
    env[PI_SUBAGENT_CHILD_ENV]?.trim() === "1" ||
    (orchestratorPid !== undefined && pid !== orchestratorPid);
  const unmanagedEnabled = env[PANEL_UNMANAGED_ENV]?.trim() !== "0";
  // Zero-config discovery for an unmanaged session (`docs/specs/production-hardening-and-fixes.md`
  // D-H6): `local_ipc` publishes its loopback endpoint under `~/.panel`, and a developer's own `pi`
  // needs no environment at all to report to it. A managed session never looks there — its endpoint
  // is the Worker that spawned it, and a file left behind by another Worker would be the wrong one.
  const published =
    sessionId === undefined && unmanagedEnabled && injectedUrl === undefined && injectedToken === undefined
      ? readPublishedIpc(home)
      : { url: undefined, token: undefined };
  const briefId = nonEmpty(env[PANEL_BRIEF_ID_ENV]);
  const ownedPaths = resolveOwnedPaths(env[PANEL_OWNED_PATHS_ENV], profile, briefId);
  return {
    cwd: options.cwd ?? process.cwd(),
    homeDir: home,
    sessionId,
    ticketId: nonEmpty(env[PANEL_TICKET_ID_ENV]),
    briefId,
    profile,
    ownedPaths,
    ipcUrl: injectedUrl ?? published.url,
    ipcToken: injectedToken ?? published.token,
    ipcFromEnv: injectedUrl !== undefined || injectedToken !== undefined,
    orchestratorPid,
    isSubagentChild,
    unmanagedEnabled,
    pid,
    heartbeatIntervalMs: parseInterval(env[PANEL_HEARTBEAT_INTERVAL_MS_ENV]),
  };
}

/**
 * The endpoint `local_ipc` published under `~/.panel`, or nothing when it published none.
 *
 * A terminal with no Worker running is an ordinary terminal, so a missing or unreadable file is not
 * an error: the bridge simply has no IPC endpoint and every tool says so. A half-published pair is
 * equally ordinary (the daemon writes the token first and the address once it is bound), and the
 * unset half stays unset rather than being invented.
 */
export function readPublishedIpc(home: string): { url: string | undefined; token: string | undefined } {
  const paths = panelIpcPaths(home);
  return {
    url: publishedUrl(readTrimmed(paths.addrFile)),
    token: nonEmpty(readTrimmed(paths.tokenFile)),
  };
}

function readTrimmed(path: string): string | undefined {
  try {
    return readFileSync(path, "utf8");
  } catch {
    return undefined;
  }
}

/**
 * `~/.panel/ipc.addr` as a base URL.
 *
 * The Worker writes the bound loopback base URL (`http://127.0.0.1:<port>`); a hand-written
 * `127.0.0.1:<port>` is accepted too, because the file is a developer-facing convenience and a
 * missing scheme is the obvious way to get it wrong.
 */
function publishedUrl(raw: string | undefined): string | undefined {
  const trimmed = nonEmpty(raw);
  if (trimmed === undefined) {
    return undefined;
  }
  const withScheme = /^https?:\/\//i.test(trimmed) ? trimmed : `http://${trimmed}`;
  return stripTrailingSlash(withScheme);
}

function parseProfile(raw: string | undefined): PanelProfile | undefined {
  switch (raw?.trim()) {
    case "stage2_explore":
    case "stage2_compare":
    case "stage2_grill":
    case "implement_flow_orchestrator":
      return raw.trim() as PanelProfile;
    default:
      return undefined;
  }
}

function resolveOwnedPaths(
  raw: string | undefined,
  profile: PanelProfile | undefined,
  briefId: string | undefined,
): readonly string[] {
  const parsed = raw
    ?.split(",")
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0);
  if (parsed !== undefined && parsed.length > 0) {
    return parsed;
  }
  if (profile === "stage2_grill") {
    return ["GLOSSARY.md", "docs/adr/**", briefId !== undefined ? `.scratch/${briefId}/**` : ".scratch/**"];
  }
  return [];
}

function parseInterval(raw: string | undefined): number {
  const parsed = Number.parseInt(raw?.trim() ?? "", 10);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : DEFAULT_HEARTBEAT_INTERVAL_MS;
}

function nonEmpty(raw: string | undefined): string | undefined {
  const trimmed = raw?.trim();
  return trimmed === undefined || trimmed.length === 0 ? undefined : trimmed;
}

function stripTrailingSlash(url: string | undefined): string | undefined {
  return url?.replace(/\/+$/, "");
}
