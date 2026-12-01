// The `tool_call` hook: `owned_paths` blocking and the Tier 2 gate consultation.
//
// The ticket asks for two different guarantees and both are tested at the hook itself, which is the
// seam `pi` calls before a tool runs (`docs/specs/m6-agent-plugins.md` §Testing): an out-of-bounds
// `write`/`edit` is blocked *locally*, with no network round trip and no file I/O, while a
// high-risk `bash` command is only decided by `POST /ipc/v1/tier2/gate-check`.

import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import { loadBridgeConfig } from "../src/config.ts";
import { PanelIpcClient } from "../src/ipc-client.ts";
import type { ToolCallEvent } from "../src/pi-api.ts";
import {
  HIGH_RISK_COMMAND_PATTERNS,
  SHELL_TOOL_NAMES,
  TIER2_GATE_CHECK_ENDPOINT,
  TIER2_GATE_CHECK_TIMEOUT_MS,
  createToolCallGuard,
  isHighRiskBashCommand,
  isShellToolName,
  normalizeCommand,
} from "../src/tool-call-guard.ts";
import { FakeIpcServer } from "./support/ipc-server.ts";

const OWNED_PATHS = ["crates/panel-protocol/**"];

let worktree: string;
let homeDir: string;
before(async () => {
  worktree = await mkdtemp(join(tmpdir(), "pi-panel-bridge-hook-"));
  homeDir = await mkdtemp(join(tmpdir(), "pi-panel-bridge-hook-home-"));
  // The directories a real worktree has, so `realpath` has something to resolve.
  await mkdir(join(worktree, "crates/panel-protocol/src"), { recursive: true });
  await mkdir(join(worktree, "crates/panel-hub/src"), { recursive: true });
  // An alias from an *owned* path to an unowned sibling, and one that leaves the worktree entirely.
  await symlink(join(worktree, "crates/panel-hub"), join(worktree, "crates/panel-protocol/alias"));
  await symlink(homeDir, join(worktree, "crates/panel-protocol/escape"));
});
after(async () => {
  await rm(worktree, { recursive: true, force: true });
  await rm(homeDir, { recursive: true, force: true });
});

function stage3Env(overrides: NodeJS.ProcessEnv = {}): NodeJS.ProcessEnv {
  return {
    HOME: homeDir,
    PANEL_SESSION_ID: "sess-stage3-1",
    PANEL_PROFILE: "stage3_ticket",
    PANEL_IPC_URL: "http://127.0.0.1:1",
    PANEL_IPC_TOKEN: "tok-abc",
    PANEL_OWNED_PATHS: JSON.stringify(OWNED_PATHS),
    PANEL_TICKET_ID: "15",
    PANEL_BRIEF_ID: "brief-42",
    ...overrides,
  };
}

function editEvent(path: string): ToolCallEvent {
  return {
    type: "tool_call",
    toolCallId: "call-1",
    toolName: "edit",
    input: { path, edits: [{ oldText: "a", newText: "b" }] },
  } as ToolCallEvent;
}

function writeEvent(path: string): ToolCallEvent {
  return { type: "tool_call", toolCallId: "call-2", toolName: "write", input: { path, content: "x" } } as ToolCallEvent;
}

function bashEvent(command: string, toolName = "bash"): ToolCallEvent {
  return { type: "tool_call", toolCallId: "call-3", toolName, input: { command } } as ToolCallEvent;
}

/** A guard wired to `server`, with the gate deadline a test needs (the default is 640 s). */
function guardAgainst(
  server: FakeIpcServer,
  options: { readonly gateTimeoutMs?: number; readonly env?: NodeJS.ProcessEnv } = {},
) {
  const config = loadBridgeConfig(options.env ?? stage3Env({ PANEL_IPC_URL: server.baseUrl }), {
    cwd: worktree,
    homeDir,
  });
  return createToolCallGuard({
    config,
    client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    ...(options.gateTimeoutMs === undefined ? {} : { gateTimeoutMs: options.gateTimeoutMs }),
  });
}

