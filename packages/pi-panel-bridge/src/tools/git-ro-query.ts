// `git_ro_query` — the read-only Git whitelist a `Stage2ReadOnly` session gets instead of `bash`.
//
// `PiDriver` spawns Stage 2 with `--mode rpc --tools read,grep,find,ls`, so the agent has no shell
// and no way to inspect history. This tool restores exactly the read-only slice of that ability
// (`docs/specs/m6-agent-plugins.md` §Implementation Decisions 3): a fixed subcommand whitelist, no
// flag that can write or spawn a process, no path that leaves the worktree, and a real
// `execFile("git", …)` so there is no shell for an argument to escape through.
//
// Refusals happen *before* git is spawned, and they come back as `isError: true` with the reason, so
// the model can rephrase immediately instead of guessing why an empty result appeared.

import { execFile } from "node:child_process";
import { resolve } from "node:path";

import { type Static, Type } from "typebox";

import type { ToolDefinition, ToolExecutionResult } from "../pi-api.ts";
import { deepestRealpath, relativeInside } from "../paths.ts";

/** The only subcommands a Stage 2 session may run. */
export const GIT_RO_SUBCOMMANDS = ["status", "log", "show", "diff", "ls-files", "blame"] as const;

/** One whitelisted subcommand. */
export type GitRoSubcommand = (typeof GIT_RO_SUBCOMMANDS)[number];

/**
 * Flags every invocation carries before the subcommand, and why they are not optional.
 *
 * `--no-pager` keeps git from spawning a pager process; `--no-optional-locks` keeps a read from
 * taking `index.lock`, so a "read-only" query can never mutate the worktree it inspects.
 */
export const SAFE_GLOBAL_FLAGS = ["--no-pager", "--no-optional-locks"] as const;

/**
 * Flags every *diff-consuming* subcommand carries, so `.gitattributes` / `.git/config` cannot make
 * git run a program.
 *
 * A repository can bind an external diff (`diff.external`, `diff.<driver>.command`) or a textconv
 * filter to a path, neither of which is visible in the argument list, and both of which are process
 * spawns driven by repository content. `--no-ext-diff` and `--no-textconv` are what disable them,
 * and they are subcommand options — `git --no-ext-diff status` is rejected by git itself, so they
 * are injected after the subcommand, and only for the subcommands that diff file contents.
 */
export const SAFE_DIFF_FLAGS = ["--no-ext-diff", "--no-textconv"] as const;

/** The whitelisted subcommands that read file contents into a diff. */
export const DIFF_CONSUMING_SUBCOMMANDS = ["log", "show", "diff", "blame"] as const;

/**
 * Flag prefixes that turn a "read-only" query into a write, a process spawn, a different
 * repository, or an arbitrary file read: `--exec`/`--upload-pack`/`--receive-pack` run commands,
 * `--output` writes a file, `--config-env` injects configuration, `--git-dir`/`--work-tree` move git
 * out of the worktree this session is confined to, and the rest point git at a file the caller chose
 * (`--contents`, `--exclude-from`, `--ignore-revs-file`, `--no-index`, `--ext-diff`, `--textconv`,
 * `-X`): `git blame --contents=/etc/passwd README.md` renders a file it was never allowed to read.
 *
 * There is no allow-list of "safe" flags instead, because git keeps growing flags whose safety would
 * have to be re-argued. Global `-c`/`-C` are deliberately *not* here: the tool always builds
 * `<subcommand> <flags…>`, where `git blame -C` is copy detection and `git log -c` is a combined
 * diff, and where git's global `-c`/`--git-dir` cannot appear at all (`validateGitQuery` still
 * refuses both in the pre-subcommand position, so a future reordering cannot smuggle one in).
 */
export const FORBIDDEN_FLAG_PREFIXES = [
  "--exec",
  "--output",
  "--upload-pack",
  "--receive-pack",
  "--config-env",
  "--git-dir",
  "--work-tree",
  "--no-index",
  "--ext-diff",
  "--textconv",
  "--contents",
  "--exclude-from",
  "--ignore-revs-file",
  "-X",
] as const;

/**
 * The flags that may only appear *before* a subcommand, where they are git-wide configuration or a
 * repository relocation rather than the subcommand's own option.
 */
export const FORBIDDEN_GLOBAL_FLAG_PREFIXES = [
  "-c",
  "-C",
  "--config-env",
  "--git-dir",
  "--work-tree",
  "--namespace",
  "--exec-path",
] as const;

/**
 * Characters refused in any argument, because a shell would act on them.
 *
 * This is deliberately coarse: no shell is involved (`git_ro_query` passes an argv array to
 * `spawn`), so these are not *dangerous* here — they are the signature of a caller who thought it
 * was writing a shell command, and refusing them keeps one rule instead of a per-subcommand
 * argument grammar. The cost is real and accepted: a legitimate read such as
 * `log --grep='a|b'`, or a `pathspec` containing `&`, is refused rather than parsed. A finer gate
 * would need to know which arguments are patterns; until someone needs it, over-refusing is the
 * safe side of the trade, so the answer to such a query is "pass the token itself", not a rewrite.
 */
