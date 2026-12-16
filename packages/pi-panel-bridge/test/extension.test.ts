// The extension seam: what `pi` actually gets when it loads `pi-panel-bridge`.
//
// This harness is the extension *host* — it implements the two `ExtensionAPI` methods the bridge
// uses (`on`, `registerTool`), records what was registered, and can dispatch an event the way `pi`
// does. So these tests answer the questions a reviewer of the module spec would ask: is the right
// tool set present for each profile, does the hook exist where it must, and does a managed session
// really send zero heartbeats while an unmanaged one reports its life?

import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import piPanelBridge from "../src/index.ts";
import { PanelIpcClient } from "../src/ipc-client.ts";
import type { BridgeHost, ToolDefinition } from "../src/pi-api.ts";
import type { TSchema } from "typebox";
import { FakeIpcServer } from "./support/ipc-server.ts";

/** The extension host `pi` would provide, narrowed to what the bridge registers on. */
class FakeExtensionHost {
  readonly tools = new Map<string, ToolDefinition<TSchema>>();
  readonly handlers = new Map<string, ((event: never, context: never) => unknown)[]>();

  on(event: string, handler: (event: never, context: never) => unknown): () => void {
    const existing = this.handlers.get(event) ?? [];
    existing.push(handler);
    this.handlers.set(event, existing);
    return () => {
      this.handlers.set(
        event,
        (this.handlers.get(event) ?? []).filter((candidate) => candidate !== handler),
      );
    };
  }

  registerTool(tool: ToolDefinition<TSchema>): void {
    this.tools.set(tool.name, tool);
  }

  toolNames(): string[] {
    return [...this.tools.keys()].sort();
  }

  hasHook(event: string): boolean {
    return (this.handlers.get(event) ?? []).length > 0;
  }

  async emit(event: string, payload: unknown, context: unknown = {}): Promise<void> {
    for (const handler of this.handlers.get(event) ?? []) {
      await (handler as (event: unknown, context: unknown) => unknown)(payload, context);
    }
  }

  async fireToolCall(payload: unknown): Promise<{ block?: boolean; reason?: string } | undefined> {
    for (const handler of this.handlers.get("tool_call") ?? []) {
      const result = await (
        handler as (event: unknown, context: unknown) => Promise<{ block?: boolean; reason?: string } | undefined> | { block?: boolean; reason?: string } | undefined
      )(payload, {});
      if (result !== undefined) {
        return result;
      }
    }
    return undefined;
  }
}

/** The `ExtensionToolContext` a tool gets; the bridge's tools only need `cwd`. */
function toolContext(cwd: string): never {
  return { cwd } as never;
}

/** The host, cast to the exact type the bridge factory accepts. */
function asHost(host: FakeExtensionHost): BridgeHost {
  return host as unknown as BridgeHost;
}

let worktree: string;
before(async () => {
  worktree = await mkdtemp(join(tmpdir(), "pi-panel-bridge-ext-"));
});
after(async () => {
  await rm(worktree, { recursive: true, force: true });
});

function env(overrides: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  return {
    // A temporary home, so `~/.panel` discovery never depends on the machine running the tests.
    HOME: worktree,
    PANEL_IPC_TOKEN: "tok-abc",
    PANEL_TICKET_ID: "15",
    ...overrides,
  };
}

