// The one HTTP edge every L1 tool shares: `POST $PANEL_IPC_URL/ipc/v1/…` with the IPC token.
//
// `panel-worker`'s `local_ipc` answers in exactly four shapes (`crates/panel-worker/src/local_ipc.rs`):
// `200` with a `LocalIpcResponse` envelope, `422` with the `ViolationEntry` list the agent has to
// repair in-turn, `4xx/5xx` with `{status, code, message}`, and nothing at all when the daemon is
// not running. Classifying them once here is what keeps every tool's error text honest.

import assert from "node:assert/strict";
import { test } from "node:test";

import { PanelIpcClient } from "../src/ipc-client.ts";
import { FakeIpcServer, unusedLoopbackUrl } from "./support/ipc-server.ts";

test("a 200 answer comes back as the accepted envelope", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: { type: "heartbeat_acknowledged", data: { session_id: "sess-1", acknowledged_seq_id: 3 } },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const outcome = await client.post("/ipc/v1/unmanaged/heartbeat", "unmanaged_heartbeat", {
      session_id: "sess-1",
      seq_id: 3,
    });

    assert.equal(outcome.kind, "accepted");
    const recorded = server.requestsTo("/ipc/v1/unmanaged/heartbeat");
    assert.equal(recorded.length, 1);
    assert.equal(recorded[0]?.token, "tok-abc", "every request carries X-Panel-Ipc-Token");
    assert.deepEqual(recorded[0]?.body, {
      type: "unmanaged_heartbeat",
      data: { session_id: "sess-1", seq_id: 3 },
    });
  } finally {
    await server.stop();
  }
});

test("a 422 answer is parsed into every violation field the agent must repair", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 422,
    body: {
      type: "violations",
      data: {
        status: 422,
        session_id: "sess-1",
        violations: [
          {
            source: "sanitizer",
            field_path: "worker_proposal.understanding",
            code: "sanitizer.secret_detected",
            message: "the artifact contains a credential",
            remediation_hint: "remove the token and describe the credential by name",
          },
          {
            source: "dag",
            field_path: "execution_plan.tickets[0].depends_on",
            code: "dag.cycle_detected",
            message: "the ticket graph contains a cycle",
            remediation_hint: "point ticket 0 at a ticket that does not depend on it",
          },
        ],
      },
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const outcome = await client.post("/ipc/v1/stage2/submit-explore", "stage2_submit_explore", {});

    assert.equal(outcome.kind, "violations");
    if (outcome.kind !== "violations") {
      return;
    }
    assert.equal(outcome.sessionId, "sess-1");
    assert.deepEqual(
      outcome.violations.map((violation) => violation.field_path),
      ["worker_proposal.understanding", "execution_plan.tickets[0].depends_on"],
    );
    assert.equal(outcome.violations[0]?.remediation_hint, "remove the token and describe the credential by name");
  } finally {
    await server.stop();
  }
});

test("a 401 is reported as a rejected request, with the Worker's own message", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 401,
    body: {
      status: 401,
      code: "invalid_ipc_token",
      message: "the X-Panel-Ipc-Token header does not match ~/.panel/ipc.token",
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "stale" });
    const outcome = await client.post("/ipc/v1/tier2/gate-check", "tier2_gate_check", {});

    assert.equal(outcome.kind, "rejected");
    if (outcome.kind !== "rejected") {
      return;
    }
    assert.equal(outcome.status, 401);
    assert.match(outcome.message, /does not match ~\/\.panel\/ipc\.token/);
  } finally {
    await server.stop();
  }
});

test("a daemon that is not listening is a transport error, not an exception", async () => {
  const baseUrl = await unusedLoopbackUrl();
  const client = new PanelIpcClient({ baseUrl, token: "tok-abc" });
  const outcome = await client.post("/ipc/v1/human/ask", "human_ask", {});

  assert.equal(outcome.kind, "transport_error");
  if (outcome.kind !== "transport_error") {
    return;
  }
  assert.match(outcome.message, /did not answer/i);
});
