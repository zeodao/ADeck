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

import { basename } from "node:path";

import type { BridgeConfig } from "./config.ts";
import { isManagedSession } from "./config.ts";
import type { IpcTransport } from "./ipc-client.ts";
import { pathIsOwned } from "./owned-paths.ts";
import { relativeInside, resolvePathInput } from "./paths.ts";
import type { ToolCallEvent, ToolCallEventResult } from "./pi-api.ts";

/** `POST /ipc/v1/tier2/gate-check`. */
export const TIER2_GATE_CHECK_ENDPOINT = "/ipc/v1/tier2/gate-check";

/**
 * How long the gate-check request may wait for the Commander.
 *
 * This is the in-place half of ADR-0013: `POST /ipc/v1/tier2/gate-check` suspends its response for
 * up to `600s` while the `Tier2ApprovalGate` card is open, so the `tool_call` that asked is held
 * open too and the live session continues with `allow` or `deny` — no restart, no lost context. A
 * client deadline at or below `600s` would abort approvals the Worker is still honouring and turn
 * an answer the Commander did give into a fail-closed timeout, so this sits above it with the same
 * margin `ask_human_decision` uses (`ipc-client.ts::HUMAN_ASK_TIMEOUT_MS`).
 */
export const TIER2_GATE_CHECK_TIMEOUT_MS = 660_000;

/**
 * Tools that write into the working tree, mirroring `panel-worker`'s `WRITE_TOOLS` so the pre-turn
 * gate and the post-turn Phase A verifier agree on what counts as a write.
 */
export const WRITE_TOOL_NAMES = ["write", "edit", "create", "multiedit", "apply_patch", "insert"] as const;

/** Tools whose input is a shell command line, mirroring `panel-worker`'s `SHELL_TOOLS`. */
export const SHELL_TOOL_NAMES = ["bash", "powershell", "shell", "exec", "run_command"] as const;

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
  "git config",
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
  /**
   * Overrides how long the gate-check may block. Tests set a short deadline to prove the fail-closed
   * branch; nothing else should: the default is what ADR-0013 requires.
   */
  readonly gateTimeoutMs?: number;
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
/**
 * git's global options — the ones that sit *between* `git` and the subcommand.
 *
 * `git -C . push`, `git --no-pager reset --hard` and `git --git-dir=/tmp/other checkout` are the
 * examples the ticket names: the operation is `push`/`reset --hard`/`checkout`, but a substring match
 * against the pattern list never sees it, because a global option stands in between. Folding them
 * away leaves the subcommand in the position the patterns expect.
 */
const GIT_GLOBAL_OPTIONS_WITH_VALUE = [
  "-C",
  "-c",
  "--git-dir",
  "--work-tree",
  "--namespace",
  "--super-prefix",
  "--exec-path",
  "--config-env",
] as const;

/** git's global options that stand alone. */
const GIT_GLOBAL_OPTION_FLAGS = [
  "-p",
  "-P",
  "--paginate",
  "--no-pager",
  "--no-replace-objects",
  "--no-optional-locks",
  "--no-lazy-fetch",
  "--no-advice",
  "--bare",
  "--literal-pathspecs",
  "--glob-pathspecs",
  "--noglob-pathspecs",
  "--icase-pathspecs",
  "--version",
  "--html-path",
  "--man-path",
  "--info-path",
] as const;

/** The `rm` short flags that make a delete recursive or forceful, and so the ones that matter. */
const RM_SHORT_FLAG_CLUSTER = /^-[rRfiv]+$/;

