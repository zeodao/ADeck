// The `tool_call` hook: `owned_paths` blocking and the Tier 2 gate consultation.
//
// The ticket asks for two different guarantees and both are tested at the hook itself, which is the
// seam `pi` calls before a tool runs (`docs/specs/m6-agent-plugins.md` §Testing): an out-of-bounds
// `write`/`edit` is blocked *locally*, with no network round trip and no file I/O, while a
// high-risk `bash` command is only decided by `POST /ipc/v1/tier2/gate-check`.

import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import { loadBridgeConfig } from "../src/config.ts";
import { PanelIpcClient } from "../src/ipc-client.ts";
import type { ToolCallEvent } from "../src/pi-api.ts";
import {
  HIGH_RISK_COMMAND_PATTERNS,
  TIER2_GATE_CHECK_ENDPOINT,
  createToolCallGuard,
  isHighRiskBashCommand,
  normalizeCommand,
} from "../src/tool-call-guard.ts";
import { FakeIpcServer } from "./support/ipc-server.ts";

const OWNED_PATHS = ["crates/panel-protocol/**"];

let worktree: string;
before(async () => {
  worktree = await mkdtemp(join(tmpdir(), "pi-panel-bridge-hook-"));
});
after(async () => {
  await rm(worktree, { recursive: true, force: true });
});

function stage3Env(overrides: NodeJS.ProcessEnv = {}): NodeJS.ProcessEnv {
  return {
    PANEL_SESSION_ID: "sess-stage3-1",
    PANEL_PROFILE: "stage3_ticket",
    PANEL_IPC_URL: "http://127.0.0.1:1",
    PANEL_IPC_TOKEN: "tok-abc",
    PANEL_OWNED_PATHS: JSON.stringify(OWNED_PATHS),
    PANEL_TICKET_ID: "15",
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

function bashEvent(command: string): ToolCallEvent {
  return { type: "tool_call", toolCallId: "call-3", toolName: "bash", input: { command } } as ToolCallEvent;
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
  ];
  for (const [typed, normalized] of cases) {
    assert.equal(normalizeCommand(typed), normalized, JSON.stringify(typed));
  }
});

/** Every spelling an agent can type for the same high-risk command. */
const BYPASS_SPELLINGS = ["git  push", "git\tpush", "git \\ push", 'git "push" origin main'];

test("a whitespace or quoting variant of a Tier 2 command is still gated", () => {
  for (const spelling of BYPASS_SPELLINGS) {
    assert.equal(isHighRiskBashCommand(spelling), true, `${JSON.stringify(spelling)} must be flagged`);
  }
  assert.equal(isHighRiskBashCommand("rm  -rf /"), true, "the forbidden list is normalised too");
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
    const config = loadBridgeConfig(stage3Env({ PANEL_IPC_URL: server.baseUrl }), { cwd: worktree });
    const guard = createToolCallGuard({
      config,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });

    assert.equal(await guard(bashEvent("git push origin main")), undefined);
    const recorded = server.requestsTo(TIER2_GATE_CHECK_ENDPOINT);
    assert.equal(recorded.length, 1);
    assert.equal(recorded[0]?.token, "tok-abc");
    assert.deepEqual(recorded[0]?.body, {
      type: "tier2_gate_check",
      data: {
        session_id: "sess-stage3-1",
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
    { cwd: worktree },
  );
  const unreachable = createToolCallGuard({
    config,
    // A short deadline: this test is about the *verdict* on an unreachable gate, not about how long
    // a real 30 s in-turn timeout takes.
    client: new PanelIpcClient({ baseUrl: "http://127.0.0.1:1", token: "tok-abc", timeoutMs: 250 }),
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
  const config = loadBridgeConfig(env, { cwd: worktree });
  assert.equal(config.sessionId, undefined);
  const guard = createToolCallGuard({ config });

  const result = await guard(bashEvent("git push origin main"));
  assert.equal(result?.block, true);
  assert.match(result?.reason ?? "", /no PANEL_SESSION_ID/);
});

test("an unmanaged developer terminal carries no profile, so no hook is registered for it", () => {
  // The registration rule itself, rather than a guard call: the guard is never installed without a
  // profile (`src/index.ts::registerToolCallGuard`), which is what keeps a manual `pi` unconstrained.
  const config = loadBridgeConfig({}, { cwd: worktree });
  assert.equal(config.profile, undefined);
});