test("an edit outside owned_paths is blocked before any file I/O", async () => {
  const server = await FakeIpcServer.start(() => ({ status: 200, body: {} }));
  try {
    const config = loadBridgeConfig(stage3Env({ PANEL_IPC_URL: server.baseUrl }), { cwd: worktree });
    const guard = createToolCallGuard({
      config,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });

    const result = await guard(editEvent("crates/panel-hub/src/lib.rs"));

    assert.equal(result?.block, true);
    assert.match(result?.reason ?? "", /crates\/panel-hub\/src\/lib\.rs/);
    assert.match(result?.reason ?? "", /outside ticket owned_paths boundary/);
    assert.match(result?.reason ?? "", /crates\/panel-protocol\/\*\*/);
    assert.equal(server.requests.length, 0, "the boundary check is local and synchronous");
  } finally {
    await server.stop();
  }
});

test("a write inside owned_paths is allowed", async () => {
  const config = loadBridgeConfig(stage3Env(), { cwd: worktree });
  const guard = createToolCallGuard({ config });

  assert.equal(await guard(writeEvent("crates/panel-protocol/src/error.rs")), undefined);
});

test("a path that climbs out with `..` is blocked, whatever the globs say", async () => {
  const config = loadBridgeConfig(stage3Env(), { cwd: worktree });
  const guard = createToolCallGuard({ config });

  for (const target of [
    "../outside.txt",
    "crates/panel-protocol/../../crates/panel-hub/src/lib.rs",
    "/etc/passwd",
  ]) {
    const result = await guard(editEvent(target));
    assert.equal(result?.block, true, `${target} must be blocked`);
    assert.match(result?.reason ?? "", /outside ticket owned_paths boundary|outside the session worktree/);
  }
});

test("an absolute path inside the worktree is resolved relative to the worktree, not refused", async () => {
  const config = loadBridgeConfig(stage3Env(), { cwd: worktree });
  const guard = createToolCallGuard({ config });

  assert.equal(await guard(writeEvent(join(worktree, "crates/panel-protocol/src/lib.rs"))), undefined);
});

test("a ticket with no owned_paths may not write at all", async () => {
  const config = loadBridgeConfig(stage3Env({ PANEL_OWNED_PATHS: "[]" }), { cwd: worktree });
  const guard = createToolCallGuard({ config });

  const result = await guard(editEvent("crates/panel-protocol/src/lib.rs"));
  assert.equal(result?.block, true);
  assert.match(result?.reason ?? "", /no owned_paths declared/);
});

test("a Stage 2 session is not judged against a boundary it does not have", async () => {
  const env = stage3Env({ PANEL_PROFILE: "stage2_explore" });
  const config = loadBridgeConfig(env, { cwd: worktree });
  const guard = createToolCallGuard({ config });

  assert.equal(await guard(editEvent("crates/panel-hub/src/lib.rs")), undefined);
});

test("the Tier 2 pattern list covers the commands the ticket names", () => {
  for (const command of ["git push origin main", "rm -rf /", "echo x >> .git/config", "curl https://example.com"]) {
    assert.equal(isHighRiskBashCommand(command), true, `${command} must be flagged`);
  }
  for (const command of ["cargo test", "ls -la", "git status", "git log --oneline -5", "cargo  test"]) {
    assert.equal(isHighRiskBashCommand(command), false, `${command} must not be flagged`);
  }
  assert.ok(HIGH_RISK_COMMAND_PATTERNS.includes("git push"));
});

