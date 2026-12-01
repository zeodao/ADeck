/**
 * The live-state seam: `docs/specs/m5-panel-web.md` ticket M5-T1's third acceptance criterion —
 * "`sse_store.ts` subscribes to `/api/v1/events/stream`, applies incremental updates for cards,
 * briefs, tickets, and fleet sessions, and re-fetches state on reconnect".
 */
import { describe, expect, test } from "vitest";

import { PanelClient } from "../src/api/client";
import type { PanelState } from "../src/api/sse_store";
import { SseStore, isOpenCard, selectOpenCards } from "../src/api/sse_store";
import {
  MockEventSourceFactory,
  MockHub,
  FakeTimers,
  eventually,
  type MockEventSource,
} from "./support/mock_transport";
import {
  attentionCard,
  briefDetail,
  briefSummary,
  cardWith,
  projectResponse,
  quickBatch,
  roundResponse,
  ticketResponse,
} from "./support/fixtures";

const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";
const STREAM_PATH = "/api/v1/events/stream";

/** A Hub scripted with one Stage 1/Stage 2 project and one brief. */
function scriptedHub(): MockHub {
  return new MockHub()
    .reply("GET", INBOX_PATH, {
      cards: [
        cardWith("card-1", { priority_score: 92 }),
        cardWith("card-2", { priority_score: 45 }),
      ],
      batches: [quickBatch({ card_ids: ["card-1", "card-2"] })],
      generated_at_ms: 10,
    })
    .reply("GET", PROJECTS_PATH, [projectResponse()])
    .reply("GET", PROJECT_PATH, { project: projectResponse(), briefs: [briefSummary()] })
    .reply(
      "GET",
      BRIEF_PATH,
      briefDetail({ tickets: [ticketResponse({ status: "ready" })], round: roundResponse() }),
    );
}

/** A store wired to `hub` with a scriptable stream and clock. */
function wired(hub: MockHub): {
  store: SseStore;
  streams: MockEventSourceFactory;
  timers: FakeTimers;
  client: PanelClient;
} {
  const streams = new MockEventSourceFactory();
  const timers = new FakeTimers();
  const client = new PanelClient({ fetch: hub.fetch });
  const store = new SseStore({
    client,
    createEventSource: (url) => streams.create(url),
    setTimeout: timers.setTimeout,
    clearTimeout: timers.clearTimeout,
    now: () => 10_000,
  });
  return { store, streams, timers, client };
}

/** The live stream, once `connect()` has opened it. */
function stream(streams: MockEventSourceFactory): MockEventSource {
  const latest = streams.latest;
  if (latest === undefined) throw new Error("no stream opened");
  return latest;
}

/** Drive `store` to a live connection over the scripted hub. */
async function live(hub: MockHub = scriptedHub()): Promise<{
  store: SseStore;
  streams: MockEventSourceFactory;
  timers: FakeTimers;
  client: PanelClient;
  state: () => PanelState;
}> {
  const wiring = wired(hub);
  await wiring.store.connect();
  return { ...wiring, state: () => wiring.store.getState() };
}