/**
 * A command line in the form the Tier 2 gate compares patterns against.
 *
 * This is a line-for-line mirror of `local_ipc::normalize_command`, and the test beside it asserts
 * the same fixture table that function's test asserts. The bridge asks and the Worker answers, so a
 * spelling the bridge does not recognise is a command that runs with no card at all.
 *
 * Three normalisations, each of which only ever widens the match — the fail-closed direction for a
 * hook whose whole job is to ask before a command runs:
 *
 * 1. **Shell quoting is dropped** — quote characters and backslashes, a backslash-escaped space
 *    staying a space — and every whitespace run collapses to one space. `git  push`, `git\tpush`,
 *    `git\ push` and `git "push"` are all `git push`. Dropping the quotes is also what makes a
 *    wrapper transparent: `sh -c 'git push'`, `bash -c "rm -rf /"`, `python3 -c 'os.system("git
 *    push")'`, `node -e '…execSync("git push")'` and `eval 'git push'` all carry the wrapped
 *    command as a visible substring, so the pattern list sees it without a second parser.
 * 2. **git's global options are folded away**, so `git -C . push` is `git push`.
 * 3. **`rm`'s short flags are canonicalised**, so `rm -fr /`, `rm -r -f /`, `rm -Rf /` and
 *    `rm --recursive --force /` are all `rm -rf /`. Anything not recognised is left exactly as it
 *    was typed.
 */
export function normalizeCommand(command: string): string {
  return canonicalizeRmFlags(foldGitGlobalOptions(unquotedWords(command))).join(" ");
}

/** The command's words with shell quoting dropped and whitespace runs collapsed. */
function unquotedWords(command: string): string[] {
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
  return unquoted.join("").split(WHITESPACE_RUN).filter((word) => word.length > 0);
}

/**
 * The command word inside one token: the last path segment, with shell or interpreter wrapper
 * punctuation (`(`, `)`, `;`, `&`, `|`, `` ` ``, quotes, brackets) stripped off.
 *
 * Mirrors `local_ipc::command_word`: when a high-risk command is wrapped in an interpreter call
 * (`python3 -c 'os.system("rm -fr /")'`, `node -e 'execSync("git -C . push")'`), dropping quotes
 * leaves `os.system(rm` or `execSync(git` as one token; extracting the innermost command word lets
 * the `git` and `rm` normalizers recognise it instead of letting it slip past the L1 guard.
 */
