// The `tool_call` hook: the boundary that stops a write before it happens.
//
// Two rules, deliberately different in character:
//
// * `write`/`edit` in a `stage3_ticket` session are checked **locally and synchronously** against
//   `PANEL_OWNED_PATHS`. Resolving the path with `path.resolve(cwd, target)` first is what makes
//   `..` and absolute spellings visible before the glob matcher ever sees them, and the matcher
//   itself is the same one Phase A uses (`src/owned-paths.ts`).
// * a high-risk `bash` command is *not* judged here: the hook asks the Worker's
//   `POST /ipc/v1/tier2/gate-check`, which owns the Tier 2 policy and queues the approval card. The
//   bridge only knows enough to decide that the command is worth asking about.
//
// When the gate cannot be consulted — no client, a stale token, a dead daemon — the hook fails
// closed. A high-risk command that runs because the policy server was unreachable is exactly the
// failure this hook exists to prevent.

import { isAbsolute, relative, resolve } from "node:path";

import type { BridgeConfig } from "./config.ts";
import { isManagedSession } from "./config.ts";
import type { IpcTransport } from "./ipc-client.ts";
import { pathIsOwned } from "./owned-paths.ts";
import type { ToolCallEvent, ToolCallEventResult } from "./pi-api.ts";

/** `POST /ipc/v1/tier2/gate-check`. */
export const TIER2_GATE_CHECK_ENDPOINT = "/ipc/v1/tier2/gate-check";

/**
 * Tools that write into the working tree, mirroring `panel-worker`'s `WRITE_TOOLS` so the pre-turn
 * gate and the post-turn Phase A verifier agree on what counts as a write.
 */
export const WRITE_TOOL_NAMES = ["write", "edit", "create", "multiedit", "apply_patch", "insert"] as const;

/** Tools whose input is a shell command line, mirroring `panel-worker`'s `SHELL_TOOLS`. */
export const SHELL_TOOL_NAMES = ["bash", "shell", "exec", "run_command"] as const;

/**
 * Commands worth asking the Tier 2 gate about, mirroring `local_ipc::Tier2Policy::default`.
 *
 * They are deliberately the same substrings: the bridge decides only *whether to ask*, and the
 * Worker decides what the answer is, so a drift here would show up as a command that is silently
 * never gated. The Worker's policy matches substrings of the command in [`normalizeCommand`]'s form,
 * so that is the form this list is matched against.
 */
export const HIGH_RISK_COMMAND_PATTERNS = [
  // Commander approval required.
  "git push",
  "git reset --hard",
  "git checkout",
  "git switch",
  "git worktree",
  "git remote",
  "git tag -d",
  ".git/config",
  "curl ",
  "wget ",
  "ssh ",
  "scp ",
  "rsync ",
  "nc ",
  "ncat ",
  // Never allowed, approval or not.
  "rm -rf /",
  "rm -rf ~",
  "sudo ",
  "mkfs",
  "chmod 777 /",
] as const;

/** What the guard needs: the session's config and, for the Tier 2 gate, the IPC client. */
export interface ToolCallGuardOptions {
  readonly config: BridgeConfig;
  readonly client?: IpcTransport;
}

/**
 * A run of Unicode `White_Space` characters — the set Rust's `char::is_whitespace` (and so
 * `str::split_whitespace`) splits on, spelled out so the two normal forms cannot differ on an exotic
 * space: JavaScript's `\s` also matches `\uFEFF`, which Rust does not.
 */