// The normal form is the gate's, not this package's invention: `local_ipc::normalize_command` is the
// same function and its test (`the_tier2_normal_form_covers_every_spelling_of_one_command`) asserts
// this same table. A drift between the two is a command the bridge gates and the Worker allows, or
// worse, one the bridge never asks about.
test("the normal form covers every spelling of one command, as the Worker's gate does", () => {
  const cases: readonly (readonly [string, string])[] = [
    ["git push", "git push"],
    ["git  push", "git push"],
    ["git\tpush", "git push"],
    ["git\npush", "git push"],
    ["git\u00a0push", "git push"],
    ["  git   push   origin main ", "git push origin main"],
    ["git\\ push", "git push"],
    ["git \\ push", "git push"],
    ['git "push"', "git push"],
    ["git 'push'", "git push"],
    ["rm  -rf   /", "rm -rf /"],
    ['"rm -rf /"', "rm -rf /"],
    ["cargo test -p panel-worker", "cargo test -p panel-worker"],
    // git's global flags sit *between* `git` and the subcommand, where a substring match cannot see
    // the subcommand at all: folding them leaves the operation the gate has to grade.
    ["git -C . push", "git push"],
    ["git -C /tmp/elsewhere push origin main", "git push origin main"],
    ["git --no-pager reset --hard", "git reset --hard"],
    ["git --git-dir=/tmp/other checkout main", "git checkout main"],
    ["git -c core.pager=sh push", "git push"],
    ["git --no-optional-locks -P remote -v", "git remote -v"],
    // `rm` splits, reorders and upper-cases its flags; one destructive command, one normal form.
    ["rm -fr /", "rm -rf /"],
    ["rm -r -f /", "rm -rf /"],
    ["rm -Rf /", "rm -rf /"],
    ["rm --recursive --force /", "rm -rf /"],
    ["rm -v -R -f ~", "rm -rf ~"],
    // A subcommand's own `-C`/`-c` is not a git global flag and is left alone.
    ["git log -C --oneline", "git log -C --oneline"],
  ];
  for (const [typed, normalized] of cases) {
    assert.equal(normalizeCommand(typed), normalized, JSON.stringify(typed));
  }
});

/** Every spelling an agent can type for the same high-risk command. */
const BYPASS_SPELLINGS = ["git  push", "git\tpush", "git \\ push", 'git "push" origin main'];

/** The re-spellings the hardening adds: git global flags, `rm` flag games, and shell wrappers. */
const HARDENED_SPELLINGS = [
  "git -C . push",
  "git --no-pager reset --hard",
  "git --git-dir=/tmp/other checkout main",
  "git -c core.pager=sh push origin main",
  "git config user.email someone@example.test",
  "rm -Rf /",
  "rm -fr /",
  "rm -r -f /",
  "rm --recursive --force /",
  "sh -c 'git push origin main'",
  'bash -c "rm -rf /"',
  "python3 -c 'import os; os.system(\"git push\")'",
  "python3 -c 'import os; os.system(\"rm -fr /\")'",
  'node -e \'require("child_process").execSync("git push")\'',
  'node -e \'require("child_process").execSync("git -C . push")\'',
  "eval 'git push'",
];

test("a whitespace or quoting variant of a Tier 2 command is still gated", () => {
  for (const spelling of [...BYPASS_SPELLINGS, ...HARDENED_SPELLINGS]) {
    assert.equal(isHighRiskBashCommand(spelling), true, `${JSON.stringify(spelling)} must be flagged`);
  }
  assert.equal(isHighRiskBashCommand("rm  -rf /"), true, "the forbidden list is normalised too");
});

test("git's global flags and a subcommand's own flags are told apart", () => {
  assert.ok((HIGH_RISK_COMMAND_PATTERNS as readonly string[]).includes("git config"));
  for (const command of ["git -C . push", "git --no-pager reset --hard", "git config --get user.email"]) {
    assert.equal(isHighRiskBashCommand(command), true, `${command} must be flagged`);
  }
  for (const command of [
    "git log -C --oneline",
    "git blame -C README.md",
    "git log -c --oneline",
    "git status --short",
    "cargo test -p panel-worker",
  ]) {
    assert.equal(isHighRiskBashCommand(command), false, `${command} must not be flagged`);
  }
});