describe("SseStore", () => {
  test("subscribes to the Hub's stream and loads a full snapshot", async () => {
    const { streams, state } = await live();

    expect(streams.instances).toHaveLength(1);
    expect(stream(streams).url).toBe(STREAM_PATH);
    expect(state().connection).toBe("live");
    expect(Object.keys(state().attentionCardsById).sort()).toEqual(["card-1", "card-2"]);
    expect(state().quickBatches[0]?.batch_group_id).toBe("batch_abc");
    expect(state().projectsById["project-1"]?.name).toBe("panel");
    expect(state().briefsById["brief-1"]?.stage2_substate).toBe("worker_exploring");
    expect(state().ticketsByBriefId["brief-1"]?.["ticket-1"]?.status).toBe("ready");
    // The Spec Studio reads the round (number, head commit, comparison report) from the snapshot.
    expect(state().roundsByBriefId["brief-1"]?.round).toBe(1);
    expect(state().roundsByBriefId["brief-1"]?.mcp_task_id).toBe("task-1");
    expect(state().snapshotAtMs).toBe(10_000);
  });

  test("the snapshot walks the Hub's read routes, not one aggregate endpoint", async () => {
    const hub = scriptedHub();
    await live(hub);

    const read = hub.requests.filter((request) => request.method === "GET").map((r) => r.path);
    expect(read).toEqual([INBOX_PATH, PROJECTS_PATH, PROJECT_PATH, BRIEF_PATH]);
  });

  test("a created card is applied at once and its Quick Batch arrives from the Hub", async () => {
    const hub = scriptedHub();
    const { streams, state } = await live(hub);
    hub.reply("GET", INBOX_PATH, {
      cards: [
        cardWith("card-1", { priority_score: 92 }),
        cardWith("card-2", { priority_score: 45 }),
        cardWith("card-3", { priority_score: 70 }),
      ],
      batches: [quickBatch({ card_ids: ["card-1", "card-2", "card-3"] })],
      generated_at_ms: 11,
    });

    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: cardWith("card-3", { priority_score: 70 }) },
    });

    // Incremental first: no round trip is needed for the card itself to be there.
    expect(state().attentionCardsById["card-3"]?.priority_score).toBe(70);

    // Quick Batch membership is the Hub's rule (which options a batch may carry), so the console
    // re-reads it rather than re-deriving it in the browser.
    await eventually(() =>
      expect(state().quickBatches[0]?.card_ids).toEqual(["card-1", "card-2", "card-3"]),
    );
    expect(hub.requestsTo("GET", INBOX_PATH)).toHaveLength(2);
  });

  test("resolved and superseded cards leave the inbox on the frame, without a reload", async () => {
    const hub = scriptedHub();
    const { streams, state } = await live(hub);
    hub.reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 12 });

    stream(streams).emit("attention_card_resolved", {
      type: "attention_card_resolved",
      data: {
        card_id: "card-1",
        card_kind: "stage2_spec_gate",
        resolution: {
          card_id: "card-1",
          chosen_option_id: "approve",
          note: "ok",
          open_question_answers: [],
          resolution_kind: "resolved",
          resolved_at_ms: 11,
          resolved_by: "commander",
        },
      },
    });
    stream(streams).emit("attention_card_superseded", {
      type: "attention_card_superseded",
      data: {
        card_id: "card-2",
        brief_id: "brief-1",
        proposal_round: 1,
        superseded_at_ms: 12,
      },
    });

    expect(Object.keys(state().attentionCardsById)).toEqual([]);
    await eventually(() => expect(state().quickBatches).toEqual([]));
  });

  test("a brief's Stage 2 sub-state moves with stage2_substate_changed", async () => {
    const { streams, state } = await live();

    stream(streams).emit("stage2_substate_changed", {
      type: "stage2_substate_changed",
      data: {
        brief_id: "brief-1",
        project_id: "project-1",
        proposal_round: 2,
        from: "wait_decision",
        to: "failed_degraded",
      },
    });

    expect(state().briefsById["brief-1"]?.stage2_substate).toBe("failed_degraded");
    expect(state().briefsById["brief-1"]?.active_round).toBe(2);
    // The round moves with the brief, so the Spec Studio never shows round 1's report as round 2's.
    expect(state().roundsByBriefId["brief-1"]?.round).toBe(2);
  });

  test("a ticket's Phase A/B status moves with ticket_status_changed, with no refetch", async () => {
    const hub = scriptedHub();
    const { streams, state } = await live(hub);

    stream(streams).emit("ticket_status_changed", {
      type: "ticket_status_changed",
      data: { brief_id: "brief-1", ticket_id: "ticket-1", from: "ready", to: "merging_integration" },
    });

    expect(state().ticketsByBriefId["brief-1"]?.["ticket-1"]?.status).toBe("merging_integration");
    // A ticket frame is self-contained: no read follows it.
    expect(hub.requestsTo("GET", BRIEF_PATH)).toHaveLength(1);
  });

  test("a project's macro stage moves with project_stage_changed", async () => {
    const { streams, state } = await live();

    stream(streams).emit("project_stage_changed", {
      type: "project_stage_changed",
      data: { project_id: "project-1", from: "discuss", to: "implement" },
    });

    expect(state().projectsById["project-1"]?.current_stage).toBe("implement");
  });

  test("the fleet map follows agent telemetry and drops a session that ends", async () => {
    const { streams, state } = await live();

    stream(streams).emit("agent_telemetry", {
      type: "agent_telemetry",
      data: {
        heartbeat: {
          active_tool: "bash",
          managed: true,
          reported_at_ms: 20,
          session_id: "session-1",
          state: "running",
        },
      },
    });
    expect(state().agentFleetById["session-1"]?.active_tool).toBe("bash");

    stream(streams).emit("session_ended", {
      type: "session_ended",
      data: { event: { final_state: "completed", managed: true, session_id: "session-1" } },
    });
    expect(state().agentFleetById["session-1"]).toBeUndefined();
  });

  test("the spec's alternative frame names are accepted as aliases of the Hub's", async () => {
    const hub = scriptedHub();
    const { streams, state } = await live(hub);
    hub.reply("GET", INBOX_PATH, {
      cards: [cardWith("card-1", { priority_score: 92 }), cardWith("card-9", { priority_score: 99 })],
      batches: [],
      generated_at_ms: 30,
    });

    stream(streams).emit("attention_card_upserted", {
      type: "attention_card_upserted",
      data: { card: cardWith("card-9", { priority_score: 99 }) },
    });
    stream(streams).emit("agent_telemetry_updated", {
      type: "agent_telemetry_updated",
      data: {
        heartbeat: {
          managed: false,
          reported_at_ms: 30,
          session_id: "session-2",
          state: "running",
        },
      },
    });

    expect(state().attentionCardsById["card-9"]?.priority_score).toBe(99);
    expect(state().agentFleetById["session-2"]?.managed).toBe(false);
  });

  test("an unknown frame or malformed payload leaves the state untouched", async () => {
    const { streams, state } = await live();
    const before = state();

    stream(streams).emit("worker_warning", { type: "worker_warning", data: { message: "wsl" } });
    stream(streams).emit("attention_card_created", { not: "a frame" });
    expect(state()).toBe(before);

    // A frame whose payload is not JSON at all must not throw into the browser's error channel.
    const listeners = streams.latest;
    expect(() => listeners?.emit("ticket_status_changed", null)).not.toThrow();
    expect(state().ticketsByBriefId["brief-1"]?.["ticket-1"]?.status).toBe("ready");
  });

  test("a frame that lands while the snapshot is loading wins over the snapshot it raced", async () => {
    const hub = scriptedHub();
    let releaseInbox: (() => void) | undefined;
    const gate = new Promise<void>((resolve) => {
      releaseInbox = resolve;
    });
    hub.route("GET", INBOX_PATH, async () => {
      await gate;
      return {
        body: { cards: [cardWith("card-1", { priority_score: 92 })], batches: [], generated_at_ms: 9 },
      };
    });
    const { store, streams } = wired(hub);

    const connecting = store.connect();
    await Promise.resolve();
    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: cardWith("card-7", { priority_score: 88 }) },
    });
    releaseInbox?.();
    await connecting;

    expect(store.getState().attentionCardsById["card-7"]?.priority_score).toBe(88);
  });

  test("a failed Quick Batch re-read says the batches are stale instead of hiding it", async () => {
    const hub = scriptedHub();
    const { streams, state } = await live(hub);
    hub.fail("GET", INBOX_PATH, 503, "unavailable");

    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: cardWith("card-3", { priority_score: 70 }) },
    });

    // The card is applied either way; only its grouping is unconfirmed, and the state admits it.
    expect(state().attentionCardsById["card-3"]?.priority_score).toBe(70);
    await eventually(() => expect(state().quickBatchesStale).toBe(true));

    // A Hub that answers again clears the flag.
    hub.reply("GET", INBOX_PATH, {
      cards: [cardWith("card-3", { priority_score: 70 })],
      batches: [],
      generated_at_ms: 30,
    });
    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: cardWith("card-3", { priority_score: 70 }) },
    });
    await eventually(() => expect(state().quickBatchesStale).toBe(false));
  });

  test("a Hub that cannot answer the snapshot is retried with exponential backoff", async () => {
    const hub = scriptedHub().fail("GET", INBOX_PATH, 503, "unavailable");
    const { store, timers } = wired(hub);

    await store.connect();
    expect(store.getState().connection).toBe("reconnecting");
    expect(timers.lastDelayMs).toBe(1_000);

    await timers.runNext();
    await eventually(() => expect(timers.lastDelayMs).toBe(2_000));

    await timers.runNext();
    await eventually(() => expect(timers.lastDelayMs).toBe(4_000));

    // The ceiling keeps a Hub outage from turning into a hot loop.
    for (let attempt = 0; attempt < 8; attempt += 1) {
      const previous = timers.lastDelayMs;
      await timers.runNext();
      await eventually(() => expect(timers.lastDelayMs).not.toBe(previous));
    }
    expect(timers.lastDelayMs).toBe(30_000);
  });

  test("a dropped stream retries from the base delay and does not hot-loop", async () => {
    const { streams, timers, store } = await live();

    stream(streams).fail();

    expect(stream(streams).closed).toBe(true);
    expect(store.getState().connection).toBe("reconnecting");
    expect(timers.lastDelayMs).toBe(1_000);
    expect(timers.scheduled).toHaveLength(1);
  });

  test("each reconnect re-fetches the snapshot, and a live connection resets the backoff", async () => {
    const hub = scriptedHub();
    const { streams, timers, store } = await live(hub);
    hub.reply("GET", INBOX_PATH, {
      cards: [cardWith("card-1", { priority_score: 92 })],
      batches: [],
      generated_at_ms: 20,
    });

    stream(streams).fail();
    await timers.runNext();
    await eventually(() => expect(store.getState().connection).toBe("live"));

    expect(hub.requestsTo("GET", INBOX_PATH)).toHaveLength(2);
    expect(streams.opened).toBe(2);
    expect(store.getState().connection).toBe("live");
    expect(stream(streams).url).toBe(STREAM_PATH);

    // Healed, so the next drop starts the ladder from the base delay again.
    stream(streams).fail();
    expect(timers.lastDelayMs).toBe(1_000);
  });

  test("disconnect closes the stream and cancels a pending retry", async () => {
    const { streams, timers, store } = await live();

    stream(streams).fail();
    expect(timers.scheduled).toHaveLength(1);

    store.disconnect();
    expect(timers.scheduled).toEqual([]);
    expect(store.getState().connection).toBe("idle");

    // A late error from the stream that was closed must not revive the loop.
    stream(streams).fail();
    expect(timers.scheduled).toEqual([]);
  });

  test("a 401 while loading the snapshot stops instead of retrying, so the shell can log in", async () => {
    const hub = scriptedHub();
    hub.fail("GET", INBOX_PATH, 401, "unauthenticated");
    const expired: string[] = [];
    const { store, client, streams, timers } = wired(hub);
    client.onUnauthorized = (error) => expired.push(error.code);

    await store.connect();

    expect(expired).toEqual(["unauthenticated"]);
    expect(store.getState().connection).toBe("idle");
    expect(timers.scheduled).toEqual([]);
    expect(streams.instances).toHaveLength(1);
    expect(stream(streams).closed).toBe(true);
  });

  test("subscribers are told about every change and get a stable snapshot between them", async () => {
    const { store, streams } = await live();
    const seen: number[] = [];
    const unsubscribe = store.subscribe(() => seen.push(1));
    const stable = store.getState();
    expect(store.getState()).toBe(stable);

    stream(streams).emit("project_stage_changed", {
      type: "project_stage_changed",
      data: { project_id: "project-1", from: "discuss", to: "specify" },
    });
    expect(seen.length).toBeGreaterThan(0);
    expect(store.getState()).not.toBe(stable);

    unsubscribe();
    const afterUnsubscribe = seen.length;
    stream(streams).emit("project_stage_changed", {
      type: "project_stage_changed",
      data: { project_id: "project-1", from: "specify", to: "implement" },
    });
    expect(seen).toHaveLength(afterUnsubscribe);
  });

  test("connect is idempotent, so a re-render cannot open a second stream", async () => {
    const { store, streams } = await live();

    await store.connect();

    expect(streams.instances).toHaveLength(1);
    expect(streams.instances.filter((source) => !source.closed)).toHaveLength(1);
  });

  test("cards arrive keyed by card_id, so a card promoted between rounds replaces itself", async () => {
    const hub = scriptedHub();
    const { streams, state } = await live(hub);
    const promoted = attentionCard({ card_id: "card-1", priority_score: 99, proposal_round: 2 });
    hub.reply("GET", INBOX_PATH, {
      cards: [promoted, cardWith("card-2", { priority_score: 45 })],
      batches: [],
      generated_at_ms: 40,
    });

    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: promoted },
    });

    expect(state().attentionCardsById["card-1"]?.priority_score).toBe(99);
    expect(Object.keys(state().attentionCardsById)).toHaveLength(2);
    await eventually(() => expect(hub.requestsTo("GET", INBOX_PATH)).toHaveLength(2));
  });

  test("the open-card selector orders by priority, then age, then id", async () => {
    const { streams, state } = await live();

    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: attentionCard({ card_id: "card-3", priority_score: 45, created_at_ms: 500 }) },
    });

    expect(selectOpenCards(state()).map((card) => card.card_id)).toEqual([
      "card-1",
      "card-3",
      "card-2",
    ]);
  });

  // The status filter belongs to the selector, not to every view that reads it. The Hub's inbox
  // projection only carries `Open` cards (`db::open_attention_cards` binds `status = Open`), so this
  // is the store holding a status the projection would not have sent — and "open only" must mean one
  // thing to the inbox, the fleet binding and the sign-off offer alike (`isOpenCard`).
  test("the open-card rule is one predicate, and it drops a card the store holds as resolved", async () => {
    const { streams, state } = await live();

    const resolved = attentionCard({ card_id: "card-9", status: "resolved", priority_score: 99 });
    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: resolved },
    });

    expect(Object.keys(state().attentionCardsById)).toContain("card-9");
    expect(selectOpenCards(state()).map((card) => card.card_id)).not.toContain("card-9");
    expect(isOpenCard(resolved)).toBe(false);
    expect(isOpenCard(attentionCard({ status: "open" }))).toBe(true);
  });
});
