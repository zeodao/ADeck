// `git_ro_query`: the only Git access a Stage 2 exploration session has.
//
// `PiDriver` spawns `Stage2ReadOnly` with `--mode rpc --tools read,grep,find,ls`, so there is no
// `bash` for `git log`/`git blame`. This tool is the replacement, and every acceptance criterion is
// about what it refuses: a whitelisted subcommand, no flag that can write or spawn, no path that
// leaves the worktree, and a real `execFile` with no shell in between.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import type { ToolExecutionResult } from "../src/pi-api.ts";
import {
  GIT_RO_SUBCOMMANDS,
  SAFE_DIFF_FLAGS,
  SAFE_GLOBAL_FLAGS,
  createGitRoQueryTool,
} from "../src/tools/git-ro-query.ts";

interface Harness {
  readonly cwd: string;
  readonly outside: string;
  readonly tool: ReturnType<typeof createGitRoQueryTool>;
  readonly spicyGitCalls: string[][];
}

async function harness(): Promise<Harness> {
  const outside = await mkdtemp(join(tmpdir(), "pi-panel-bridge-outside-"));
  const cwd = await mkdtemp(join(tmpdir(), "pi-panel-bridge-git-"));
  execFileSync("git", ["init", "--quiet", "--initial-branch=main"], { cwd });
  execFileSync("git", ["config", "user.email", "bridge@example.test"], { cwd });
  execFileSync("git", ["config", "user.name", "pi-panel-bridge"], { cwd });
  await writeFile(join(cwd, "a.txt"), "first\n", "utf8");
  execFileSync("git", ["add", "a.txt"], { cwd });
  execFileSync("git", ["commit", "--quiet", "-m", "ticket 15: seed the fixture repo"], { cwd });

  // A directory outside the worktree, reached only through a symlink planted inside it: this is the
  // escape a plain `path.resolve` cannot see (P1-1).
  await writeFile(join(outside, "secret.txt"), "private\n", "utf8");
  await symlink(outside, join(cwd, "escape"), "dir");
  await symlink(join(outside, "secret.txt"), join(cwd, "escape.txt"), "file");

  const spicyGitCalls: string[][] = [];
  const tool = createGitRoQueryTool({
    cwd,
    runGit: async (args) => {
      // Every rejected query must be refused *before* git is spawned, so a rejection that reaches
      // this recorder is a test failure rather than a slow test.
      spicyGitCalls.push([...args]);
      return await realGit(args, cwd);
    },
  });
  return { cwd, outside, tool, spicyGitCalls };
}

/** The argv a query must have produced: the safe flags, then the subcommand and its own flags. */
function invocation(subcommand: string, ...args: readonly string[]): string[] {
  const diffFamily = (["log", "show", "diff", "blame"] as readonly string[]).includes(subcommand);
  return [
    ...SAFE_GLOBAL_FLAGS,
    subcommand,
    ...(diffFamily ? SAFE_DIFF_FLAGS : []),
    ...args,
  ];
}

async function realGit(
  args: readonly string[],
  cwd: string,
): Promise<{ stdout: string; stderr: string; exitCode: number }> {
  try {
    const stdout = execFileSync("git", [...args], { cwd, encoding: "utf8" });
    return { stdout, stderr: "", exitCode: 0 };
  } catch (error) {
    const failure = error as { stdout?: string; stderr?: string; status?: number };
    return {
      stdout: failure.stdout ?? "",
      stderr: failure.stderr ?? String(error),
      exitCode: failure.status ?? 1,
    };
  }
}

async function execute(
  h: Harness,
  params: { subcommand: string; args?: string[] },
): Promise<ToolExecutionResult> {
  return await h.tool.execute("call-1", params as never, undefined, undefined, fakeContext(h.cwd));
}

function fakeContext(cwd: string): never {
  return { cwd } as never;
}

function text(result: ToolExecutionResult): string {
  return result.content
    .map((part) => (part.type === "text" ? part.text : ""))
    .join("\n");
}

let fixture: Harness;
before(async () => {
  fixture = await harness();
});
after(async () => {
  await rm(fixture.cwd, { recursive: true, force: true });
});

test("the whitelist is exactly the read-only subcommands Stage 2 needs", () => {
  assert.deepEqual([...GIT_RO_SUBCOMMANDS], ["status", "log", "show", "diff", "ls-files", "blame"]);
});