test("a re-spelled Tier 2 command asks the gate, which opens the card", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "tier2_gate_resolved",
      data: {
        decision: "await_human_approval",
        reason: 'the command matches the Tier 2 pattern "git push" and needs Commander approval',
      },
    },
  }));
  try {
    const config = loadBridgeConfig(stage3Env({ PANEL_IPC_URL: server.baseUrl }), { cwd: worktree });
    const guard = createToolCallGuard({
      config,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });

    for (const spelling of BYPASS_SPELLINGS) {
      const result = await guard(bashEvent(spelling));
      assert.equal(result?.block, true, `${JSON.stringify(spelling)} must be refused for the turn`);
      assert.match(result?.reason ?? "", /needs Commander approval/);
    }

    // The gate is what opens the card, so it must be asked about every spelling — with the command
    // as typed, because that is what the card and the resulting approval have to name.
    const recorded = server.requestsTo(TIER2_GATE_CHECK_ENDPOINT);
    assert.deepEqual(
      recorded.map((request) => (request.body as { data: { target: string } }).data.target),
      [...BYPASS_SPELLINGS],
    );
  } finally {
    await server.stop();
  }
});

test("a benign bash command never reaches the gate", async () => {
  const server = await FakeIpcServer.start(() => ({ status: 200, body: {} }));
  try {
    const config = loadBridgeConfig(stage3Env({ PANEL_IPC_URL: server.baseUrl }), { cwd: worktree });
    const guard = createToolCallGuard({
      config,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });

    for (const command of ["cargo test -p panel-protocol", "cargo  test", "git  status", "git log	--oneline"]) {
      assert.equal(await guard(bashEvent(command)), undefined, `${JSON.stringify(command)} must run`);
    }
    assert.equal(server.requests.length, 0);
  } finally {
    await server.stop();
  }
});

test("a high-risk command is allowed only when the gate allows it", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "tier2_gate_resolved",
      data: { decision: "allow", reason: 'the command matches no Tier 2 pattern' },
    },
  }));
  try {
    const config = loadBridgeConfig(stage3Env({ PANEL_IPC_URL: server.baseUrl }), { cwd: worktree, homeDir });
    const guard = createToolCallGuard({
      config,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });

    const allowed = await guard(bashEvent("git push origin main"));
    assert.notEqual(allowed?.block, true, `the gate allowed the call: ${allowed?.reason ?? ""}`);
    const recorded = server.requestsTo(TIER2_GATE_CHECK_ENDPOINT);
    assert.equal(recorded.length, 1);
    assert.equal(recorded[0]?.token, "tok-abc");
    assert.deepEqual(recorded[0]?.body, {
      type: "tier2_gate_check",
      data: {
        session_id: "sess-stage3-1",
        brief_id: "brief-42",
        ticket_id: "15",
        tool_name: "bash",
        target: "git push origin main",
        owned_paths: OWNED_PATHS,
      },
    });
  } finally {
    await server.stop();
  }
});

test("the gate check may be held open for longer than the Worker's 600 s decision wait", () => {
  // ADR-0013: the Worker suspends the response for up to 600 s while the Commander decides, so a
  // client deadline at or below that would abort approvals the Worker is still honouring.
  assert.ok(
    TIER2_GATE_CHECK_TIMEOUT_MS >= 630_000,
    `the gate-check deadline is ${TIER2_GATE_CHECK_TIMEOUT_MS}ms; it must exceed the Worker's 600 s wait`,
  );
});

test("an approval that arrives after the card is opened lets the live call proceed in place", async () => {
  // The in-place half of ADR-0013: the `tool_call` is held open, and `allow` must let it run now —
  // no refusal, no session restart, no second turn.
  const server = await FakeIpcServer.start(async () => {
    await new Promise((resolve) => setTimeout(resolve, 150));
    return {
      status: 200,
      body: {
        type: "tier2_gate_resolved",
        data: { decision: "allow", reason: "the Commander approved `git push` once for ticket 15" },
      },
    };
  });
  try {
    const result = await guardAgainst(server)(bashEvent("git push origin ticket-15"));

    assert.notEqual(result?.block, true, `the approved command must run: ${result?.reason ?? ""}`);
    assert.equal(server.requestsTo(TIER2_GATE_CHECK_ENDPOINT).length, 1, "the command was gated, then allowed");
  } finally {
    await server.stop();
  }
});

