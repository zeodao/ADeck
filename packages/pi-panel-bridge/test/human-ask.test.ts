// `ask_human_decision`: a structured question that blocks on the Commander's real answer.
//
// The seam is the same one the Worker enforces — `POST /ipc/v1/human/ask` on a real loopback server
// — because the thing that can silently go wrong is the *plumbing*: an ask that returns before the
// human decides, or one that treats "superseded" (nobody answered) as a decision.

import assert from "node:assert/strict";
import { test } from "node:test";

import { PanelIpcClient } from "../src/ipc-client.ts";
import type { ToolExecutionResult } from "../src/pi-api.ts";
import { HUMAN_ASK_ENDPOINT, createHumanAskTool } from "../src/tools/human-ask.ts";
import { FakeIpcServer } from "./support/ipc-server.ts";

const SESSION_ID = "sess-stage3-1";

const PARAMS = {
  question: "Which migration strategy should ticket 15 use?",
  options: ["Expand-then-contract", "Big-bang rewrite"],
  recommended_option: "Expand-then-contract",
  context: "Both tables are read by panel-hub; a rewrite would break the running worker.",
};

function text(result: ToolExecutionResult): string {
  return result.content.map((part) => (part.type === "text" ? part.text : "")).join("\n");
}

function resolvedBody(): unknown {
  return {
    type: "human_answered",
    data: {
      resolution: {
        card_id: "card-42",
        resolution_kind: "resolved",
        chosen_option_id: "Big-bang rewrite",
        open_question_answers: [{ question_id: "cutover", answer: "do it in one release" }],
        note: "the worker will be drained first",
        resolved_by: "commander",
        resolved_at_ms: 1_700_000_000_000,
      },
    },
  };
}

test("the resolved human choice is returned to the agent", async () => {
  const server = await FakeIpcServer.start(() => ({ status: 200, body: resolvedBody() }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createHumanAskTool({ client, sessionId: SESSION_ID, ticketId: "15" });
    const result = await tool.execute("call-1", PARAMS, undefined, undefined, undefined as never);

    assert.notEqual(result.isError, true, text(result));
    assert.match(text(result), /Commander decision: Big-bang rewrite/);
    assert.match(text(result), /cutover: do it in one release/);
    assert.equal(result.details.resolution?.chosen_option_id, "Big-bang rewrite");

    const recorded = server.requestsTo(HUMAN_ASK_ENDPOINT);
    assert.equal(recorded.length, 1);
    assert.equal(recorded[0]?.token, "tok-abc");
    assert.deepEqual(recorded[0]?.body, {
      type: "human_ask",
      data: { session_id: SESSION_ID, ticket_id: "15", ...PARAMS },
    });
  } finally {
    await server.stop();
  }
});

test("an ask the Worker refuses (422) comes back as a repairable error", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 422,
    body: {
      type: "violations",
      data: {
        status: 422,
        session_id: SESSION_ID,
        violations: [
          {
            source: "schema",
            field_path: "recommended_option",
            code: "human_ask.recommended_not_offered",
            message: 'recommended_option "Expand" is not one of the offered options',
            remediation_hint: "set recommended_option to one of the labels in options",
          },
        ],
      },
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createHumanAskTool({ client, sessionId: SESSION_ID });
    const result = await tool.execute("call-1", PARAMS, undefined, undefined, undefined as never);

    assert.equal(result.isError, true);
    assert.match(text(result), /recommended_option/);
    assert.match(text(result), /set recommended_option to one of the labels in options/);
  } finally {
    await server.stop();
  }
});

test("a superseded resolution is an error: nobody answered, so the agent must not proceed", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "human_answered",
      data: {
        resolution: {
          card_id: "ipc-ask-sess-stage3-1",
          resolution_kind: "superseded",
          chosen_option_id: null,
          open_question_answers: [],
          note: "no Commander answer within 600s; the ask was superseded — stop and wait for a reply",
          resolved_by: "panel-worker",
          resolved_at_ms: 1_700_000_000_000,
        },
      },
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createHumanAskTool({ client, sessionId: SESSION_ID });
    const result = await tool.execute("call-1", PARAMS, undefined, undefined, undefined as never);

    assert.equal(result.isError, true);
    assert.match(text(result), /superseded/);
    assert.match(text(result), /stop and report what is blocked/);
  } finally {
    await server.stop();
  }
});

test("waiting for the Commander is announced, so an unmanaged probe can report awaiting_human", async () => {
  const server = await FakeIpcServer.start(() => ({ status: 200, body: resolvedBody() }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const events: string[] = [];
    const tool = createHumanAskTool({
      client,
      sessionId: SESSION_ID,
      onAwaitingHuman: () => events.push("awaiting_human"),
      onAnswered: () => events.push("answered"),
    });
    await tool.execute("call-1", PARAMS, undefined, undefined, undefined as never);

    assert.deepEqual(events, ["awaiting_human", "answered"]);
  } finally {
    await server.stop();
  }
});

test("custom_decision is formatted as a Commander custom directive without duplicating the note", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "human_answered",
      data: {
        resolution: {
          card_id: "card-custom-1",
          resolution_kind: "resolved",
          chosen_option_id: "custom_decision",
          open_question_answers: [{ question_id: "cutover", answer: "skip migration" }],
          note: "  Keep the existing schema and add a nullable column instead.  ",
          resolved_by: "commander",
          resolved_at_ms: 1_700_000_000_001,
        },
      },
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createHumanAskTool({ client, sessionId: SESSION_ID, ticketId: "15" });
    const result = await tool.execute("call-custom", PARAMS, undefined, undefined, undefined as never);
    const body = text(result);

    assert.notEqual(result.isError, true, body);
    assert.ok(
      body.startsWith(
        "Commander custom directive (instead of offered options): Keep the existing schema and add a nullable column instead.\n",
      ),
      body,
    );
    assert.match(body, /Resolved by commander at 1700000000001 \(card card-custom-1\)\./);
    assert.match(body, /cutover: skip migration/);
    assert.doesNotMatch(body, /Commander decision:/);
    assert.doesNotMatch(body, /Commander note:/);
  } finally {
    await server.stop();
  }
});

test("custom_decision with an empty note shows (empty directive)", async () => {
  const server = await FakeIpcServer.start(() => ({
    status: 200,
    body: {
      type: "human_answered",
      data: {
        resolution: {
          card_id: "card-custom-empty",
          resolution_kind: "resolved",
          chosen_option_id: "custom_decision",
          note: "   ",
          resolved_by: "commander",
          resolved_at_ms: 1_700_000_000_002,
        },
      },
    },
  }));
  try {
    const client = new PanelIpcClient({ baseUrl: server.baseUrl, token: "tok-abc" });
    const tool = createHumanAskTool({ client, sessionId: SESSION_ID });
    const result = await tool.execute("call-custom-empty", PARAMS, undefined, undefined, undefined as never);
    const body = text(result);

    assert.notEqual(result.isError, true, body);
    assert.ok(
      body.startsWith("Commander custom directive (instead of offered options): (empty directive)\n"),
      body,
    );
    assert.doesNotMatch(body, /Commander note:/);
  } finally {
    await server.stop();
  }
});