function commandWord(token: string): string {
  const segments = token.split(/[();&|`"'[\]{},:]+/).filter((segment) => segment.length > 0);
  const innermost = segments.at(-1) ?? token;
  return basename(innermost);
}

/** `words` with every `git <global options…>` prefix reduced to a bare `git`. */
function foldGitGlobalOptions(words: readonly string[]): string[] {
  const folded: string[] = [];
  for (let index = 0; index < words.length; index += 1) {
    const word = words[index] as string;
    if (commandWord(word) !== "git") {
      folded.push(word);
      continue;
    }
    folded.push("git");
    let cursor = index + 1;
    while (cursor < words.length) {
      const candidate = words[cursor] as string;
      if ((GIT_GLOBAL_OPTION_FLAGS as readonly string[]).includes(candidate)) {
        cursor += 1;
        continue;
      }
      if ((GIT_GLOBAL_OPTIONS_WITH_VALUE as readonly string[]).includes(candidate)) {
        cursor += 2;
        continue;
      }
      if (isInlineGitGlobalOption(candidate)) {
        cursor += 1;
        continue;
      }
      break;
    }
    // Everything from `index + 1` to `cursor - 1` was a global option: the loop resumes at the
    // subcommand, which is pushed on the next iteration.
    index = cursor - 1;
  }
  return folded;
}

/** True for the `--git-dir=…` / `-C…` / `-c…` spellings of a global option that takes a value. */
function isInlineGitGlobalOption(word: string): boolean {
  if (word.startsWith("--")) {
    const equals = word.indexOf("=");
    if (equals === -1) {
      return false;
    }
    return (GIT_GLOBAL_OPTIONS_WITH_VALUE as readonly string[]).includes(word.slice(0, equals));
  }
  return /^-[Cc].+/.test(word);
}

/** `words` with `rm`'s recursive/force spellings collapsed into one `-rf` (or `-r`, or `-f`). */
function canonicalizeRmFlags(words: readonly string[]): string[] {
  const canonical: string[] = [];
  for (let index = 0; index < words.length; index += 1) {
    const word = words[index] as string;
    if (commandWord(word) !== "rm") {
      canonical.push(word);
      continue;
    }
    canonical.push("rm");
    let recursive = false;
    let force = false;
    const consumed: string[] = [];
    let cursor = index + 1;
    while (cursor < words.length) {
      const token = words[cursor] as string;
      if (token === "--") {
        break;
      }
      if (RM_SHORT_FLAG_CLUSTER.test(token)) {
        recursive = recursive || token.includes("r") || token.includes("R");
        force = force || token.includes("f");
        consumed.push(token);
        cursor += 1;
        continue;
      }
      if (token === "--recursive") {
        recursive = true;
        consumed.push(token);
        cursor += 1;
        continue;
      }
      if (token === "--force") {
        force = true;
        consumed.push(token);
        cursor += 1;
        continue;
      }
      break;
    }
    if (recursive || force) {
      canonical.push(`-${recursive ? "r" : ""}${force ? "f" : ""}`);
    } else {
      // Nothing destructive to canonicalise: keep the flags exactly as they were typed.
      canonical.push(...consumed);
    }
    index = cursor - 1;
  }
  return canonical;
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

  // Exactly the resolution `pi`'s own `write`/`edit` tools perform before touching the filesystem
  // (`normalizePath` for `@`/`~/`/`file:`, then a plain resolve), and then `realpath`, because a
  // symlink inside the worktree can point anywhere. Judging a differently-spelled or differently-
  // resolved path than the one that gets written is how a boundary check silently stops being one.
  const absolute = resolvePathInput(target, config.cwd, { homeDir: config.homeDir });
  const relativeTarget = relativeInside(config.cwd, absolute);
  if (relativeTarget === undefined || relativeTarget.length === 0) {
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

  const outcome = await client.post(
    TIER2_GATE_CHECK_ENDPOINT,
    "tier2_gate_check",
    {
      session_id: config.sessionId,
      brief_id: config.briefId ?? null,
      ticket_id: config.ticketId ?? null,
      tool_name: event.toolName,
      target: command,
      owned_paths: [...config.ownedPaths],
    },
    // Held open for as long as the Worker may hold the decision (ADR-0013).
    { timeoutMs: options.gateTimeoutMs ?? TIER2_GATE_CHECK_TIMEOUT_MS },
  );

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
        // In place, in this turn: the Commander approved the open card, or a one-shot grant from an
        // earlier Escalation Resume is still unspent. `block: false` is the explicit allow — the
        // live `tool_call` proceeds without the session ever being restarted (ADR-0013).
        return { block: false };
      }
      if (verdict.decision === "block") {
        return { block: true, reason: `Tier 2 policy forbids '${command}': ${verdict.reason}` };
      }
      // `await_human_approval`: the Worker answered without holding the call open, so this is a
      // Worker that cannot block (`docs/adr/0013-…` replaced exactly this path). The card is queued,
      // and the refusal is per **turn**: the Commander's later approval reaches the replacement
      // session on the Escalation Resume, where `panel-worker` holds it as a one-shot Tier 2
      // approval for that ticket (`docs/adr/0009-a-tier2-approval-is-a-one-shot-grant.md`). So the
      // model must stop here rather than retry or rephrase — the identical command in the resumed
      // session is the one the gate lets through, once.
      return {
        block: true,
        reason: `'${command}' needs Commander approval (${verdict.reason}). A Tier 2 approval card was queued in panel-web for the Commander, and this Worker answered without holding the call open, so the command is refused for this turn. Do not retry or rephrase the command in this turn.`,
      };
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
  const raw = dataRecord?.["decision"];
  const reason = dataRecord?.["reason"];
  // `deny` is the blocking Worker's spelling of the same verdict (`docs/adr/0013-…`); either one
  // must stop the command, so both map to the one blocking branch.
  const decision =
    raw === "allow" || raw === "await_human_approval" ? raw : raw === "block" || raw === "deny" ? "block" : undefined;
  if (decision === undefined) {
    return undefined;
  }
  return { decision, reason: typeof reason === "string" ? reason : "(no reason given)" };
}

function describeBoundary(ownedPaths: readonly string[]): string {
  return ownedPaths.length === 0 ? "no owned_paths declared" : ownedPaths.join(", ");
}