test("a denied approval blocks the command with the gate's reason", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "tier2_gate_resolved", data: { decision: "deny", reason: "timed_out: no Commander answer" } },
  }));
  try {
    const result = await guardAgainst(server)(bashEvent("git push origin ticket-15"));

    assert.equal(result?.block, true);
    assert.match(result?.reason ?? "", /timed_out/);
  } finally {
    await server.stop();
  }
});

test("a gate that never answers before the deadline fails closed", async () => {
  const server = await FakeIpcServer.start(async () => {
    await new Promise((resolve) => setTimeout(resolve, 2000));
    return { status: 200, body: { type: "tier2_gate_resolved", data: { decision: "allow", reason: "late" } } };
  });
  try {
    const result = await guardAgainst(server, { gateTimeoutMs: 120 })(bashEvent("git push origin ticket-15"));

    assert.equal(result?.block, true, "a gate that cannot answer must never fail open");
    assert.match(result?.reason ?? "", /did not answer|exceeded/);
  } finally {
    await server.stop();
  }
});

test("powershell is a shell tool, so its gated commands are asked about too", async () => {
  assert.ok((SHELL_TOOL_NAMES as readonly string[]).includes("powershell"), "pi@1.7.0 ships a powershell tool");
  assert.equal(isShellToolName("powershell"), true);

  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "tier2_gate_resolved", data: { decision: "allow", reason: "approved once" } },
  }));
  try {
    await guardAgainst(server)(bashEvent("git push origin main", "powershell"));

    const [recorded] = server.requestsTo(TIER2_GATE_CHECK_ENDPOINT);
    assert.equal((recorded?.body as { data?: { tool_name?: string } }).data?.tool_name, "powershell");
  } finally {
    await server.stop();
  }
});

test("a write path spelled the way pi@1.7.0 spells it is judged the same way", async () => {
  // `pi`'s write/edit tools resolve their `path` through `normalizePath` (strip a leading `@`, expand
  // `~`, convert a `file://` URL) before touching the filesystem, so the boundary must too.
  const config = loadBridgeConfig(stage3Env(), { cwd: worktree, homeDir });
  const guard = createToolCallGuard({ config });

  assert.equal(await guard(writeEvent("@crates/panel-protocol/src/lib.rs")), undefined);
  assert.equal(await guard(writeEvent(`file://${join(worktree, "crates/panel-protocol/src/lib.rs")}`)), undefined);

  const atTraversal = await guard(writeEvent("@../outside.txt"));
  assert.equal(atTraversal?.block, true, "`@` must not hide a traversal");

  const fileUrl = await guard(writeEvent("file:///etc/passwd"));
  assert.equal(fileUrl?.block, true, "a file:// URL outside the worktree is not a write target");

  const home = await guard(writeEvent("~/crates/panel-protocol/src/lib.rs"));
  assert.equal(home?.block, true, "`~` expands outside the worktree, so it is refused rather than resolved literally");
});

test("a symlink cannot widen owned_paths, and the refusal never reaches the gate", async () => {
  const config = loadBridgeConfig(stage3Env(), { cwd: worktree, homeDir });
  const guard = createToolCallGuard({ config });

  // `crates/panel-protocol/alias` is inside the boundary by spelling and `crates/panel-hub` by
  // resolve; `escape` leaves the worktree altogether. Both are hard-denied, immediately: ADR-0013
  // keeps `owned_paths` a local decision that is never held open for a human.
  const alias = await guard(editEvent("crates/panel-protocol/alias/src/lib.rs"));
  assert.equal(alias?.block, true);
  assert.match(alias?.reason ?? "", /outside ticket owned_paths boundary/);

  const escape = await guard(editEvent("crates/panel-protocol/escape/stolen.txt"));
  assert.equal(escape?.block, true);
  assert.match(escape?.reason ?? "", /outside the session worktree/);
});

