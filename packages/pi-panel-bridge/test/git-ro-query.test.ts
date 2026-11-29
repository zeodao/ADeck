// `git_ro_query`: the only Git access a Stage 2 exploration session has.
//
// `PiDriver` spawns `Stage2ReadOnly` with `--mode rpc --tools read,grep,find,ls`, so there is no
// `bash` for `git log`/`git blame`. This tool is the replacement, and every acceptance criterion is
// about what it refuses: a whitelisted subcommand, no flag that can write or spawn, no path that
// leaves the worktree, and a real `execFile` with no shell in between.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import type { ToolExecutionResult } from "../src/pi-api.ts";
import { GIT_RO_SUBCOMMANDS, createGitRoQueryTool } from "../src/tools/git-ro-query.ts";

interface Harness {
  readonly cwd: string;
  readonly tool: ReturnType<typeof createGitRoQueryTool>;
  readonly spicyGitCalls: string[][];
}

async function harness(): Promise<Harness> {
  const cwd = await mkdtemp(join(tmpdir(), "pi-panel-bridge-git-"));
  execFileSync("git", ["init", "--quiet", "--initial-branch=main"], { cwd });
  execFileSync("git", ["config", "user.email", "bridge@example.test"], { cwd });
  execFileSync("git", ["config", "user.name", "pi-panel-bridge"], { cwd });
  await writeFile(join(cwd, "a.txt"), "first\n", "utf8");
  execFileSync("git", ["add", "a.txt"], { cwd });
  execFileSync("git", ["commit", "--quiet", "-m", "ticket 15: seed the fixture repo"], { cwd });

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
  return { cwd, tool, spicyGitCalls };
}

async function realGit(
  args: readonly string[],
  cwd: string,
): Promise<{ stdout: string; stderr: string; exitCode: number }> {
  try {
    const stdout = execFileSync("git", ["--no-pager", ...args], { cwd, encoding: "utf8" });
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
  assert.deepEqual(fixture.spicyGitCalls.at(-1), ["--no-pager", "log", "--oneline", "-1"]);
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
    ["-c", "core.pager=sh"],
    ["--upload-pack=sh"],
    ["--receive-pack=sh"],
    ["--config-env=http.proxyEnv=PROXY"],
    ["--git-dir=/tmp/other/.git"],
    ["--work-tree=/tmp/other"],
    ["-C", "/tmp/other"],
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