test("an unmanaged terminal with no PANEL_* endpoint discovers the Worker under ~/.panel", async () => {
  // Zero-config (P1-8): `local_ipc` publishes `~/.panel/ipc.addr` and `~/.panel/ipc.token`, and a
  // developer's own `pi` reports to it with nothing configured.
  const home = await mkdtemp(join(tmpdir(), "pi-panel-bridge-home-"));
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "unmanaged-x", acknowledged_seq_id: 1 } },
  }));
  try {
    const { panelIpcPaths } = await import("../src/config.ts");
    const paths = panelIpcPaths(home);
    await mkdir(paths.panelDir, { recursive: true });
    await writeFile(paths.addrFile, `${server.baseUrl}\n`, "utf8");
    await writeFile(paths.tokenFile, "tok-published\n", "utf8");

    const host = new FakeExtensionHost();
    piPanelBridge(asHost(host), {
      env: { HOME: home },
      cwd: worktree,
      heartbeatIntervalMs: 1000,
    });
    assert.deepEqual(
      host.toolNames(),
      ["ask_human_decision", "notify_human"],
      "unmanaged terminal registers ask_human_decision and notify_human",
    );

    await host.emit("session_start", { type: "session_start", reason: "startup" });
    await host.emit("session_shutdown", { type: "session_shutdown" });

    const heartbeats = server.requestsTo("/ipc/v1/unmanaged/heartbeat");
    assert.ok(heartbeats.length >= 2, `expected a start and a completed heartbeat, saw ${heartbeats.length}`);
    assert.equal(heartbeats[0]?.token, "tok-published", "the token comes from ~/.panel/ipc.token");
    assert.equal(
      (heartbeats.at(-1)?.body as { data?: { state?: string; cwd?: string } }).data?.state,
      "completed",
      "the final heartbeat must be flushed before the session is forgotten",
    );
    assert.equal((heartbeats.at(-1)?.body as { data?: { cwd?: string } }).data?.cwd, worktree);
  } finally {
    await server.stop();
    await rm(home, { recursive: true, force: true });
  }
});

test("a stage2_explore session gets git_ro_query and submit_stage2_explore, and nothing else", async () => {
  const server = await FakeIpcServer.start(() => ({ status: 200, body: {} }));
  try {
    const host = new FakeExtensionHost();
    piPanelBridge(asHost(host), {
      env: env({ PANEL_SESSION_ID: "sess-1", PANEL_PROFILE: "stage2_explore", PANEL_IPC_URL: server.baseUrl }),
      cwd: worktree,
    });

    assert.deepEqual(host.toolNames(), ["git_ro_query", "submit_stage2_explore"]);
    assert.equal(host.hasHook("tool_call"), false, "legacy tool_call guard is removed per ADR-0014");
  } finally {
    await server.stop();
  }
});

test("a stage2_compare session gets git_ro_query and submit_stage2_compare", async () => {
  const host = new FakeExtensionHost();
  piPanelBridge(asHost(host), {
    env: env({ PANEL_SESSION_ID: "sess-2", PANEL_PROFILE: "stage2_compare", PANEL_IPC_URL: "http://127.0.0.1:1" }),
    cwd: worktree,
  });

  assert.deepEqual(host.toolNames(), ["git_ro_query", "submit_stage2_compare"]);
});

test("an implement_flow_orchestrator parent session gets ask_human_decision and no tool_call hook", async () => {
  const host = new FakeExtensionHost();
  piPanelBridge(asHost(host), {
    env: env({
      PANEL_SESSION_ID: "sess-3",
      PANEL_PROFILE: "implement_flow_orchestrator",
      PANEL_ORCHESTRATOR_PID: "4242",
      PANEL_IPC_URL: "http://127.0.0.1:1",
    }),
    cwd: worktree,
    pid: 4242,
  });

  assert.deepEqual(host.toolNames(), ["ask_human_decision"]);
  assert.equal(host.hasHook("tool_call"), false, "legacy tool_call guard is removed per ADR-0014");
});

