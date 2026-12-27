import assert from "node:assert/strict";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import { AntigravityMcpServer } from "../src/antigravity/mcp-server.ts";
import { processAntigravityHook } from "../src/antigravity/hook-runner.ts";
import { createOpenCodePanelPlugin } from "../src/opencode.ts";

interface RecordedReq {
  readonly path: string;
  readonly token: string | undefined;
  readonly body: { type?: string; data?: Record<string, unknown> };
}

class FakeIpcServer {
  private readonly server: ReturnType<typeof createServer>;
  private readonly handler: (req: RecordedReq, res: ServerResponse) => void | Promise<void>;
  readonly requests: RecordedReq[] = [];
  baseUrl = "";

  constructor(
    handler: (
      req: RecordedReq,
      res: ServerResponse,
    ) => void | Promise<void>,
  ) {
    this.handler = handler;
    this.server = createServer((req: IncomingMessage, res: ServerResponse) => {
      const chunks: Buffer[] = [];
      req.on("data", (c) => chunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c)));
      req.on("end", async () => {
        const raw = Buffer.concat(chunks).toString("utf8");
        const parsed = raw ? (JSON.parse(raw) as { type?: string; data?: Record<string, unknown> }) : {};
        const recorded: RecordedReq = {
          path: req.url ?? "",
          token: req.headers["x-panel-ipc-token"] as string | undefined,
          body: parsed,
        };
        this.requests.push(recorded);
        await this.handler(recorded, res);
      });
    });
  }

  async start(port = 0): Promise<void> {
    await new Promise<void>((resolve) => {
      this.server.listen(port, "127.0.0.1", () => {
        const addr = this.server.address();
        if (addr && typeof addr !== "string") {
          this.baseUrl = `http://127.0.0.1:${addr.port}`;
        }
        resolve();
      });
    });
  }

  async stop(): Promise<void> {
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
  }
}

async function setupHome(baseUrl: string, token = "tok-test"): Promise<string> {
  const home = await mkdtemp(join(tmpdir(), "panel-unmanaged-bridge-"));
  await mkdir(join(home, ".panel"), { recursive: true });
  await writeFile(join(home, ".panel", "ipc.addr"), `${baseUrl}\n`, "utf8");
  await writeFile(join(home, ".panel", "ipc.token"), `${token}\n`, "utf8");
  return home;
}

test("OpenCode plugin harness: tools, 422 self-repair, Running->Idle, tool timing & shutdown", async () => {
  let notifyCount = 0;
  const server = new FakeIpcServer((req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.path === "/ipc/v1/unmanaged/heartbeat") {
      res.statusCode = 200;
      res.end(
        JSON.stringify({
          type: "heartbeat_acknowledged",
          data: { session_id: req.body.data?.session_id, acknowledged_seq_id: req.body.data?.seq_id },
        }),
      );
      return;
    }
    if (req.path === "/ipc/v1/unmanaged/notify") {
      notifyCount += 1;
      if (notifyCount === 1) {
        res.statusCode = 422;
        res.end(
          JSON.stringify({
            type: "violations",
            data: {
              violations: [
                {
                  source: "sanitizer",
                  field_path: "message",
                  code: "sanitizer.secret",
                  message: "contains API key",
                  remediation_hint: "remove secret",
                },
              ],
            },
          }),
        );
        return;
      }
      res.statusCode = 200;
      res.end(
        JSON.stringify({
          type: "notify_accepted",
          data: { session_id: req.body.data?.session_id, notification_id: "notif-1" },
        }),
      );
      return;
    }
    if (req.path === "/ipc/v1/human/ask") {
      res.statusCode = 200;
      res.end(
        JSON.stringify({
          type: "human_answered",
          data: {
            resolution: {
              card_id: "card-1",
              resolution_kind: "resolved",
              chosen_option_id: "yes",
              note: "proceed",
            },
          },
        }),
      );
    }
  });
  await server.start();
  const home = await setupHome(server.baseUrl);
  let clock = 1_000;
  try {
    const plugin = await createOpenCodePanelPlugin(
      { directory: "/tmp/demo-repo" },
      { env: { HOME: home }, homeDir: home, cwd: "/tmp/demo-repo", pid: 7777, now: () => clock },
    );

    await plugin.event({ event: { type: "session.created", properties: { sessionID: "oc-1" } } });
    clock = 2_000;
    await plugin["tool.execute.before"]({ tool: "bash", sessionID: "oc-1", callID: "call-1" });
    clock = 47_000;
    await plugin["tool.execute.after"]({ tool: "bash", sessionID: "oc-1", callID: "call-1" });
    await plugin.event({
      event: { type: "session.idle", properties: { sessionID: "oc-1", summary: "Ran tests" } },
    });

    // 422 in-turn self-repair on notify_human, then clean retry
    await assert.rejects(
      () => plugin.tool.notify_human.execute({ title: "Hi", message: "sk-secret" }, { sessionID: "oc-1" }),
      /422/,
    );
    const notifyOk = await plugin.tool.notify_human.execute(
      { title: "Hi", message: "All green" },
      { sessionID: "oc-1" },
    );
    assert.match(notifyOk, /notif-1/);

    const askOk = await plugin.tool.ask_human_decision.execute(
      {
        question: "Deploy?",
        options: ["yes", "no"],
        recommended_option: "yes",
        context: "tests pass",
      },
      { sessionID: "oc-1" },
    );
    assert.match(askOk, /Commander chose: yes/);

    await plugin.shutdown();

    const heartbeats = server.requests.filter((r) => r.path === "/ipc/v1/unmanaged/heartbeat");
    assert.ok(heartbeats.some((h) => h.body.data?.state === "idle" && h.body.data?.last_turn_duration_ms === 45_000));
    assert.ok(heartbeats.some((h) => h.body.data?.active_tool === "bash" && h.body.data?.tool_started_at_ms === 2_000));
    assert.equal(heartbeats.at(-1)?.body.data?.state, "completed");
  } finally {
    await server.stop();
    await rm(home, { recursive: true, force: true });
  }
});