export const SHELL_METACHARACTERS = [";", "|", "&", "$", "`", ">", "<", "\n", "\r", "\\"] as const;

/** how much stdout the model sees before the answer is truncated */
export const MAX_OUTPUT_CHARS = 32_000;

/** How long one query may run. */
export const DEFAULT_GIT_TIMEOUT_MS = 10_000;

/** One git invocation's outcome, whatever the exit status. */
export interface GitRunResult {
  readonly stdout: string;
  readonly stderr: string;
  readonly exitCode: number;
}

/** How a query is executed; injectable so a test can prove a refusal never spawns git. */
export type GitRunner = (args: readonly string[], cwd: string) => Promise<GitRunResult>;

/** Structured details returned alongside the model-facing text. */
export interface GitRoQueryDetails {
  readonly subcommand: string;
  readonly args: readonly string[];
  readonly exitCode: number;
  readonly truncated: boolean;
}

/** What `createGitRoQueryTool` needs. */
export interface GitRoQueryOptions {
  /** The worktree root every path argument must stay inside. */
  readonly cwd: string;
  readonly timeoutMs?: number;
  readonly runGit?: GitRunner;
}

const gitRoQueryParameters = Type.Object({
  subcommand: Type.String({
    description: `One of ${GIT_RO_SUBCOMMANDS.join(", ")}`,
  }),
  args: Type.Optional(
    Type.Array(Type.String(), {
      description:
        "Extra arguments for the subcommand, e.g. [\"--oneline\", \"-20\"] or [\"HEAD:a.txt\"]. No path may leave the worktree.",
    }),
  ),
});

type GitRoQueryParams = Static<typeof gitRoQueryParameters>;

/** `git_ro_query`. */
export function createGitRoQueryTool(
  options: GitRoQueryOptions,
): ToolDefinition<typeof gitRoQueryParameters, GitRoQueryDetails> {
  const runGit = options.runGit ?? defaultGitRunner(options.timeoutMs ?? DEFAULT_GIT_TIMEOUT_MS);

  return {
    name: "git_ro_query",
    label: "git_ro_query",
    description: [
      "Run one read-only Git query in this worktree.",
      `Allowed subcommands: ${GIT_RO_SUBCOMMANDS.join(", ")}.`,
      "There is no shell: pass arguments as an array, one per token. Flags that write, spawn a process, or point git at another repository are refused, as is any path outside the worktree.",
      "Use it to read history and symbol evolution (log, show, blame, diff) that `read`/`grep` cannot reach.",
    ].join(" "),
    parameters: gitRoQueryParameters,
    executionMode: "sequential",
    annotations: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false },
    async execute(
      _toolCallId: string,
      params: GitRoQueryParams,
    ): Promise<ToolExecutionResult<GitRoQueryDetails>> {
      const args = params.args ?? [];
      const refusal = validateGitQuery(params.subcommand, args, options.cwd);
      if (refusal !== undefined) {
        return {
          content: [{ type: "text", text: refusal }],
          details: { subcommand: params.subcommand, args, exitCode: -1, truncated: false },
          isError: true,
        };
      }

      const invocation = buildGitInvocation(params.subcommand, args);
      const run = await runGit(invocation, options.cwd);
      const combined = formatOutput(run);
      const truncated = combined.length > MAX_OUTPUT_CHARS;
      const body = truncated
        ? `${combined.slice(0, MAX_OUTPUT_CHARS)}\n[output truncated at ${MAX_OUTPUT_CHARS} characters — narrow the query with a path or a revision range]`
        : combined;
      return {
        content: [{ type: "text", text: body.length > 0 ? body : "(no output)" }],
        details: {
          subcommand: params.subcommand,
          args,
          exitCode: run.exitCode,
          truncated,
        },
        ...(run.exitCode === 0 ? {} : { isError: true }),
      };
    },
  };
}

/**
 * The argv one query runs as: the injected safe flags, the subcommand, and the caller's arguments.
 *
 * Exported because the flags are the security property, not an implementation detail: the test
 * beside this asserts them, and `validateGitQuery` validates *this* argv rather than the raw
 * argument list, so what is checked is exactly what is spawned.
 */
export function buildGitInvocation(subcommand: string, args: readonly string[]): string[] {
  const normalized = subcommand.trim();
  const diffFlags = (DIFF_CONSUMING_SUBCOMMANDS as readonly string[]).includes(normalized)
    ? [...SAFE_DIFF_FLAGS]
    : [];
  return [...SAFE_GLOBAL_FLAGS, normalized, ...diffFlags, ...args];
}