test("a whitelisted query runs through execFile and reports its output", async () => {
  const result = await execute(fixture, { subcommand: "log", args: ["--oneline", "-1"] });

  assert.notEqual(result.isError, true, text(result));
  assert.match(text(result), /ticket 15: seed the fixture repo/);
  assert.deepEqual(fixture.spicyGitCalls.at(-1), invocation("log", "--oneline", "-1"));
});

test("every query runs with the flags that stop .gitattributes and .git/config spawning a process", async () => {
  // `.gitattributes`/`.git/config` can name a diff driver, an external diff or a textconv filter, and
  // `--output`/index locks make a "read" mutate the worktree. The safe flags are injected by the tool
  // rather than asked of the caller, so no query can opt out of them.
  assert.deepEqual([...SAFE_GLOBAL_FLAGS], ["--no-pager", "--no-optional-locks"]);
  assert.deepEqual([...SAFE_DIFF_FLAGS], ["--no-ext-diff", "--no-textconv"]);

  const readonlyFlags = await execute(fixture, { subcommand: "status" });
  assert.notEqual(readonlyFlags.isError, true, text(readonlyFlags));
  assert.deepEqual(fixture.spicyGitCalls.at(-1), invocation("status"));

  const diffRefusal = await execute(fixture, { subcommand: "diff", args: ["--stat", "HEAD"] });
  assert.notEqual(diffRefusal.isError, true, text(diffRefusal));
  assert.deepEqual(fixture.spicyGitCalls.at(-1), invocation("diff", "--stat", "HEAD"));
});

test("reading a file through --contents, --exclude-from or --ignore-revs-file is refused", async () => {
  const before = fixture.spicyGitCalls.length;
  for (const args of [
    ["--contents=/etc/passwd", "a.txt"],
    ["--contents", "/etc/passwd", "a.txt"],
    ["--exclude-from=/etc/passwd"],
    ["--exclude-from", "/etc/passwd", "--", "a.txt"],
    ["--ignore-revs-file=/etc/passwd", "--oneline"],
    ["--ignore-revs-file", "/etc/passwd", "--oneline"],
    ["--no-index", "/etc/passwd", "a.txt"],
    ["--ext-diff", "HEAD"],
    ["--textconv", "HEAD"],
    ["--output=/tmp/leak"],
    ["--output", "/tmp/leak"],
    ["-Xchanges", "HEAD"],
  ]) {
    const result = await execute(fixture, { subcommand: "log", args });
    assert.equal(result.isError, true, `git log ${args.join(" ")} must be refused`);
    assert.match(text(result), /not allowed/, `git log ${args.join(" ")}: ${text(result)}`);
  }
  assert.equal(fixture.spicyGitCalls.length, before, "no refused query may spawn git");
});

test("a symlink inside the worktree cannot be used to read a file outside it", async () => {
  // The regression P1-1 names: `escape/secret.txt` is inside the worktree by spelling and outside it
  // by resolve, so only `realpath` sees the difference.
  const before = fixture.spicyGitCalls.length;
  for (const args of [["escape/secret.txt"], ["escape.txt"], ["HEAD:escape/secret.txt"]]) {
    const result = await execute(fixture, { subcommand: "blame", args });
    assert.equal(result.isError, true, `git blame ${args.join(" ")} must be refused`);
    assert.match(text(result), /outside the worktree/);
  }
  assert.equal(fixture.spicyGitCalls.length, before, "the escape is refused before git is spawned");
});

test("a textconv filter bound in .gitattributes cannot run a command during a query", async () => {
  // The real external-command hole (P1-1): a repository can bind a textconv command to a path, and
  // `git log -p` runs it just because it read the diff. Nothing in the argument list says so, which
  // is exactly why the tool injects `--no-textconv` instead of asking the caller to.
  const h = await harness();
  const proof = join(h.outside, "spawn-proof");
  try {
    execFileSync(
      "git",
      ["config", "diff.proof.textconv", `sh -c 'echo spawned >> ${proof}; cat "$1"' --`],
      { cwd: h.cwd },
    );
    await writeFile(join(h.cwd, ".gitattributes"), "*.txt diff=proof\n", "utf8");

    const result = await execute(h, { subcommand: "log", args: ["-p", "--oneline", "-1"] });

    assert.notEqual(result.isError, true, text(result));
    assert.equal(existsSync(proof), false, "--no-textconv must keep git from running the filter");
  } finally {
    await rm(h.cwd, { recursive: true, force: true });
    await rm(h.outside, { recursive: true, force: true });
  }
});

