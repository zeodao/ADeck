// The dual-channel anti-race invariant.
//
// `pi` already reports lifecycle events over `--mode rpc` to `PiDriver`. If the L1 extension reported
// the same life over HTTP as well, `panel-worker` would see two interleaved sources for one session,
// which is the race `docs/specs/m6-agent-plugins.md` §Problem Statement 2 exists to prevent. So the
// probe is gated on exactly one thing: `PANEL_SESSION_ID` in `process.env`.
//
// Both halves are asserted by counting real HTTP requests: zero when managed, a life (start, active
// tool, periodic) when unmanaged.

import assert from "node:assert/strict";
import { test } from "node:test";

import { loadBridgeConfig } from "../src/config.ts";
import type { IpcOutcome, IpcTransport } from "../src/ipc-client.ts";
import { PanelIpcClient } from "../src/ipc-client.ts";
import {
  DEFAULT_FINAL_FLUSH_TIMEOUT_MS,
  UNMANAGED_HEARTBEAT_ENDPOINT,
  UnmanagedHeartbeatProbe,
} from "../src/unmanaged-heartbeat.ts";
import { FakeIpcServer } from "./support/ipc-server.ts";

const CWD = "/home/dev/panel";
const INTERVAL_MS = 40;

interface HeartbeatBody {
  readonly type: string;
  readonly data: {
    readonly session_id: string;
    readonly cwd: string;
    readonly state: string;
    readonly active_tool: string | null;
    readonly seq_id: number;
    readonly reported_at_ms: number;
  };
}

function heartbeatBodies(requests: readonly { readonly body: unknown }[]): HeartbeatBody[] {
  return requests.map((request) => request.body as HeartbeatBody);
}

function startProbe(options: {
  readonly env: NodeJS.ProcessEnv;
  readonly client: PanelIpcClient | IpcTransport;
  readonly finalFlushTimeoutMs?: number;
}): UnmanagedHeartbeatProbe {
  return new UnmanagedHeartbeatProbe({
    config: loadBridgeConfig(options.env, { cwd: CWD, homeDir: "/home/dev" }),
    client: options.client,
    intervalMs: INTERVAL_MS,
    ...(options.finalFlushTimeoutMs === undefined ? {} : { finalFlushTimeoutMs: options.finalFlushTimeoutMs }),
  });
}

const UNMANAGED_ENV: NodeJS.ProcessEnv = {
  PANEL_PROFILE: "implement_flow_orchestrator",
};

const MANAGED_ENV: NodeJS.ProcessEnv = {
  PANEL_SESSION_ID: "sess-managed-1",
  PANEL_PROFILE: "implement_flow_orchestrator",
};

test("a managed session posts nothing: the L2 driver is the only telemetry channel", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "sess-managed-1", acknowledged_seq_id: 1 } },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const probe = startProbe({ env: MANAGED_ENV, client });

    probe.start();
    probe.reportRunning();
    probe.reportActiveTool("edit");
    probe.reportActiveTool(undefined);
    probe.reportAwaitingHuman();
    probe.reportAnswered();
    await probe.stop("completed");
    await new Promise((resolve) => setTimeout(resolve, INTERVAL_MS * 3));

    assert.equal(
      server.requests.length,
      0,
      `a managed session must send 0 heartbeats, saw ${JSON.stringify(server.requests.map((request) => request.path))}`,
    );
    assert.equal(probe.enabled, false);
  } finally {
    await server.stop();
  }
});

test("a pi-subagents child process never enables unmanaged heartbeats, even without PANEL_SESSION_ID", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "unmanaged-x", acknowledged_seq_id: 1 } },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const probe = startProbe({
      env: { PANEL_PROFILE: "implement_flow_orchestrator", PI_SUBAGENT_CHILD: "1" },
      client,
    });

    probe.start();
    await probe.stop("completed");
    assert.equal(probe.enabled, false);
    assert.equal(server.requests.length, 0);
  } finally {
    await server.stop();
  }
});