test("spawned pi-subagents child processes register no orchestrator tools and emit no session_shutdown events", async () => {
  const server = await FakeIpcServer.start(() => ({ status: 200, body: {} }));
  try {
    // Case 1: PI_SUBAGENT_CHILD=1
    const childByEnv = new FakeExtensionHost();
    piPanelBridge(asHost(childByEnv), {
      env: env({
        PANEL_SESSION_ID: "sess-orch-1",
        PANEL_PROFILE: "implement_flow_orchestrator",
        PANEL_ORCHESTRATOR_PID: "4242",
        PI_SUBAGENT_CHILD: "1",
        PANEL_IPC_URL: server.baseUrl,
      }),
      cwd: worktree,
      pid: 4242,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });
    assert.deepEqual(childByEnv.toolNames(), []);
    assert.equal(childByEnv.hasHook("session_start"), false);
    assert.equal(childByEnv.hasHook("session_shutdown"), false);
    await childByEnv.emit("session_start", { type: "session_start", reason: "startup" });
    await childByEnv.emit("session_shutdown", { type: "session_shutdown" });

    // Case 2: PID differs from PANEL_ORCHESTRATOR_PID (e.g. coder/reviewer/final-reviewer child)
    const childByPid = new FakeExtensionHost();
    piPanelBridge(asHost(childByPid), {
      env: env({
        PANEL_SESSION_ID: "sess-orch-1",
        PANEL_PROFILE: "implement_flow_orchestrator",
        PANEL_ORCHESTRATOR_PID: "4242",
        PANEL_IPC_URL: server.baseUrl,
      }),
      cwd: worktree,
      pid: 9999,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
    });
    assert.deepEqual(childByPid.toolNames(), []);
    assert.equal(childByPid.hasHook("session_start"), false);
    assert.equal(childByPid.hasHook("session_shutdown"), false);
    await childByPid.emit("session_start", { type: "session_start", reason: "startup" });
    await childByPid.emit("session_shutdown", { type: "session_shutdown" });

    assert.equal(server.requests.length, 0, "subagent children must emit 0 IPC requests");
  } finally {
    await server.stop();
  }
});

test("an unmanaged terminal registers ask_human_decision + notify_human and no boundary hook, unless PANEL_UNMANAGED=0", async () => {
  const host = new FakeExtensionHost();
  piPanelBridge(asHost(host), { env: env({}), cwd: worktree });

  assert.deepEqual(host.toolNames(), ["ask_human_decision", "notify_human"]);
  assert.equal(host.hasHook("tool_call"), false);
  assert.equal(host.hasHook("session_start"), true, "the heartbeat probe still listens");

  const optedOutHost = new FakeExtensionHost();
  piPanelBridge(asHost(optedOutHost), { env: env({ PANEL_UNMANAGED: "0" }), cwd: worktree });
  assert.deepEqual(optedOutHost.toolNames(), []);
});

test("managed: a full session emits 0 heartbeats, unmanaged: it emits the session's life", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "unmanaged-x", acknowledged_seq_id: 1 } },
  }));
  try {
    const managedHost = new FakeExtensionHost();
    piPanelBridge(asHost(managedHost), {
      env: env({ PANEL_SESSION_ID: "sess-4", PANEL_PROFILE: "implement_flow_orchestrator", PANEL_IPC_URL: server.baseUrl }),
      cwd: worktree,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
      heartbeatIntervalMs: 30,
    });
    await managedHost.emit("session_start", { type: "session_start", reason: "startup" });
    await managedHost.emit("agent_start", { type: "agent_start" });
    await managedHost.emit("tool_execution_start", { type: "tool_execution_start", toolCallId: "c", toolName: "read", args: {} });
    await managedHost.emit("session_shutdown", { type: "session_shutdown" });
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(
      server.requests.length,
      0,
      `a managed session must not report unmanaged heartbeats: ${JSON.stringify(server.requests.map((request) => request.path))}`,
    );

    const unmanagedHost = new FakeExtensionHost();
    piPanelBridge(asHost(unmanagedHost), {
      env: env({ PANEL_IPC_URL: server.baseUrl }),
      cwd: worktree,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
      heartbeatIntervalMs: 1000,
    });
    await unmanagedHost.emit("session_start", { type: "session_start", reason: "startup" });
    await unmanagedHost.emit("tool_execution_start", { type: "tool_execution_start", toolCallId: "c", toolName: "read", args: {} });
    await new Promise((resolve) => setTimeout(resolve, 100));

    const heartbeats = server.requestsTo("/ipc/v1/unmanaged/heartbeat");
    assert.ok(heartbeats.length >= 2, `expected start + tool status, saw ${heartbeats.length}`);
    assert.ok(
      heartbeats.some((request) => (request.body as { data?: { state?: string } }).data?.state === "starting"),
      "session start is reported",
    );
    assert.ok(
      heartbeats.some(
        (request) => (request.body as { data?: { active_tool?: string | null } }).data?.active_tool === "read",
      ),
      "the active tool is reported",
    );
    await unmanagedHost.emit("session_shutdown", { type: "session_shutdown" });
  } finally {
    await server.stop();
  }
});