test("a forbidden command is blocked with the gate's reason", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "tier2_gate_resolved",
      data: {
        decision: "block",
        reason: 'the command matches the forbidden Tier 2 pattern "rm -rf /"; it is never allowed',
      },
    },
  }));
  try {
    const config = loadBridgeConfig(stage3Env({ PANEL_IPC_URL: server.baseUrl }), { cwd: worktree });
    const guard = createToolCallGuard({
      config,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });

    const result = await guard(bashEvent("rm -rf / --no-preserve-root"));
    assert.equal(result?.block, true);
    assert.match(result?.reason ?? "", /forbids/);
    assert.match(result?.reason ?? "", /never allowed/);
  } finally {
    await server.stop();
  }
});

test("a command needing approval is blocked and the turn is not held open", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "tier2_gate_resolved",
      data: {
        decision: "await_human_approval",
        reason: 'the command matches the Tier 2 pattern "git push" and needs Commander approval',
      },
    },
  }));
  try {
    const config = loadBridgeConfig(stage3Env({ PANEL_IPC_URL: server.baseUrl }), { cwd: worktree });
    const guard = createToolCallGuard({
      config,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });

    const result = await guard(bashEvent("git push origin ticket-15"));
    assert.equal(result?.block, true);
    assert.match(result?.reason ?? "", /needs Commander approval/);
    assert.match(result?.reason ?? "", /queued in panel-web/);
    // The refusal must not promise a waiter this side never registered (ADR-0006): the answer
    // resumes the ticket in a Hub-dispatched session, not inside this turn.
    assert.doesNotMatch(result?.reason ?? "", /wait for the decision/);
    assert.match(result?.reason ?? "", /refused for this turn/);
  } finally {
    await server.stop();
  }
});

test("a gate that cannot be consulted fails closed", async () => {
  const config = loadBridgeConfig(
    stage3Env({ PANEL_IPC_URL: "http://127.0.0.1:1" }),
    { cwd: worktree, homeDir },
  );
  const unreachable = createToolCallGuard({
    config,
    client: new PanelIpcClient({ baseUrl: "http://127.0.0.1:1", token: "tok-abc" }),
    // A short deadline: this test is about the *verdict* on an unreachable gate, not about how long
    // a real 660 s hold-open takes.
    gateTimeoutMs: 250,
  });
  const noClient = createToolCallGuard({ config });

  const unreachableResult = await unreachable(bashEvent("git push"));
  assert.equal(unreachableResult?.block, true);
  assert.match(unreachableResult?.reason ?? "", /Refusing rather than running it unchecked/);

  const noClientResult = await noClient(bashEvent("git push"));
  assert.equal(noClientResult?.block, true);
  assert.match(noClientResult?.reason ?? "", /no IPC endpoint/);
});

test("a profile without PANEL_SESSION_ID fails closed instead of running a Tier 2 command", async () => {
  // `index.ts` registers this hook only for a session that declares a profile, so a declared
  // `stage3_ticket` profile with no session id is a contradiction, not a developer's terminal.
  const env = stage3Env({ PANEL_SESSION_ID: "", PANEL_IPC_URL: "http://127.0.0.1:1" });
  const config = loadBridgeConfig(env, { cwd: worktree, homeDir });
  assert.equal(config.sessionId, undefined);
  const guard = createToolCallGuard({ config });

  const result = await guard(bashEvent("git push origin main"));
  assert.equal(result?.block, true);
  assert.match(result?.reason ?? "", /no PANEL_SESSION_ID/);
});

test("an unmanaged developer terminal carries no profile, so no hook is registered for it", () => {
  // The registration rule itself, rather than a guard call: the guard is never installed without a
  // profile (`src/index.ts::registerToolCallGuard`), which is what keeps a manual `pi` unconstrained.
  const config = loadBridgeConfig({ HOME: homeDir }, { cwd: worktree, homeDir });
  assert.equal(config.profile, undefined);
});