test("an unmanaged session reports start, active tool, and periodic heartbeats", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "unmanaged-x", acknowledged_seq_id: 1 } },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const probe = startProbe({ env: UNMANAGED_ENV, client });
    assert.equal(probe.enabled, true);

    probe.start();
    await waitFor(() => server.requestsTo(UNMANAGED_HEARTBEAT_ENDPOINT).length >= 1);
    probe.reportActiveTool("bash");

    // The periodic tick has to fire without any event at all; that is what makes a silent session
    // visible in the Fleet Monitor.
    await waitFor(() => server.requestsTo(UNMANAGED_HEARTBEAT_ENDPOINT).length >= 3);
    await probe.stop("completed");
    await waitFor(() =>
      heartbeatBodies(server.requestsTo(UNMANAGED_HEARTBEAT_ENDPOINT)).some(
        (body) => body.data.state === "completed",
      ),
    );

    const bodies = heartbeatBodies(server.requestsTo(UNMANAGED_HEARTBEAT_ENDPOINT));
    assert.ok(bodies.length >= 4, `expected start + active tool + ticks + final, saw ${bodies.length}`);
    assert.deepEqual(bodies.map((body) => body.type), bodies.map(() => "unmanaged_heartbeat"));

    const first = bodies[0]?.data;
    assert.equal(first?.state, "starting");
    assert.equal(first?.cwd, CWD);
    assert.equal(first?.active_tool, null);
    assert.ok(
      bodies.every((body) => body.data.cwd === CWD),
      "every heartbeat carries the worktree, not just the first: FleetMonitor renders it per report",
    );

    const toolBody = bodies.find((body) => body.data.active_tool === "bash");
    assert.ok(toolBody !== undefined, "the running tool must be reported");
    assert.equal(toolBody?.data.state, "running");

    const final = bodies.at(-1)?.data;
    assert.equal(final?.state, "completed");

    const seqIds = bodies.map((body) => body.data.seq_id);
    assert.deepEqual(
      seqIds,
      [...seqIds].sort((a, b) => a - b),
      "seq_id must be strictly increasing so reordering cannot move the state backwards",
    );
    assert.equal(new Set(seqIds).size, seqIds.length, "every heartbeat is a new sequence");
    assert.equal(
      new Set(bodies.map((body) => body.data.session_id)).size,
      1,
      "one session id per probe, stable across the session",
    );
    assert.ok((bodies[0]?.data.session_id ?? "").startsWith("unmanaged-"));
  } finally {
    await server.stop();
  }
});

test("awaiting a human is reported, and so is the answer arriving", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "unmanaged-y", acknowledged_seq_id: 1 } },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const probe = startProbe({ env: UNMANAGED_ENV, client });
    probe.start();
    probe.reportAwaitingHuman();
    await waitFor(() => heartbeatBodies(server.requestsTo(UNMANAGED_HEARTBEAT_ENDPOINT)).some((body) => body.data.state === "awaiting_human"));
    probe.reportAnswered();
    await waitFor(() => heartbeatBodies(server.requestsTo(UNMANAGED_HEARTBEAT_ENDPOINT)).some((body) => body.data.state === "running"));
    await probe.stop("completed");
  } finally {
    await server.stop();
  }
});

test("the probe stops reporting once the session ends", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "unmanaged-z", acknowledged_seq_id: 1 } },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const probe = startProbe({ env: UNMANAGED_ENV, client });
    probe.start();
    await waitFor(() => server.requests.length >= 1);
    await probe.stop("completed");
    await waitFor(() => server.requests.length >= 2);
    const afterStop = server.requests.length;
    await new Promise((resolve) => setTimeout(resolve, INTERVAL_MS * 4));

    assert.equal(server.requests.length, afterStop, "no timer survives session shutdown");
  } finally {
    await server.stop();
  }
});