test("PANEL_TICKET_ID reaches the Worker on the ask, which is how the Hub finds the blocked ticket", async () => {
  // The Worker injects `PANEL_TICKET_ID` (`panel-worker::drivers::pi::panel_environment`); the bridge
  // stamps it on every ask, and the Hub resolves the ticket through it. Without the middle link the
  // ask arrives as `unbound` and no card reaches the Attention Inbox.
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "human_answered",
      data: {
        resolution: {
          card_id: "card-1",
          answer_to: { session_id: "sess-7", ask_id: "ask-1" },
          resolution_kind: "option_selected",
          chosen_option_id: "keep the helper",
          open_question_answers: [],
          resolved_by: "commander",
          resolved_at_ms: 1,
        },
      },
    },
  }));
  try {
    const host = new FakeExtensionHost();
    piPanelBridge(asHost(host), {
      env: env({
        PANEL_SESSION_ID: "sess-7",
        PANEL_PROFILE: "implement_flow_orchestrator",
        PANEL_IPC_URL: server.baseUrl,
      }),
      cwd: worktree,
    });
    const tool = host.tools.get("ask_human_decision");
    assert.ok(tool !== undefined);

    await tool.execute(
      "call-1",
      {
        question: "Reuse the existing glob helper for this ticket?",
        options: ["keep the helper", "write a second one"],
        recommended_option: "keep the helper",
        context: "the helper already normalises both patterns",
      },
      undefined,
      undefined,
      toolContext(worktree),
    );

    const [ask] = server.requestsTo("/ipc/v1/human/ask");
    assert.equal(
      (ask?.body as { data?: { ticket_id?: string } }).data?.ticket_id,
      "15",
      `the ask must carry the ticket the session is implementing: ${JSON.stringify(ask?.body)}`,
    );
  } finally {
    await server.stop();
  }
});

test("a stage2 profile without PANEL_SESSION_ID cannot reach the Worker", async () => {
  const host = new FakeExtensionHost();
  piPanelBridge(asHost(host), {
    env: env({ PANEL_PROFILE: "stage2_explore", PANEL_IPC_URL: "http://127.0.0.1:1" }),
    cwd: worktree,
  });
  const tool = host.tools.get("submit_stage2_explore");
  assert.ok(tool !== undefined);

  const result = (await tool.execute(
    "call-1",
    {
      brief_id: "brief-1",
      proposal_round: 1,
      head_commit_sha: "958c7b4",
      repo_facts: {},
      worker_proposal: {},
    },
    undefined,
    undefined,
    toolContext(worktree),
  )) as { isError?: boolean; content: { type: string; text?: string }[] };

  assert.equal(result.isError, true);
  assert.match(result.content.map((part) => part.text ?? "").join("\n"), /PANEL_SESSION_ID/);
});

test("a managed session with no IPC endpoint still reports the misconfiguration", async () => {
  const host = new FakeExtensionHost();
  piPanelBridge(asHost(host), {
    env: env({ PANEL_SESSION_ID: "sess-6", PANEL_PROFILE: "stage2_compare" }),
    cwd: worktree,
  });
  const tool = host.tools.get("submit_stage2_compare");
  assert.ok(tool !== undefined);

  const result = (await tool.execute(
    "call-1",
    { brief_id: "brief-1", proposal_round: 1, head_commit_sha: "958c7b4", report: {} },
    undefined,
    undefined,
    toolContext(worktree),
  )) as { isError?: boolean; content: { type: string; text?: string }[] };

  assert.equal(result.isError, true);
  assert.match(result.content.map((part) => part.text ?? "").join("\n"), /PANEL_IPC_URL|did not answer/);
});

