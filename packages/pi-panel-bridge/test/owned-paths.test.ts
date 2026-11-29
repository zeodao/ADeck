// The L1 boundary check is only useful if it agrees with the one Phase A enforces afterwards.
//
// `crates/panel-worker/src/owned_paths.rs` answers exactly this question for the Rust side by
// delegating to `panel_protocol::globs_overlap`. These cases are that module's own table, restated
// here: a bridge that blocks a write the verifier would accept (or lets through one it will fail)
// is worse than either rule alone.

import assert from "node:assert/strict";
import { test } from "node:test";

import { globsOverlap, normalizeRepoPath, pathIsOwned } from "../src/owned-paths.ts";

interface Case {
  readonly target: string;
  readonly ownedPaths: readonly string[];
  readonly expected: boolean;
  readonly why: string;
}

const BOUNDARY_CASES: readonly Case[] = [
  {
    target: "crates/panel-worker/src/lib.rs",
    ownedPaths: ["crates/panel-worker/**"],
    expected: true,
    why: "a file under a `dir/**` glob is owned",
  },
  {
    target: "crates/panel-worker/src/lib.rs",
    ownedPaths: ["crates/panel-hub/**"],
    expected: false,
    why: "another module's glob does not own this file",
  },
  {
    target: "./crates/panel-worker/src/lib.rs",
    ownedPaths: ["crates/panel-worker/**"],
    expected: true,
    why: "a `./`-prefixed path is the same repository-relative path",
  },
  { target: "src/auth/mod.rs", ownedPaths: ["**"], expected: true, why: "`**` owns everything" },
  { target: "src/auth/mod.rs", ownedPaths: ["src/auth/*"], expected: true, why: "`*` spans one segment" },
  {
    target: "src/auth/deep/mod.rs",
    ownedPaths: ["src/auth/*"],
    expected: false,
    why: "`*` stays inside one segment, so a deeper file is not owned",
  },
  {
    target: "src/auth/deep/mod.rs",
    ownedPaths: ["src/auth/**"],
    expected: true,
    why: "`**` crosses segments",
  },
  {
    target: "src/authx/mod.rs",
    ownedPaths: ["src/auth/*"],
    expected: false,
    why: "matching is per segment, never a string prefix",
  },
  { target: "../etc/passwd", ownedPaths: ["**"], expected: false, why: "`..` leaves the worktree" },
  { target: "/etc/passwd", ownedPaths: ["**"], expected: false, why: "an absolute path is never owned" },
  { target: "", ownedPaths: ["**"], expected: false, why: "an empty target owns nothing" },
  {
    target: "src/lib.rs",
    ownedPaths: [],
    expected: false,
    why: "an empty boundary owns nothing; it is not a wildcard",
  },
  {
    target: "<REPO_ROOT>/crates/panel-worker/src/lib.rs",
    ownedPaths: ["crates/panel-worker/**"],
    expected: true,
    why: "the sanitizer's `<REPO_ROOT>` spelling of an in-bounds path stays in bounds",
  },
  {
    target: "<REPO_ROOT>/crates/panel-hub/src/lib.rs",
    ownedPaths: ["crates/panel-worker/**"],
    expected: false,
    why: "the `<REPO_ROOT>` spelling does not change which module owns the file",
  },
  {
    target: "<REPO_ROOT>",
    ownedPaths: ["**"],
    expected: false,
    why: "the repository root itself is not a file inside the boundary",
  },
  {
    target: "<HOME>/.cargo/config.toml",
    ownedPaths: ["**"],
    expected: false,
    why: "a `<HOME>`-normalized path is outside the repository by construction",
  },
];

test("pathIsOwned agrees with the Phase A boundary on every shared case", () => {
  for (const boundaryCase of BOUNDARY_CASES) {
    assert.equal(
      pathIsOwned(boundaryCase.ownedPaths, boundaryCase.target),
      boundaryCase.expected,
      `pathIsOwned(${JSON.stringify(boundaryCase.ownedPaths)}, ${JSON.stringify(boundaryCase.target)}): ${boundaryCase.why}`,
    );
  }
});

test("pathIsOwned treats a blank or dotted pattern as noise, not as a rule", () => {
  assert.equal(pathIsOwned(["  "], "src/lib.rs"), false, "a blank pattern owns nothing");
  assert.equal(pathIsOwned(["./src/**"], "src/lib.rs"), true, "a `./`-prefixed pattern still matches");
  assert.equal(pathIsOwned(["src/./auth/**"], "src/auth/mod.rs"), true, "`.` segments are dropped");
});

test("normalizeRepoPath strips the sanitizer placeholders and rejects every escape", () => {
  assert.equal(normalizeRepoPath("<REPO_ROOT>/src/lib.rs"), "src/lib.rs");
  assert.equal(normalizeRepoPath("./src/lib.rs"), "src/lib.rs");
  assert.equal(normalizeRepoPath("src//lib.rs"), "src//lib.rs", "interior slashes are left to the matcher");
  assert.equal(normalizeRepoPath("<HOME>/x"), undefined);
  assert.equal(normalizeRepoPath("/abs/x"), undefined);
  assert.equal(normalizeRepoPath("src/../x"), undefined);
  assert.equal(normalizeRepoPath("src/./x"), undefined);
  assert.equal(normalizeRepoPath("   "), undefined);
});

test("globsOverlap is the assignment-intersection the DAG validator uses", () => {
  // Two concurrent tickets may not both claim an overlapping file, and a concrete path overlaps a
  // pattern exactly when the boundary owns it.
  assert.equal(globsOverlap("src/auth/**", "src/auth/mod.rs"), true);
  assert.equal(globsOverlap("src/auth/*", "src/auth/deep/**"), true, "`**` may consume zero segments");
  assert.equal(globsOverlap("src/auth/*", "src/billing/**"), false);
  assert.equal(globsOverlap("src/**", "**/mod.rs"), true);
  assert.equal(globsOverlap("crates/panel-hub/**", "crates/panel-worker/**"), false);
  assert.equal(globsOverlap("", "**"), false);
});
