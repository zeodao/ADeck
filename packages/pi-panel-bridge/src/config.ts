// Everything `pi-panel-bridge` knows about the session it is loaded into.
//
// `panel-worker`'s `PiDriver` injects these variables when it spawns a managed session
// (`docs/specs/m6-agent-plugins.md` §Implementation Decisions 2); in a developer's own terminal they
// are simply absent, which is exactly how the bridge tells the two channels apart (`GLOSSARY.md` §1
// `ManagedAgentSession` / `UnmanagedAgentSession`).

/** Injected for managed sessions only; its presence mutes every lifecycle heartbeat. */
export const PANEL_SESSION_ID_ENV = "PANEL_SESSION_ID";

/** The role profile the session is constrained to. */
export const PANEL_PROFILE_ENV = "PANEL_PROFILE";

/** `http://127.0.0.1:<port>` of the Worker's `local_ipc` server. */
export const PANEL_IPC_URL_ENV = "PANEL_IPC_URL";

/** The `0600` `~/.panel/ipc.token` value every IPC request must carry. */
export const PANEL_IPC_TOKEN_ENV = "PANEL_IPC_TOKEN";

/** JSON array of globs the ticket may modify (`Stage3Ticket` sessions only). */
export const PANEL_OWNED_PATHS_ENV = "PANEL_OWNED_PATHS";

/** The ticket a `Stage3Ticket` session is implementing, when the Worker knows it. */
export const PANEL_TICKET_ID_ENV = "PANEL_TICKET_ID";

/** How often an unmanaged session reports a heartbeat when nothing else happens. */
export const PANEL_HEARTBEAT_INTERVAL_MS_ENV = "PANEL_HEARTBEAT_INTERVAL_MS";

/** The interval an unmanaged probe defaults to, in milliseconds. */
export const DEFAULT_HEARTBEAT_INTERVAL_MS = 15_000;

/** The role profiles `PiDriver` can inject. */
export type PanelProfile = "stage2_explore" | "stage2_compare" | "stage3_ticket";

/** A parsed, immutable view of the environment. */
export interface BridgeConfig {
  /** Absolute working directory the session runs in: the worktree root for managed sessions. */
  readonly cwd: string;
  /** `PANEL_SESSION_ID`, or `undefined` in a developer's terminal. */
  readonly sessionId: string | undefined;
  /** `PANEL_TICKET_ID`, when a ticket-scoped session carries one. */
  readonly ticketId: string | undefined;
  /** `PANEL_PROFILE`, or `undefined` when the session declares none. */
  readonly profile: PanelProfile | undefined;
  /** `PANEL_IPC_URL`, without a trailing slash. */
  readonly ipcUrl: string | undefined;
  /** `PANEL_IPC_TOKEN`. */
  readonly ipcToken: string | undefined;
  /** `PANEL_OWNED_PATHS`; an unparsable or absent value owns nothing. */
  readonly ownedPaths: readonly string[];
  /** How often the unmanaged probe reports while idle. */
  readonly heartbeatIntervalMs: number;
}

/** True when this session was spawned and is driven by `panel-worker`. */
export function isManagedSession(config: BridgeConfig): boolean {
  return config.sessionId !== undefined;
}

/** Reads the `PANEL_*` environment into a `BridgeConfig`. */
export function loadBridgeConfig(
  env: NodeJS.ProcessEnv = process.env,
  options: { readonly cwd?: string } = {},
): BridgeConfig {
  const profile = parseProfile(env[PANEL_PROFILE_ENV]);
  return {
    cwd: options.cwd ?? process.cwd(),
    sessionId: nonEmpty(env[PANEL_SESSION_ID_ENV]),
    ticketId: nonEmpty(env[PANEL_TICKET_ID_ENV]),
    profile,
    ipcUrl: stripTrailingSlash(nonEmpty(env[PANEL_IPC_URL_ENV])),
    ipcToken: nonEmpty(env[PANEL_IPC_TOKEN_ENV]),
    ownedPaths: parseOwnedPaths(env[PANEL_OWNED_PATHS_ENV]),
    heartbeatIntervalMs: parseInterval(env[PANEL_HEARTBEAT_INTERVAL_MS_ENV]),
  };
}

/** `PANEL_OWNED_PATHS` as a glob list; anything unparsable owns nothing rather than everything. */
export function parseOwnedPaths(raw: string | undefined): readonly string[] {
  if (raw === undefined || raw.trim().length === 0) {
    return [];
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw) as unknown;
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) {
    return [];
  }
  return parsed.filter((entry): entry is string => typeof entry === "string");
}

function parseProfile(raw: string | undefined): PanelProfile | undefined {
  switch (raw?.trim()) {
    case "stage2_explore":
    case "stage2_compare":
    case "stage3_ticket":
      return raw.trim() as PanelProfile;
    default:
      return undefined;
  }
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
