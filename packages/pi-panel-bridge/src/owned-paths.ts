// The L1 `owned_paths` boundary check.
//
// Two places enforce a ticket's exclusive modification boundary, and they must agree:
//
// * `panel-worker`'s `local_ipc` gate / Phase A verifier (`crates/panel-worker/src/owned_paths.rs`,
//   which delegates to `panel_protocol::globs_overlap`), and
// * this extension's `tool_call` hook, which blocks an out-of-bounds write *before* it happens.
//
// A gate that blocks a write the verifier then accepts — or lets through one it fails — is worse
// than either rule alone, so this file is a deliberate port of the Rust matcher, case table
// included (`test/owned-paths.test.ts` restates that table). The rules are:
//
// * `*` stays inside one path segment, `**` crosses segments, `?` matches one character.
// * A repository path travels either relative or in the sanitizer's `<REPO_ROOT>/…` spelling
//   (`GLOSSARY.md` §5); anything absolute, `<HOME>`-prefixed, or containing `.`/`..` segments is
//   outside the repository and therefore never owned.
// * An empty `owned_paths` owns nothing: it is not a wildcard.

/** The sanitizer's placeholder for the repository root (`GLOSSARY.md` §5). */
export const REPO_ROOT_PLACEHOLDER = "<REPO_ROOT>";

/** The sanitizer's placeholder for the developer's home directory (`GLOSSARY.md` §5). */
export const HOME_PLACEHOLDER = "<HOME>";

/**
 * `target` as a repository-relative path, or `undefined` when it is outside the repository.
 */
export function normalizeRepoPath(target: string): string | undefined {
  const trimmed = target.trim();
  if (trimmed.startsWith(HOME_PLACEHOLDER)) {
    // A `<HOME>`-normalized path is outside the repository by construction.
    return undefined;
  }
  const relative = trimmed.startsWith(REPO_ROOT_PLACEHOLDER)
    ? trimLeading(trimLeading(trimmed.slice(REPO_ROOT_PLACEHOLDER.length), "/"), "./")
    : trimLeading(trimmed, "./");
  if (
    relative.length === 0 ||
    relative.startsWith("/") ||
    relative.split("/").some((segment) => segment === ".." || segment === ".")
  ) {
    return undefined;
  }
  return relative;
}

/** True when `target` is inside the `ownedPaths` boundary. */
export function pathIsOwned(ownedPaths: readonly string[], target: string): boolean {
  const normalized = normalizeRepoPath(target);
  if (normalized === undefined) {
    return false;
  }
  return ownedPaths
    .filter((pattern) => pattern.trim().length > 0)
    .some((pattern) => globsOverlap(pattern, normalized));
}

/** True when some path could match both patterns. */
export function globsOverlap(patternA: string, patternB: string): boolean {
  const segmentsA = globSegments(patternA);
  const segmentsB = globSegments(patternB);
  if (segmentsA.length === 0 || segmentsB.length === 0) {
    return false;
  }
  const memo = new Map<string, boolean>();
  return segmentsOverlap(segmentsA, segmentsB, 0, 0, memo);
}

/** `trim_start_matches` from the Rust side: strips every leading occurrence of `prefix`. */
function trimLeading(value: string, prefix: string): string {
  let rest = value;
  while (rest.startsWith(prefix)) {
    rest = rest.slice(prefix.length);
  }
  return rest;
}

/** Splits a glob into path segments, dropping the `.`/empty noise a hand-written pattern carries. */
function globSegments(pattern: string): readonly string[] {
  const trimmed = trimLeading(pattern.trim(), "./");
  return trimmed.split("/").filter((segment) => segment.length > 0 && segment !== ".");
}

/** Segment-wise intersection of two globs, memoized over `(aIndex, bIndex)`. */
function segmentsOverlap(
  a: readonly string[],
  b: readonly string[],
  i: number,
  j: number,
  memo: Map<string, boolean>,
): boolean {
  const key = `${i}:${j}`;
  const known = memo.get(key);
  if (known !== undefined) {
    return known;
  }

  let verdict: boolean;
  if (i === a.length && j === b.length) {
    verdict = true;
  } else if (i === a.length) {
    verdict = b.slice(j).every((segment) => segment === "**");
  } else if (j === b.length) {
    verdict = a.slice(i).every((segment) => segment === "**");
  } else if (a[i] === "**" || b[j] === "**") {
    // `**` matches zero segments, or one more segment the other side goes on to produce.
    verdict =
      segmentsOverlap(a, b, i + 1, j, memo) || segmentsOverlap(a, b, i, j + 1, memo);
  } else {
    verdict =
      wildcardIntersect(a[i] as string, b[j] as string) && segmentsOverlap(a, b, i + 1, j + 1, memo);
  }

  memo.set(key, verdict);
  return verdict;
}

/** True when one path segment could match both wildcard segments. */
function wildcardIntersect(a: string, b: string): boolean {
  return walkChars(a, b, 0, 0, new Map<string, boolean>());
}

function walkChars(
  a: string,
  b: string,
  i: number,
  j: number,
  memo: Map<string, boolean>,
): boolean {
  const key = `${i}:${j}`;
  const known = memo.get(key);
  if (known !== undefined) {
    return known;
  }

  let verdict: boolean;
  if (i === a.length && j === b.length) {
    verdict = true;
  } else if (i === a.length) {
    verdict = allStars(b.slice(j));
  } else if (j === b.length) {
    verdict = allStars(a.slice(i));
  } else if (a[i] === "*" || b[j] === "*") {
    verdict = walkChars(a, b, i + 1, j, memo) || walkChars(a, b, i, j + 1, memo);
  } else if (a[i] === "?" || b[j] === "?" || a[i] === b[j]) {
    verdict = walkChars(a, b, i + 1, j + 1, memo);
  } else {
    verdict = false;
  }

  memo.set(key, verdict);
  return verdict;
}

function allStars(segment: string): boolean {
  for (const character of segment) {
    if (character !== "*") {
      return false;
    }
  }
  return true;
}