/**
 * Why `git <subcommand> <args…>` must not run, or `undefined` when it may.
 *
 * Exported because the rule itself — not just its use — is the thing the ticket asks for, and it is
 * the part a reviewer has to be able to read without following a tool call.
 */
export function validateGitQuery(
  subcommand: string,
  args: readonly string[],
  cwd: string,
): string | undefined {
  const normalized = subcommand.trim();
  if (!(GIT_RO_SUBCOMMANDS as readonly string[]).includes(normalized)) {
    return `git_ro_query runs only the read-only subcommands ${GIT_RO_SUBCOMMANDS.join(", ")}; ${JSON.stringify(subcommand)} is not one of them. Use read/grep/ls for files, and ask the Worker for anything else.`;
  }

  const invocation = buildGitInvocation(normalized, args);
  const subcommandIndex = SAFE_GLOBAL_FLAGS.length;

  for (const [index, arg] of invocation.entries()) {
    if (index < subcommandIndex) {
      // The pre-subcommand position is the only place git reads `-c`/`-C`/`--git-dir` as *global*
      // flags — the ones that inject configuration or relocate the repository — so nothing of that
      // shape is ever allowed there. The caller cannot reach this position at all (arguments are
      // appended after the subcommand); this is the invariant that keeps it that way when the
      // injected flag set changes.
      const globalOnly = FORBIDDEN_GLOBAL_FLAG_PREFIXES.find((prefix) => arg.startsWith(prefix));
      if (globalOnly !== undefined) {
        return `the global flag ${JSON.stringify(arg)} must not precede the subcommand: ${JSON.stringify(globalOnly)} reconfigures git or points it at another repository instead of reading this worktree.`;
      }
      continue;
    }
    if (index === subcommandIndex) {
      continue;
    }
    if (typeof arg !== "string") {
      return "every entry in `args` must be a string";
    }
    if (arg.includes("\u0000")) {
      return "an argument contains a NUL byte, which is never part of a Git query";
    }
    const metacharacter = SHELL_METACHARACTERS.find((character) => arg.includes(character));
    if (metacharacter !== undefined) {
      return `${JSON.stringify(arg)} contains the shell metacharacter ${JSON.stringify(metacharacter)}; git_ro_query takes arguments as an array with no shell involved, so pass the token itself.`;
    }
    const forbidden = FORBIDDEN_FLAG_PREFIXES.find((prefix) => arg.startsWith(prefix));
    if (forbidden !== undefined) {
      return `the flag ${JSON.stringify(arg)} is not allowed: ${JSON.stringify(forbidden)} can write, spawn a process, read an arbitrary file, inject configuration, or point git at another repository.`;
    }
    const escaped = pathEscape(normalizePathArgument(arg), cwd);
    if (escaped !== undefined) {
      return `${JSON.stringify(arg)} is outside the worktree (${escaped}); git_ro_query only reads this session's worktree.`;
    }
  }
  return undefined;
}

/**
 * The path part of one argument.
 *
 * `git show HEAD:a.txt` and `git diff main..HEAD` name revisions, not paths; the half after the last
 * `:` is what could leave the worktree. A leading `:` (a pathspec magic like `:/regex`) has no
 * revision half and is returned unchanged.
 */
function normalizePathArgument(arg: string): string {
  const separator = arg.lastIndexOf(":");
  return separator > 0 ? arg.slice(separator + 1) : arg;
}

/** Why a path argument resolves outside `cwd` (symlinks included), or `undefined` when it stays in. */
function pathEscape(arg: string, cwd: string): string | undefined {
  if (arg.length === 0) {
    return undefined;
  }
  const absolute = resolve(cwd, arg);
  return relativeInside(cwd, absolute) === undefined ? deepestRealpath(absolute) : undefined;
}

function formatOutput(run: GitRunResult): string {
  const stdout = run.stdout.trimEnd();
  const stderr = run.stderr.trimEnd();
  if (run.exitCode === 0) {
    return stdout;
  }
  const reason = stderr.length > 0 ? stderr : "(git wrote nothing to stderr)";
  return `git exited with code ${run.exitCode}: ${reason}${stdout.length > 0 ? `\n${stdout}` : ""}`;
}

/** The real runner: `execFile`, so no shell ever parses an argument. */
export function defaultGitRunner(timeoutMs: number): GitRunner {
  return async (args, cwd) => {
    return await new Promise((resolveRun) => {
      execFile(
        "git",
        [...args],
        { cwd, timeout: timeoutMs, maxBuffer: 8 * 1024 * 1024 },
        (error, stdout, stderr) => {
          resolveRun({
            stdout: stdout ?? "",
            stderr: error !== null && stderr.length === 0 ? error.message : (stderr ?? ""),
            exitCode: error === null ? 0 : typeof error.code === "number" ? error.code : 1,
          });
        },
      );
    });
  };
}