test("Antigravity hooks.json runner emits protojson and fails open in <50ms when Worker is down", async () => {
  const server = new FakeIpcServer((_req, res) => {
    res.statusCode = 200;
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify({ type: "heartbeat_acknowledged", data: { session_id: "conv-1", acknowledged_seq_id: 1 } }));
  });
  await server.start();
  const home = await setupHome(server.baseUrl);
  try {
    let clock = 10_000;
    for (const hook of [
      { hook_event_name: "SessionStart", conversationId: "conv-1", cwd: "/tmp/agy", lastUserInput: "Fix bug" },
      { hook_event_name: "PreInvocation", conversationId: "conv-1", cwd: "/tmp/agy" },
      { hook_event_name: "PreToolUse", conversationId: "conv-1", cwd: "/tmp/agy", tool_name: "run_command", tool_call_id: "tc-9" },
      { hook_event_name: "PostToolUse", conversationId: "conv-1", cwd: "/tmp/agy", tool_name: "run_command" },
      { hook_event_name: "Stop", conversationId: "conv-1", cwd: "/tmp/agy", stop_reason: "NO_TOOL_CALL", turn_duration_ms: 35_000 },
    ]) {
      clock += 100;
      const out = await processAntigravityHook(hook, {
        env: { HOME: home },
        homeDir: home,
        pid: 8888,
        now: () => clock,
      });
      assert.deepEqual(out, {});
    }

    assert.equal(server.requests.length, 5);
    assert.equal(server.requests[2]?.body.data?.active_tool, "run_command");
    assert.equal(server.requests[4]?.body.data?.state, "idle");
    assert.equal(server.requests[4]?.body.data?.last_turn_duration_ms, 35_000);

    // Stop IPC server and verify <50ms fail-open
    await server.stop();
    const t0 = Date.now();
    const out = await processAntigravityHook(
      { hook_event_name: "PreToolUse", conversationId: "conv-1", cwd: "/tmp/agy", tool_name: "edit" },
      { env: { HOME: home }, homeDir: home, pid: 8888, timeoutMs: 30 },
    );
    const elapsed = Date.now() - t0;
    assert.deepEqual(out, {});
    assert.ok(elapsed < 50, `expected <50ms fail-open, took ${elapsed}ms`);
  } finally {
    await rm(home, { recursive: true, force: true });
  }
});