test("unmanaged agent_end extracts full last assistant text and dynamic IPC + poll-input delivers followUp messages", async () => {
  const { mkdtempSync, mkdirSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");

  const tempHome = mkdtempSync(join(tmpdir(), "pi-bridge-dyn-"));
  let pollCount = 0;
  let queuedMessage: string | undefined = "Proceed with plan A";
  const server = await FakeIpcServer.start((req) => {
    if (req.path === "/ipc/v1/unmanaged/poll-input") {
      pollCount += 1;
      const messages = queuedMessage ? [queuedMessage] : [];
      queuedMessage = undefined;
      return {
        status: 200,
        body: {
          type: "unmanaged_input_batch",
          data: {
            session_id: String((req.body as { data?: { session_id?: string } }).data?.session_id ?? ""),
            messages,
          },
        },
      };
    }
    return {
      status: 200,
      body: { type: "heartbeat_acknowledged", data: { session_id: "s", acknowledged_seq_id: 1 } },
    };
  });

  try {
    const sentMessages: Array<{ content: unknown; options: unknown }> = [];
    const host = new FakeExtensionHost();
    const hostWithSend = Object.assign(asHost(host), {
      sendUserMessage(content: unknown, options?: unknown) {
        sentMessages.push({ content, options });
      },
    });

    // Initialize bridge BEFORE ~/.panel/ipc.addr exists.
    piPanelBridge(hostWithSend, {
      env: { HOME: tempHome, PATH: process.env.PATH },
      cwd: worktree,
      heartbeatIntervalMs: 60_000,
    });

    // Now publish ~/.panel/ipc.addr + ipc.token dynamically.
    const panelDir = join(tempHome, ".panel");
    mkdirSync(panelDir, { recursive: true });
    writeFileSync(join(panelDir, "ipc.token"), "tok-abc\n");
    writeFileSync(join(panelDir, "ipc.addr"), `${server.baseUrl}\n`);

    await host.emit("session_start", { type: "session_start", reason: "startup" });
    await host.emit("agent_start", { type: "agent_start" });
    await host.emit("agent_end", {
      type: "agent_end",
      messages: [
        { role: "user", content: "Scan repo" },
        {
          role: "assistant",
          content: [
            { type: "thinking", thinking: "internal reasoning" },
            { type: "toolCall", id: "tc-1", name: "read", arguments: {} },
          ],
        },
        {
          role: "assistant",
          content: [
            { type: "thinking", thinking: "more secret thought" },
            { type: "text", text: "Finished scanning.\nShould I apply plan A or plan B?" },
          ],
        },
      ],
    });

    await new Promise((resolve) => setTimeout(resolve, 120));

    const heartbeats = server.requestsTo("/ipc/v1/unmanaged/heartbeat");
    const idleHb = heartbeats.find(
      (r) => (r.body as { data?: { state?: string } }).data?.state === "idle",
    );
    assert.ok(idleHb, "expected idle heartbeat");
    assert.equal(
      (idleHb.body as { data?: { turn_summary?: string } }).data?.turn_summary,
      "Finished scanning.\nShould I apply plan A or plan B?",
    );

    assert.ok(pollCount >= 1, "expected poll-input request");
    assert.deepEqual(sentMessages, [
      { content: "Proceed with plan A", options: { deliverAs: "followUp" } },
    ]);

    await host.emit("session_shutdown", { type: "session_shutdown" });
  } finally {
    await server.stop();
    rmSync(tempHome, { recursive: true, force: true });
  }
});

test("unmanaged heartbeats carry pi's session identity from the lifecycle ctx: file first, uuid fallback, absent without one", async () => {
  // Ticket 06: the Worker gates idle heartbeats on `getSessionFile() ?? getSessionId()` (ticket 05),
  // so the bridge must capture the identity off the ctx `pi` hands every lifecycle handler and
  // report it — while an empty ctx (as some harnesses pass) must not crash or fabricate a value.
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "unmanaged-x", acknowledged_seq_id: 1 } },
  }));
  const sessionFile = "/home/dev/.pi/agent/sessions/brief_fb83796c.jsonl";
  const idlePayload = (requests: readonly { readonly body: unknown }[]): { state?: string; agent_session_id?: string } => {
    const idle = (requests as { body?: { data?: { state?: string; agent_session_id?: string } } }[])
      .map((request) => request.body?.data)
      .find((data) => data?.state === "idle");
    assert.ok(idle !== undefined, "expected an idle heartbeat");
    return idle;
  };

  try {
    // Case 1: the ctx exposes a session file — the preferred identity.
    const hostWithFile = new FakeExtensionHost();
    piPanelBridge(asHost(hostWithFile), {
      env: env({ PANEL_IPC_URL: server.baseUrl }),
      cwd: worktree,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
      heartbeatIntervalMs: 60_000,
    });
    const ctxWithFile = { sessionManager: { getSessionFile: () => sessionFile, getSessionId: () => "uuid-file" } };
    await hostWithFile.emit("session_start", { type: "session_start" }, ctxWithFile);
    await hostWithFile.emit("agent_start", { type: "agent_start" }, ctxWithFile);
    await hostWithFile.emit("agent_end", { type: "agent_end", messages: [] }, ctxWithFile);
    await hostWithFile.emit("session_shutdown", { type: "session_shutdown" }, ctxWithFile);
    assert.equal(
      idlePayload(server.requestsTo("/ipc/v1/unmanaged/heartbeat")).agent_session_id,
      sessionFile,
      "the session file path is preferred over the bare uuid",
    );

    // Case 2: no session file yet (never saved) — fall back to the uuid.
    server.requests.length = 0;
    const hostWithUuid = new FakeExtensionHost();
    piPanelBridge(asHost(hostWithUuid), {
      env: env({ PANEL_IPC_URL: server.baseUrl }),
      cwd: worktree,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
      heartbeatIntervalMs: 60_000,
    });
    const ctxWithUuid = { sessionManager: { getSessionFile: () => undefined, getSessionId: () => "f81d4fae-7dec-11d0-a765-00a0c91e6bf6" } };
    await hostWithUuid.emit("session_start", { type: "session_start" }, ctxWithUuid);
    await hostWithUuid.emit("agent_end", { type: "agent_end", messages: [] }, ctxWithUuid);
    await hostWithUuid.emit("session_shutdown", { type: "session_shutdown" }, ctxWithUuid);
    assert.equal(
      idlePayload(server.requestsTo("/ipc/v1/unmanaged/heartbeat")).agent_session_id,
      "f81d4fae-7dec-11d0-a765-00a0c91e6bf6",
      "without a session file the bare session uuid rides along",
    );

    // Case 3: an empty ctx (no sessionManager at all) must neither crash nor fabricate a value.
    server.requests.length = 0;
    const hostAnonymous = new FakeExtensionHost();
    piPanelBridge(asHost(hostAnonymous), {
      env: env({ PANEL_IPC_URL: server.baseUrl }),
      cwd: worktree,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
      heartbeatIntervalMs: 60_000,
    });
    await hostAnonymous.emit("session_start", { type: "session_start" });
    await hostAnonymous.emit("agent_end", { type: "agent_end", messages: [] });
    await hostAnonymous.emit("session_shutdown", { type: "session_shutdown" });
    assert.equal(
      "agent_session_id" in idlePayload(server.requestsTo("/ipc/v1/unmanaged/heartbeat")),
      false,
      "no ctx identity: the field is omitted so the old worker behaviour applies",
    );

    // A managed session stays silent even when the ctx carries an identity.
    server.requests.length = 0;
    const managedHost = new FakeExtensionHost();
    piPanelBridge(asHost(managedHost), {
      env: env({ PANEL_SESSION_ID: "sess-managed", PANEL_PROFILE: "implement_flow_orchestrator", PANEL_IPC_URL: server.baseUrl }),
      cwd: worktree,
      client: new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" }),
      heartbeatIntervalMs: 30,
    });
    await managedHost.emit("session_start", { type: "session_start" }, ctxWithFile);
    await managedHost.emit("agent_end", { type: "agent_end", messages: [] }, ctxWithFile);
    await managedHost.emit("session_shutdown", { type: "session_shutdown" }, ctxWithFile);
    await new Promise((resolve) => setTimeout(resolve, 80));
    assert.equal(server.requests.length, 0, "managed sessions keep the L2 driver as the only channel");
  } finally {
    await server.stop();
  }
});