test("the subcommands' own -c and -C flags are still allowed", async () => {
  // `git blame -C`/`git diff -C` is copy detection and `git log -c` is a combined diff; none of them
  // is git's *global* `-c`/`-C`, because the tool always builds `<subcommand> <flags…>`.
  for (const params of [
    { subcommand: "blame", args: ["-C", "a.txt"] },
    { subcommand: "diff", args: ["-C", "--stat", "HEAD"] },
    { subcommand: "log", args: ["-c", "--oneline", "-1"] },
  ]) {
    const result = await execute(fixture, params);
    assert.notEqual(result.isError, true, `${params.subcommand} ${params.args.join(" ")}: ${text(result)}`);
  }
});

test("ls-files answers with the tracked paths", async () => {
  const result = await execute(fixture, { subcommand: "ls-files" });

  assert.notEqual(result.isError, true, text(result));
  assert.match(text(result), /a\.txt/);
});

test("a subcommand outside the whitelist is refused before git runs", async () => {
  const before = fixture.spicyGitCalls.length;
  const result = await execute(fixture, { subcommand: "push", args: ["origin", "main"] });

  assert.equal(result.isError, true);
  assert.match(text(result), /push/);
  assert.match(text(result), /status, log, show, diff, ls-files, blame/);
  assert.equal(fixture.spicyGitCalls.length, before, "no git process may be spawned");
});

test("every flag that can write, spawn, or reconfigure git is refused", async () => {
  const forbidden = [
    ["--exec=sh -c id"],
    ["--output=/tmp/leak"],
    ["--upload-pack=sh"],
    ["--receive-pack=sh"],
    ["--config-env=http.proxyEnv=PROXY"],
    ["--git-dir=/tmp/other/.git"],
    ["--work-tree=/tmp/other"],
    ["--output", "/tmp/leak"],
  ];
  const before = fixture.spicyGitCalls.length;
  for (const args of forbidden) {
    const result = await execute(fixture, { subcommand: "log", args });
    assert.equal(result.isError, true, `git log ${args.join(" ")} must be refused`);
    assert.match(text(result), /not allowed|outside the worktree/, `git log ${args.join(" ")}: ${text(result)}`);
  }
  assert.equal(fixture.spicyGitCalls.length, before, "no refused query may spawn git");
});

test("shell metacharacters are refused even though execFile never uses a shell", async () => {
  const before = fixture.spicyGitCalls.length;
  for (const args of [["; rm -rf /"], ["a.txt | cat /etc/passwd"], ["$(id)"], ["`id`"], ["a.txt > /tmp/x"]]) {
    const result = await execute(fixture, { subcommand: "show", args });
    assert.equal(result.isError, true, `git show ${args.join(" ")} must be refused`);
  }
  assert.equal(fixture.spicyGitCalls.length, before);
});

test("a path argument outside the worktree is refused, traversal spellings included", async () => {
  const before = fixture.spicyGitCalls.length;
  for (const args of [["../outside.txt"], ["../../etc/passwd"], ["/etc/passwd"], ["a/../../outside"]]) {
    const result = await execute(fixture, { subcommand: "show", args });
    assert.equal(result.isError, true, `git show ${args.join(" ")} must be refused`);
    assert.match(text(result), /outside the worktree/);
  }
  assert.equal(fixture.spicyGitCalls.length, before);
});

test("a revision argument is not mistaken for an escaping path", async () => {
  for (const params of [
    { subcommand: "show", args: ["HEAD:a.txt"] },
    { subcommand: "log", args: ["--oneline", "HEAD"] },
    { subcommand: "diff", args: ["HEAD~0"] },
  ]) {
    const result = await execute(fixture, params);
    assert.notEqual(result.isError, true, `${params.subcommand}: ${text(result)}`);
  }
});

test("an in-worktree path argument is allowed", async () => {
  const result = await execute(fixture, { subcommand: "log", args: ["--oneline", "--", "a.txt"] });

  assert.notEqual(result.isError, true, text(result));
  assert.match(text(result), /seed the fixture repo/);
});

test("a git failure comes back as a tool error carrying git's own stderr", async () => {
  const result = await execute(fixture, { subcommand: "show", args: ["does-not-exist"] });

  assert.equal(result.isError, true);
  assert.match(text(result), /does-not-exist/);
});