test("Antigravity Stdio MCP server reconnects with identical client_ask_id across IPC restart", async () => {
  const seenClientAskIds: string[] = [];
  let dropFirstAsk = true;

  const makeHandler = (req: RecordedReq, res: ServerResponse) => {
    res.setHeader("content-type", "application/json");
    if (req.path === "/ipc/v1/unmanaged/heartbeat") {
      res.statusCode = 200;
      res.end(JSON.stringify({ type: "heartbeat_acknowledged", data: { session_id: "agy", acknowledged_seq_id: 1 } }));
      return;
    }
    if (req.path === "/ipc/v1/human/ask") {
      const cid = String(req.body.data?.client_ask_id ?? "");
      seenClientAskIds.push(cid);
      if (dropFirstAsk) {
        dropFirstAsk = false;
        res.socket?.destroy();
        return;
      }
      res.statusCode = 200;
      res.end(
        JSON.stringify({
          type: "human_answered",
          data: { resolution: { card_id: "c-1", resolution_kind: "resolved", chosen_option_id: "optA" } },
        }),
      );
    }
  };

  const server = new FakeIpcServer(makeHandler);
  await server.start();
  const home = await setupHome(server.baseUrl);
  try {
    const mcp = new AntigravityMcpServer({
      env: { HOME: home },
      homeDir: home,
      cwd: "/tmp/agy-mcp",
      parentPid: 9999,
      retryDelayMs: 20,
    });
    const initResp = (await mcp.handleRequest({ jsonrpc: "2.0", id: 1, method: "initialize" })) as {
      result?: { serverInfo?: { name?: string } };
    };
    assert.equal(initResp.result?.serverInfo?.name, "panel-bridge");

    const listResp = (await mcp.handleRequest({ jsonrpc: "2.0", id: 2, method: "tools/list" })) as {
      result?: { tools?: Array<{ name: string }> };
    };
    assert.deepEqual(
      listResp.result?.tools?.map((t) => t.name),
      ["ask_human_decision", "notify_human"],
    );

    const callResp = (await mcp.handleRequest({
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: {
        name: "ask_human_decision",
        arguments: {
          question: "Which?",
          options: ["optA", "optB"],
          recommended_option: "optA",
          context: "ctx",
        },
      },
    })) as { result?: { isError?: boolean; content?: Array<{ text: string }> } };

    assert.equal(callResp.result?.isError, false);
    assert.match(callResp.result?.content?.[0]?.text ?? "", /Commander chose: optA/);
    assert.equal(seenClientAskIds.length, 2);
    assert.equal(seenClientAskIds[0], seenClientAskIds[1], "reconnect must reuse identical client_ask_id");
  } finally {
    await server.stop();
    await rm(home, { recursive: true, force: true });
  }
});

test("OpenCode plugin aggregates message.part.updated assistant text onto session.idle and resets across turns", async () => {
  const heartbeats: Array<Record<string, unknown>> = [];
  const server = new FakeIpcServer((req, res) => {
    if (req.path === "/ipc/v1/unmanaged/heartbeat") {
      heartbeats.push((req.body.data ?? {}) as Record<string, unknown>);
      res.statusCode = 200;
      res.end(JSON.stringify({ type: "heartbeat_acknowledged", data: { session_id: "oc", acknowledged_seq_id: 1 } }));
    }
  });
  await server.start();
  const home = await setupHome(server.baseUrl);
  try {
    let clock = 10_000;
    const plugin = await createOpenCodePanelPlugin(
      { directory: "/tmp/oc-proj" },
      { env: { HOME: home }, homeDir: home, now: () => clock, heartbeatIntervalMs: 60_000 },
    );
    await plugin.event({ event: { type: "message.updated", properties: { sessionID: "oc-1", info: { id: "m-1", role: "assistant" } } } });
    await plugin.event({
      event: {
        type: "message.part.updated",
        properties: { part: { id: "p-1", messageID: "m-1", type: "text", text: "Part one." } },
      },
    });
    await plugin.event({
      event: {
        type: "message.part.updated",
        properties: { part: { id: "p-2", messageID: "m-1", type: "text", text: "Part two?" } },
      },
    });
    clock = 12_000;
    await plugin.event({ event: { type: "session.idle", properties: { sessionID: "oc-1" } } });

    const idle1 = heartbeats.find((h) => h.state === "idle");
    assert.equal(idle1?.turn_summary, "Part one.\nPart two?");

    // Second turn without new parts falls back cleanly without repeating turn 1's text.
    clock = 15_000;
    await plugin.event({ event: { type: "session.idle", properties: { sessionID: "oc-1" } } });
    const idles = heartbeats.filter((h) => h.state === "idle");
    assert.equal(idles.length, 2);
    assert.equal(idles[1]?.turn_summary, undefined);
    await plugin.shutdown();
  } finally {
    await server.stop();
    await rm(home, { recursive: true, force: true });
  }
});