const WHITESPACE_RUN = /[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/u;

/**
 * A command line in the form the Tier 2 gate compares patterns against.
 *
 * This is a line-for-line mirror of `local_ipc::normalize_command`, and the test beside it asserts
 * the same fixture table that function's test asserts. The bridge asks and the Worker answers, so a
 * spelling the bridge does not recognise is a command that runs with no card at all: `git  push`,
 * `git\tpush`, `git\ push` and `git "push"` must all be `git push` here too.
 *
 * Shell quoting is dropped — quote characters and backslashes, a backslash-escaped space staying a
 * space — and every whitespace run collapses to one space. That can only widen the match (a quoted
 * `'rm -rf /'` inside an `echo` is gated too), which is the fail-closed direction for a hook whose
 * whole job is to ask before a command runs.
 */
export function normalizeCommand(command: string): string {
  const unquoted: string[] = [];
  let escaped = false;
  for (const character of command) {
    if (escaped) {
      unquoted.push(character);
      escaped = false;
      continue;
    }
    if (character === "\\") {
      escaped = true;
      continue;
    }
    if (character === '"' || character === "'") {
      continue;
    }
    unquoted.push(character);
  }
  return unquoted.join("").split(WHITESPACE_RUN).filter((word) => word.length > 0).join(" ");
}

/** True when `command` matches the Tier 2 pattern list, in the gate's normal form. */
export function isHighRiskBashCommand(command: string): boolean {
  const normalized = normalizeCommand(command);
  return HIGH_RISK_COMMAND_PATTERNS.some((pattern) => normalized.includes(pattern));
}

/** The `tool_call` handler `pi.on("tool_call", …)` registers. */
export function createToolCallGuard(
  options: ToolCallGuardOptions,
): (event: ToolCallEvent) => Promise<ToolCallEventResult | undefined> {
  return async (event) => {
    if (isWriteToolName(event.toolName)) {
      return writeCallVerdict(event, options.config);
    }
    if (isShellToolName(event.toolName)) {
      return await shellCallVerdict(event, options);
    }
    return undefined;
  };
}

/** True when the tool mutates a file. */
export function isWriteToolName(toolName: string): boolean {
  return (WRITE_TOOL_NAMES as readonly string[]).includes(toolName.trim().toLowerCase());
}

/** True when the tool's input is a command line. */
export function isShellToolName(toolName: string): boolean {
  return (SHELL_TOOL_NAMES as readonly string[]).includes(toolName.trim().toLowerCase());
}

/** The target path a write-shaped tool call names, when it names one. */
export function writeTargetOf(input: unknown): string | undefined {
  if (typeof input !== "object" || input === null) {
    return undefined;
  }
  const record = input as Record<string, unknown>;
  for (const key of ["path", "file_path", "filePath"]) {
    const value = record[key];
    if (typeof value === "string" && value.trim().length > 0) {
      return value;
    }
  }
  return undefined;
}

/** The command line a shell-shaped tool call names, when it names one. */
export function shellCommandOf(input: unknown): string | undefined {
  if (typeof input !== "object" || input === null) {
    return undefined;
  }
  const record = input as Record<string, unknown>;
  const value = record["command"] ?? record["cmd"];
  return typeof value === "string" && value.trim().length > 0 ? value : undefined;
}

function writeCallVerdict(event: ToolCallEvent, config: BridgeConfig): ToolCallEventResult | undefined {
  // Only a ticket-scoped session has a boundary to enforce. Stage 2 sessions have no write tools at
  // all (`--tools read,grep,find,ls`), so there is nothing to check and nothing to invent.
  if (config.profile !== "stage3_ticket") {
    return undefined;
  }

  const target = writeTargetOf(event.input);
  if (target === undefined) {
    return {
      block: true,
      reason: `${event.toolName} was blocked: the call names no target path, so it cannot be checked against the ticket's owned_paths (${describeBoundary(config.ownedPaths)}). Name the file explicitly.`,
    };
  }

  const relativeTarget = repoRelative(config.cwd, target);
  if (relativeTarget === undefined) {
    return {
      block: true,
      reason: `File path '${target}' is outside the session worktree (${config.cwd}); a ticket may only write inside its own worktree.`,
    };
  }

  if (!pathIsOwned(config.ownedPaths, relativeTarget)) {
    return {
      block: true,
      reason: `File path '${target}' is outside ticket owned_paths boundary: [${describeBoundary(config.ownedPaths)}]. Change only the files this ticket owns, or ask the Commander for a scope change.`,
    };
  }

  return undefined;
}

async function shellCallVerdict(
  event: ToolCallEvent,
  options: ToolCallGuardOptions,
): Promise<ToolCallEventResult | undefined> {
  const { config, client } = options;
  const command = shellCommandOf(event.input);
  if (command === undefined) {
    return {
      block: true,
      reason: `${event.toolName} was blocked: the call carries no command string, so the Tier 2 policy cannot be consulted.`,
    };
  }
  if (!isHighRiskBashCommand(command)) {
    return undefined;
  }

  // The Tier 2 gate is a managed-session policy: `local_ipc` identifies the session by
  // `PANEL_SESSION_ID`. An unmanaged developer terminal (`GLOSSARY.md` §1) carries no `PANEL_PROFILE`
  // at all, so `index.ts` does not even register this hook for it — reaching here without a session
  // id therefore means a session that *claims* a managed profile the Worker cannot name. That is a
  // contradiction, and this file is otherwise fail-closed, so it blocks rather than letting a
  // `stage3_ticket` profile run a Tier 2 command unchecked.
  if (!isManagedSession(config)) {
    return {
      block: true,
      reason: `The command ${JSON.stringify(command)} matches a Tier 2 pattern, but this session carries PANEL_PROFILE=${config.profile ?? "(none)"} with no PANEL_SESSION_ID, so the Worker cannot check it. Refusing rather than running it unchecked.`,
    };
  }

  if (client === undefined || config.ipcUrl === undefined || config.ipcToken === undefined) {
    return {
      block: true,
      reason: `The command ${JSON.stringify(command)} matches a Tier 2 pattern, but the bridge has no IPC endpoint (PANEL_IPC_URL/PANEL_IPC_TOKEN) to check it against. Refusing rather than running it unchecked.`,
    };
  }

  const outcome = await client.post(TIER2_GATE_CHECK_ENDPOINT, "tier2_gate_check", {
    session_id: config.sessionId,
    ticket_id: config.ticketId ?? null,
    tool_name: event.toolName,
    target: command,
    owned_paths: [...config.ownedPaths],
  });

  switch (outcome.kind) {
    case "accepted": {
      const verdict = parseGateDecision(outcome.body);
      if (verdict === undefined) {
        return {
          block: true,
          reason: `The Tier 2 gate answered without a decision for ${JSON.stringify(command)}; refusing rather than running it unchecked.`,
        };
      }
      if (verdict.decision === "allow") {
        return undefined;
      }
      if (verdict.decision === "await_human_approval") {
        // No waiter exists on this side: the Tier 2 gate answers synchronously and the card is what
        // the Commander decides. The refusal is per **turn**. The approval does not come back as a
        // held-open call either — that seam has no owner (`docs/adr/0006-decisions-are-delivered-
        // by-the-ask-identity.md`) — it reaches the ticket on the Escalation Resume: the Hub
        // re-dispatches the ticket with the approved operation, and `panel-worker` holds it as a
        // one-shot Tier 2 approval for that ticket
        // (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). So the model must stop here
        // rather than retry or rephrase: the identical command in the *resumed* session is the one
        // the gate lets through, once.
        return {
          block: true,
          reason: `'${command}' needs Commander approval (${verdict.reason}). A Tier 2 approval card was queued in panel-web for the Commander, and the call is refused for this turn: this bridge does not hold it open. Do not retry or rephrase the command in this turn.`,
        };
      }
      return { block: true, reason: `Tier 2 policy forbids '${command}': ${verdict.reason}` };
    }
    case "violations":
      return {
        block: true,
        reason: `The Tier 2 gate rejected the request for ${JSON.stringify(command)}: ${outcome.violations
          .map((violation) => `${violation.field_path}: ${violation.message}`)
          .join("; ")}`,
      };
    case "rejected":
      return {
        block: true,
        reason: `The Tier 2 gate could not be consulted for ${JSON.stringify(command)}: ${outcome.message}. Refusing rather than running it unchecked.`,
      };
    case "transport_error":
      return {
        block: true,
        reason: `The Tier 2 gate could not be consulted for ${JSON.stringify(command)}: ${outcome.message}. Refusing rather than running it unchecked.`,
      };
  }
}

interface GateDecision {
  readonly decision: "allow" | "block" | "await_human_approval";
  readonly reason: string;
}

function parseGateDecision(body: unknown): GateDecision | undefined {
  const record = typeof body === "object" && body !== null ? (body as Record<string, unknown>) : undefined;
  const data = record?.["data"];
  const dataRecord = typeof data === "object" && data !== null ? (data as Record<string, unknown>) : undefined;
  const decision = dataRecord?.["decision"];
  const reason = dataRecord?.["reason"];
  if (decision !== "allow" && decision !== "block" && decision !== "await_human_approval") {
    return undefined;
  }
  return { decision, reason: typeof reason === "string" ? reason : "(no reason given)" };
}

/** `target` as a worktree-relative path, or `undefined` when it leaves the worktree. */
function repoRelative(cwd: string, target: string): string | undefined {
  const resolved = resolve(cwd, target);
  const fromRoot = relative(cwd, resolved);
  if (fromRoot.length === 0 || isAbsolute(fromRoot) || fromRoot === ".." || fromRoot.startsWith(`..${"/"}`)) {
    return undefined;
  }
  return fromRoot;
}

function describeBoundary(ownedPaths: readonly string[]): string {
  return ownedPaths.length === 0 ? "no owned_paths declared" : ownedPaths.join(", ");
}
