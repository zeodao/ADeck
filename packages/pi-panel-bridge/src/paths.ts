// Path spelling and symlink resolution, mirroring `pi@1.7.0`.
//
// Both sandboxes in this package (`git_ro_query` and the `tool_call` hook) have to answer the same
// question — *where does this path really point?* — and both are useless if they answer it
// differently from the host that will perform the write. So the rules here are ports of the host's
// own, not inventions:
//
// * `dist/utils/paths.js::normalizePath` — a leading `@` (the CLI `@file` spelling) is stripped,
//   `~` and `~/…` expand to the home directory, and a `file://` URL becomes a filesystem path.
// * `dist/core/tools/path-utils.js::resolveToCwd` — that normalization, then a plain `resolve`
//   against the session's `cwd`. `pi`'s `write`/`edit` tools resolve their `path` argument exactly
//   this way, so a boundary check that skipped it would judge a different path than the one written.
// * `dist/utils/paths.js::canonicalizePath` — `realpathSync`, following symlinks. The host falls back
//   to the raw path when resolution fails; here that is not good enough, because a missing file is
//   not evidence of where it will be written. `deepestRealpath` resolves the deepest *existing*
//   ancestor instead and re-appends the missing tail, so a symlinked directory is still caught
//   before the file exists.
//
// POSIX rules only: `panel-worker` is a Linux/WSL daemon and its worktrees are POSIX paths. The
// host's Windows drive-letter normalization is deliberately not mirrored.

import { realpathSync } from "node:fs";
import { basename, dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

/** How one path argument is spelled, and where it is resolved against. */
export interface PathInputOptions {
  /** The home directory `~` expands to. */
  readonly homeDir: string;
  /** Strip a leading `@` (`pi`'s CLI `@file` spelling); on by default. */
  readonly stripAtPrefix?: boolean;
}

/** The Unicode space variants `pi` folds to a plain space before resolving. */
const UNICODE_SPACES = /[\u00a0\u2000-\u200a\u202f\u205f\u3000]/g;

/** `input` in the spelling `pi`'s tools resolve, ported from `normalizePath`. */
export function normalizePathInput(input: string, options: PathInputOptions): string {
  let normalized = input.trim().replace(UNICODE_SPACES, " ");
  if ((options.stripAtPrefix ?? true) && normalized.startsWith("@")) {
    normalized = normalized.slice(1);
  }
  if (normalized === "~") {
    return options.homeDir;
  }
  if (normalized.startsWith("~/")) {
    return join(options.homeDir, normalized.slice(2));
  }
  if (/^file:\/\//i.test(normalized)) {
    try {
      return fileURLToPath(normalized);
    } catch {
      // A malformed URL is not a path this extension can reason about; the containment check below
      // resolves it literally and therefore refuses anything it cannot place inside the worktree.
      return normalized;
    }
  }
  return normalized;
}

/** `input` as an absolute path, resolved the way the host's tools resolve theirs. */
export function resolvePathInput(input: string, baseDir: string, options: PathInputOptions): string {
  const normalized = normalizePathInput(input, options);
  return isAbsolute(normalized) ? resolve(normalized) : resolve(baseDir, normalized);
}

/**
 * `target` with every symlink on its existing prefix resolved.
 *
 * `realpathSync` alone refuses a path that does not exist yet, which is exactly the case a *write*
 * has to judge. So the walk climbs to the deepest ancestor that does exist, canonicalizes that, and
 * re-appends the segments that do not: `worktree/escape/new-file.ts` resolves through the `escape`
 * symlink to wherever it really points.
 */
export function deepestRealpath(target: string): string {
  const absolute = resolve(target);
  const missing: string[] = [];
  let current = absolute;
  for (;;) {
    try {
      const real = realpathSync(current);
      return missing.length === 0 ? real : join(real, ...missing.slice().reverse());
    } catch {
      const parent = dirname(current);
      if (parent === current) {
        // The filesystem root itself is unreadable: nothing more can be resolved.
        return absolute;
      }
      missing.push(basename(current));
      current = parent;
    }
  }
}

/**
 * `target` relative to `root`, with symlinks on both sides resolved, or `undefined` when it leaves
 * `root`. An empty string means `target` *is* `root`, so each caller can decide what that means.
 */
export function relativeInside(root: string, target: string): string | undefined {
  const fromRoot = relative(deepestRealpath(root), deepestRealpath(target));
  if (isAbsolute(fromRoot) || fromRoot === ".." || fromRoot.startsWith(`..${sep}`)) {
    return undefined;
  }
  return fromRoot;
}