test("Antigravity hook-runner handles camelCase protojson fields and extracts final assistant text from transcriptPath", async () => {
  const heartbeats: Array<Record<string, unknown>> = [];
  const server = new FakeIpcServer((req, res) => {
    if (req.path === "/ipc/v1/unmanaged/heartbeat") {
      heartbeats.push((req.body.data ?? {}) as Record<string, unknown>);
      res.statusCode = 200;
      res.end(JSON.stringify({ type: "heartbeat_acknowledged", data: { session_id: "agy", acknowledged_seq_id: 1 } }));
    }
  });
  await server.start();
  const home = await setupHome(server.baseUrl);
  const transcriptPath = join(home, "transcript.jsonl");
  await writeFile(
    transcriptPath,
    [
      JSON.stringify({ role: "user", content: "Check status" }),
      JSON.stringify({ role: "assistant", content: [{ type: "thinking", text: "hidden" }] }),
      JSON.stringify({ role: "assistant", content: [{ type: "text", text: "All checks passed.\nProceed?" }] }),
    ].join("\n"),
  );
  try {
    const out1 = await processAntigravityHook(
      {
        hookEventName: "PreToolUse",
        conversationId: "conv-camel",
        cwd: "/tmp/agy",
        toolCall: { id: "tc-99", name: "run_command" },
      },
      { env: { HOME: home }, homeDir: home, now: () => 50_000 },
    );
    assert.deepEqual(out1, {});
    assert.equal(heartbeats[0]?.active_tool, "run_command");
    assert.equal(heartbeats[0]?.tool_call_id, "tc-99");

    const out2 = await processAntigravityHook(
      {
        hookEventName: "Stop",
        conversationId: "conv-camel",
        cwd: "/tmp/agy",
        terminationReason: "NO_TOOL_CALL",
        transcriptPath,
      },
      { env: { HOME: home }, homeDir: home, now: () => 55_000 },
    );
    assert.deepEqual(out2, {});
    assert.equal(heartbeats[1]?.state, "idle");
    assert.equal(heartbeats[1]?.turn_summary, "All checks passed.\nProceed?");
  } finally {
    await server.stop();
    await rm(home, { recursive: true, force: true });
  }
});

test("OpenCode and Antigravity MCP format custom_decision as a Commander custom directive without Note duplication", async () => {
  const server = new FakeIpcServer((req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.path === "/ipc/v1/unmanaged/heartbeat") {
      res.statusCode = 200;
      res.end(JSON.stringify({ type: "heartbeat_acknowledged", data: { session_id: "s", acknowledged_seq_id: 1 } }));
      return;
    }
    if (req.path === "/ipc/v1/human/ask") {
      res.statusCode = 200;
      res.end(
        JSON.stringify({
          type: "human_answered",
          data: {
            resolution: {
              card_id: "card-custom-1",
              resolution_kind: "resolved",
              chosen_option_id: "custom_decision",
              note: "  Use a feature flag instead.  ",
            },
          },
        }),
      );
    }
  });
  await server.start();
  const home = await setupHome(server.baseUrl);
  try {
    const plugin = await createOpenCodePanelPlugin(
      { directory: "/tmp/oc-custom" },
      { env: { HOME: home }, homeDir: home, cwd: "/tmp/oc-custom", pid: 7778 },
    );
    const ocAnswer = await plugin.tool.ask_human_decision.execute(
      {
        question: "Ship now?",
        options: ["yes", "no"],
        recommended_option: "yes",
        context: "tests pass",
      },
      { sessionID: "oc-custom" },
    );
    assert.equal(
      ocAnswer,
      "Commander custom directive (instead of offered options): Use a feature flag instead.",
    );
    assert.doesNotMatch(ocAnswer, /Note:/);
    await plugin.shutdown();

    const mcp = new AntigravityMcpServer({
      env: { HOME: home },
      homeDir: home,
      cwd: "/tmp/agy-custom",
      parentPid: 9998,
    });
    const callResp = (await mcp.handleRequest({
      jsonrpc: "2.0",
      id: 10,
      method: "tools/call",
      params: {
        name: "ask_human_decision",
        arguments: {
          question: "Ship now?",
          options: ["yes", "no"],
          recommended_option: "yes",
          context: "tests pass",
        },
      },
    })) as { result?: { isError?: boolean; content?: Array<{ text: string }> } };

    assert.equal(callResp.result?.isError, false);
    assert.equal(
      callResp.result?.content?.[0]?.text,
      "Commander custom directive (instead of offered options): Use a feature flag instead.",
    );
    assert.doesNotMatch(callResp.result?.content?.[0]?.text ?? "", /Note:/);
  } finally {
    await server.stop();
    await rm(home, { recursive: true, force: true });
  }
});