test("stage2_grill registers doc write guard, skips submit_stage2_* tools, and stays silent for subagents", async () => {
  const host = new FakeExtensionHost();
  const requests: string[] = [];
  const fakeClient = {
    async post(endpoint: string) {
      requests.push(endpoint);
      return { kind: "accepted" as const, status: 200, body: {} };
    },
  };

  piPanelBridge(asHost(host), {
    env: env({
      PANEL_PROFILE: "stage2_grill",
      PANEL_BRIEF_ID: "brief_123",
      PANEL_ORCHESTRATOR_PID: "4242",
    }),
    cwd: worktree,
    client: fakeClient,
    pid: 4242,
  });

  assert.deepEqual(host.toolNames(), []);
  await host.emit("session_start", { type: "session_start" });
  assert.deepEqual(requests, []);

  // Allowed doc paths (relative and cwd-internal absolute)
  for (const allowedPath of [
    "GLOSSARY.md",
    "docs/adr/0021-test.md",
    ".scratch/brief_123/spec.md",
    ".scratch/brief_123/issues/01-foo.md",
    `${worktree}/GLOSSARY.md`,
    `${worktree}/.scratch/brief_123/spec.md`,
  ]) {
    const res = await host.fireToolCall({
      type: "tool_call",
      toolCallId: "tc-allow",
      toolName: "write",
      input: { path: allowedPath, content: "ok" },
    });
    assert.equal(res, undefined, `expected ${allowedPath} to be allowed`);
  }

  // Non-write tools pass through
  for (const toolName of ["bash", "read", "grep", "find", "ls"]) {
    const res = await host.fireToolCall({
      type: "tool_call",
      toolCallId: `tc-${toolName}`,
      toolName,
      input: { path: "src/main.rs" },
    });
    assert.equal(res, undefined, `expected ${toolName} to pass through`);
  }

  // Disallowed paths are blocked synchronously with Chinese guidance
  for (const blockedPath of [
    "src/main.rs",
    "crates/foo/lib.rs",
    ".scratch/other_brief/spec.md",
    "../outside.txt",
    "/etc/hosts",
  ]) {
    const res = await host.fireToolCall({
      type: "tool_call",
      toolCallId: "tc-block",
      toolName: "edit",
      input: { file_path: blockedPath },
    });
    assert.equal(res?.block, true, `expected ${blockedPath} to be blocked`);
    assert.match(res?.reason ?? "", /Stage 2 Grill 阶段禁止修改业务代码/);
  }

  // Subagent child stays completely silent
  const childHost = new FakeExtensionHost();
  piPanelBridge(asHost(childHost), {
    env: env({
      PANEL_PROFILE: "stage2_grill",
      PANEL_BRIEF_ID: "brief_123",
      PANEL_ORCHESTRATOR_PID: "4242",
    }),
    cwd: worktree,
    client: fakeClient,
    pid: 9999,
  });
  assert.deepEqual(childHost.toolNames(), []);
  const childRes = await childHost.fireToolCall({
    type: "tool_call",
    toolCallId: "tc-child",
    toolName: "write",
    input: { path: "src/main.rs" },
  });
  assert.equal(childRes, undefined);
});
