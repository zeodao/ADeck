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
import { PanelIpcClient } from "../src/ipc-client.ts";
import { UNMANAGED_HEARTBEAT_ENDPOINT, UnmanagedHeartbeatProbe } from "../src/unmanaged-heartbeat.ts";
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
  readonly client: PanelIpcClient;
}): UnmanagedHeartbeatProbe {
  return new UnmanagedHeartbeatProbe({
    config: loadBridgeConfig(options.env, { cwd: CWD }),
    client: options.client,
    intervalMs: INTERVAL_MS,
  });
}

const UNMANAGED_ENV: NodeJS.ProcessEnv = {
  PANEL_PROFILE: "stage3_ticket",
  PANEL_OWNED_PATHS: '["crates/panel-protocol/**"]',
};

const MANAGED_ENV: NodeJS.ProcessEnv = {
  PANEL_SESSION_ID: "sess-managed-1",
  PANEL_PROFILE: "stage3_ticket",
  PANEL_OWNED_PATHS: '["crates/panel-protocol/**"]',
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