async function waitFor(predicate: () => boolean, timeoutMs = 2000): Promise<void> {
  const startedAt = Date.now();
  while (!predicate()) {
    if (Date.now() - startedAt > timeoutMs) {
      throw new Error("timed out waiting for the condition");
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

test("the final completed heartbeat is awaited before stop() returns", async () => {
  // P2-8: `pi` exits right after `session_shutdown`, so a fire-and-forget final report races the
  // process teardown — and a session whose `completed` never arrived stays running in the Fleet
  // Monitor. The probe therefore waits for that one POST (bounded, see the next test).
  let releaseFinal: (() => void) | undefined;
  let completedPosted = false;
  const client: IpcTransport = {
    post: async (_endpoint, _kind, data): Promise<IpcOutcome> => {
      if ((data as { state?: string }).state === "completed") {
        completedPosted = true;
        await new Promise<void>((resolve) => {
          releaseFinal = resolve;
        });
      }
      return { kind: "accepted", body: {} };
    },
  };
  const probe = startProbe({ env: UNMANAGED_ENV, client });
  probe.start();

  let stopResolved = false;
  const stopping = probe.stop("completed").then(() => {
    stopResolved = true;
  });
  await waitFor(() => completedPosted);
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.equal(stopResolved, false, "stop() must wait for the final POST to answer");

  releaseFinal?.();
  await stopping;
  assert.equal(stopResolved, true);
});

test("setAgentSessionId carries pi's session identity in every heartbeat, or omits the field when unknown", () => {
  // The Worker gates idle heartbeats on this identity (ticket 05), so it must ride along on every
  // report — and must be *absent*, never null or empty, when pi has not given us one, because an
  // explicitly blank `agent_session_id` is a 422 on the wire.
  const probe = startProbe({ env: UNMANAGED_ENV, client: { post: async () => ({ kind: "accepted" as const, body: {} }) } });

  const before = probe.snapshot("starting");
  assert.equal(
    "agent_session_id" in before,
    false,
    "no identity captured yet: the field is omitted, not null",
  );

  probe.setAgentSessionId("  /home/dev/.pi/agent/sessions/abc.jsonl  ");
  const withFile = probe.snapshot("running");
  assert.equal(withFile.agent_session_id, "/home/dev/.pi/agent/sessions/abc.jsonl");

  // A later snapshot keeps the identity: it is session-wide state, not a one-shot.
  assert.equal(probe.snapshot("idle").agent_session_id, "/home/dev/.pi/agent/sessions/abc.jsonl");

  // Blank or missing ids never overwrite the captured identity with garbage — pi calls the same
  // hooks with a real ctx every turn, so a ctx that happens to lack a sessionManager must not
  // erase what an earlier turn captured.
  probe.setAgentSessionId("   ");
  assert.equal(probe.snapshot("idle").agent_session_id, "/home/dev/.pi/agent/sessions/abc.jsonl");
  probe.setAgentSessionId(undefined);
  assert.equal(probe.snapshot("idle").agent_session_id, "/home/dev/.pi/agent/sessions/abc.jsonl");

  // A probe that never captured an identity stays field-less forever.
  const anonymous = startProbe({ env: UNMANAGED_ENV, client: { post: async () => ({ kind: "accepted" as const, body: {} }) } });
  anonymous.setAgentSessionId(undefined);
  assert.equal("agent_session_id" in anonymous.snapshot("completed"), false);
});

test("a managed probe still tolerates setAgentSessionId but never sends a heartbeat", () => {
  // Managed sessions keep the L2 driver as the only telemetry channel; the setter must be safe to
  // call from the shared lifecycle wiring even though the probe is disabled.
  const probe = startProbe({ env: MANAGED_ENV, client: new PanelIpcClient({ baseUrl: "http://127.0.0.1:1", token: "tok" }) });
  assert.equal(probe.enabled, false);
  probe.setAgentSessionId("/home/dev/.pi/agent/sessions/managed.jsonl");
  assert.equal(probe.snapshot("starting").agent_session_id, "/home/dev/.pi/agent/sessions/managed.jsonl");
  probe.start();
  probe.reportRunning();
  // No assertions on traffic: the probe has no timer and posts nothing when disabled (covered by
  // the managed-silence test above); this only proves the wiring cannot throw.
});

test("the final flush is bounded, so a hung Worker never delays the exit", async () => {
  const client: IpcTransport = {
    post: async () => await new Promise<IpcOutcome>(() => {}),
  };
  const probe = startProbe({ env: UNMANAGED_ENV, client, finalFlushTimeoutMs: 80 });
  probe.start();

  const startedAt = Date.now();
  await probe.stop("completed");
  const elapsed = Date.now() - startedAt;

  assert.ok(elapsed < 1500, `stop() waited ${elapsed}ms; the bounded deadline is ${DEFAULT_FINAL_FLUSH_TIMEOUT_MS}ms`);
});
