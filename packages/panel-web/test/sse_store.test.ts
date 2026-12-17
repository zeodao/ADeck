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
  agentSession,
  attentionCard,
  briefDetail,
  briefSummary,
  cardWith,
  comparisonReport,
  projectResponse,
  quickBatch,
  repoBaselineFacts,
  roundResponse,
  ticketResponse,
  wslMountWarning,
} from "./support/fixtures";

const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const PROJECT_PATH = "/api/v1/projects/project-1";
const BRIEF_PATH = "/api/v1/briefs/brief-1";
const SESSIONS_PATH = "/api/v1/sessions";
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
    )
    .reply("GET", SESSIONS_PATH, { sessions: [] });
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
    expect(read).toEqual([INBOX_PATH, PROJECTS_PATH, PROJECT_PATH, BRIEF_PATH, SESSIONS_PATH]);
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

  test("a ticket_status_changed for a ticket the store has not loaded heals via a brief re-read", async () => {
    const hub = scriptedHub();
    const { streams, state } = await live(hub);
    expect(hub.requestsTo("GET", BRIEF_PATH)).toHaveLength(1);

    // The snapshot predates the ticket's freeze, so the frame names a ticket the store has never
    // seen. The old reducer dropped it forever; the store must re-read the brief instead.
    hub.reply(
      "GET",
      BRIEF_PATH,
      briefDetail({
        tickets: [
          ticketResponse({ status: "ready" }),
          ticketResponse({ ticket_id: "ticket-late", status: "succeeded" }),
        ],
      }),
    );
    stream(streams).emit("ticket_status_changed", {
      type: "ticket_status_changed",
      data: {
        brief_id: "brief-1",
        ticket_id: "ticket-late",
        from: "merging_integration",
        to: "succeeded",
      },
    });

    await eventually(() =>
      expect(state().ticketsByBriefId["brief-1"]?.["ticket-late"]?.status).toBe("succeeded"),
    );
    expect(hub.requestsTo("GET", BRIEF_PATH)).toHaveLength(2);
  });

  test("a failed brief re-read is retried instead of silently swallowed", async () => {
    const hub = scriptedHub();
    const { streams, timers, state } = await live(hub);
    let briefReads = 0;
    hub.route("GET", BRIEF_PATH, async () => {
      briefReads += 1;
      if (briefReads === 1) return { status: 503, body: { error: "unavailable" } };
      return {
        body: briefDetail({
          tickets: [ticketResponse({ ticket_id: "ticket-late", status: "running" })],
        }),
      };
    });

    stream(streams).emit("ticket_status_changed", {
      type: "ticket_status_changed",
      data: {
        brief_id: "brief-1",
        ticket_id: "ticket-late",
        from: "pending",
        to: "running",
      },
    });

    // The first re-read failed; the store schedules a retry instead of dropping the error.
    await eventually(() => expect(timers.scheduled.length).toBeGreaterThan(0));
    await timers.runNext();
    await eventually(() =>
      expect(state().ticketsByBriefId["brief-1"]?.["ticket-late"]?.status).toBe("running"),
    );
    expect(briefReads).toBe(2);
  });

  test("an archived brief's 404 degrades its projection instead of emptying the whole snapshot", async () => {
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [projectResponse()])
      .reply("GET", PROJECT_PATH, {
        project: projectResponse(),
        briefs: [briefSummary(), briefSummary({ brief_id: "brief-gone" })],
      })
      .reply("GET", BRIEF_PATH, briefDetail({ tickets: [ticketResponse({ status: "ready" })] }))
      .reply("GET", "/api/v1/briefs/brief-gone", { error: "not found" }, 404)
      .reply("GET", SESSIONS_PATH, { sessions: [] });

    const { state } = await live(hub);

    expect(state().connection).toBe("live");
    expect(state().ticketsByBriefId["brief-1"]?.["ticket-1"]?.status).toBe("ready");
    // The unreadable brief keeps its summary (no tickets) instead of failing everyone else.
    expect(state().briefsById["brief-gone"]?.brief_id).toBe("brief-gone");
    expect(state().ticketsByBriefId["brief-gone"]).toBeUndefined();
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

  test("live Stage 1 -> 2 -> 3 -> 4 transitions sync without reconnect or reload", async () => {
    const hub = new MockHub()
      .reply("GET", INBOX_PATH, { cards: [], batches: [], generated_at_ms: 1 })
      .reply("GET", PROJECTS_PATH, [])
      .reply("GET", SESSIONS_PATH, { sessions: [] });

    const { streams, state } = await live(hub);
    expect(Object.keys(state().projectsById)).toEqual([]);

    // Stage 1: Worker auto-registers a project and uploads its baseline scan.
    const proj = projectResponse({
      project_id: "proj-live",
      name: "live-repo",
      baseline_commit_sha: null,
      baseline_facts: null,
    });
    const scannedFacts = repoBaselineFacts({
      project_id: "proj-live",
      head_commit_sha: "deadbeef",
    });
    const projScanned = {
      ...proj,
      baseline_commit_sha: "deadbeef",
      baseline_facts: scannedFacts,
    };
    hub.reply("GET", PROJECTS_PATH, [projScanned]);

    stream(streams).emit("project_synced", { type: "project_synced", data: { project: proj } });
    expect(state().projectsById["proj-live"]?.name).toBe("live-repo");

    stream(streams).emit("baseline_scanned", {
      type: "baseline_scanned",
      data: { project_id: "proj-live", facts: scannedFacts },
    });
    await eventually(() =>
      expect(state().projectsById["proj-live"]?.baseline_commit_sha).toBe("deadbeef"),
    );

    // Stage 1 -> Stage 2: brief_created refreshes brief detail.
    const liveBrief = briefSummary({
      brief_id: "brief-live",
      project_id: "proj-live",
      stage2_substate: "worker_exploring",
      active_round: 1,
      stage: "specify",
    });
    const liveBriefPath = "/api/v1/briefs/brief-live";
    hub.reply("GET", liveBriefPath, briefDetail({ brief: liveBrief, round: roundResponse({ round: 1 }) }));

    stream(streams).emit("brief_created", { type: "brief_created", data: { brief: liveBrief } });
    await eventually(() => expect(state().roundsByBriefId["brief-live"]?.round).toBe(1));

    // Stage 2 Round 1 wait_decision + stage2_spec_gate card loads Round 1 ComparisonReport live.
    const r1Report = comparisonReport({ brief_id: "brief-live", project_id: "proj-live", proposal_round: 1 });
    hub.reply(
      "GET",
      liveBriefPath,
      briefDetail({
        brief: { ...liveBrief, stage2_substate: "wait_decision", active_round: 1 },
        round: roundResponse({ round: 1, comparison_report: r1Report }),
      }),
    );
    const gateR1 = attentionCard({
      card_id: "card-r1",
      brief_id: "brief-live",
      project_id: "proj-live",
      kind: "stage2_spec_gate",
      proposal_round: 1,
    });
    hub.reply("GET", INBOX_PATH, { cards: [gateR1], batches: [], generated_at_ms: 2 });

    stream(streams).emit("stage2_substate_changed", {
      type: "stage2_substate_changed",
      data: {
        brief_id: "brief-live",
        project_id: "proj-live",
        proposal_round: 1,
        from: "worker_comparing",
        to: "wait_decision",
      },
    });
    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: gateR1 },
    });
    await eventually(() =>
      expect(state().roundsByBriefId["brief-live"]?.comparison_report?.proposal_round).toBe(1),
    );

    // Stage 2 Round 2: advancing round immediately clears stale Round 1 report and loads Round 2 report.
    const r2Report = comparisonReport({
      brief_id: "brief-live",
      project_id: "proj-live",
      proposal_round: 2,
      head_commit_sha: "cafebabe",
    });
    hub.reply(
      "GET",
      liveBriefPath,
      briefDetail({
        brief: { ...liveBrief, stage2_substate: "worker_exploring", active_round: 2 },
        round: roundResponse({ round: 2, comparison_report: null }),
      }),
    );
    stream(streams).emit("stage2_substate_changed", {
      type: "stage2_substate_changed",
      data: {
        brief_id: "brief-live",
        project_id: "proj-live",
        proposal_round: 2,
        from: "wait_decision",
        to: "worker_exploring",
      },
    });
    // Stale Round 1 report is cleared synchronously on round bump.
    expect(state().roundsByBriefId["brief-live"]?.comparison_report).toBeNull();

    hub.reply(
      "GET",
      liveBriefPath,
      briefDetail({
        brief: { ...liveBrief, stage2_substate: "wait_decision", active_round: 2 },
        round: roundResponse({ round: 2, comparison_report: r2Report }),
      }),
    );
    stream(streams).emit("stage2_substate_changed", {
      type: "stage2_substate_changed",
      data: {
        brief_id: "brief-live",
        project_id: "proj-live",
        proposal_round: 2,
        from: "worker_comparing",
        to: "wait_decision",
      },
    });
    await eventually(() =>
      expect(state().roundsByBriefId["brief-live"]?.comparison_report?.proposal_round).toBe(2),
    );

    // Stage 2 -> Stage 3: project_stage_changed(implement) automatically fetches newly frozen TicketSpecs.
    const t1 = ticketResponse({ ticket_id: "T1", status: "ready", retry_count: 0 });
    hub.reply(
      "GET",
      liveBriefPath,
      briefDetail({
        brief: { ...liveBrief, stage2_substate: "spec_frozen", active_round: 2, stage: "implement" },
        round: roundResponse({ round: 2, comparison_report: r2Report }),
        tickets: [t1],
      }),
    );
    stream(streams).emit("project_stage_changed", {
      type: "project_stage_changed",
      data: { project_id: "proj-live", brief_id: "brief-live", from: "specify", to: "implement" },
    });
    await eventually(() =>
      expect(state().ticketsByBriefId["brief-live"]?.["T1"]?.status).toBe("ready"),
    );
    expect(state().briefsById["brief-live"]?.stage).toBe("implement");

    // Stage 3 ticket_status_changed updates both status and retry_count live.
    stream(streams).emit("ticket_status_changed", {
      type: "ticket_status_changed",
      data: {
        brief_id: "brief-live",
        ticket_id: "T1",
        from: "verifying_ticket",
        to: "running",
        retry_count: 2,
      },
    });
    expect(state().ticketsByBriefId["brief-live"]?.["T1"]?.status).toBe("running");
    expect(state().ticketsByBriefId["brief-live"]?.["T1"]?.retry_count).toBe(2);

    // Stage 4: project_stage_changed(accept) + stage4_sign_off card arrive on the same stream.
    const signOff = attentionCard({
      card_id: "card-s4",
      brief_id: "brief-live",
      project_id: "proj-live",
      kind: "stage4_sign_off",
    });
    hub.reply("GET", INBOX_PATH, { cards: [signOff], batches: [], generated_at_ms: 3 });
    stream(streams).emit("project_stage_changed", {
      type: "project_stage_changed",
      data: { project_id: "proj-live", brief_id: "brief-live", from: "implement", to: "accept" },
    });
    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: signOff },
    });

    expect(state().briefsById["brief-live"]?.stage).toBe("accept");
    expect(state().attentionCardsById["card-s4"]?.kind).toBe("stage4_sign_off");
    // Entire Stage 1 -> 4 loop ran on a single live stream with zero reconnects.
    expect(streams.opened).toBe(1);
  });

  test("loadSnapshot heals agentFleetById from GET /api/v1/sessions on reconnect and tracks workerWarnings", async () => {
    const hub = scriptedHub().reply("GET", SESSIONS_PATH, {
      sessions: [
        agentSession({ session_id: "sess-alive", managed: true, cwd: "<REPO_ROOT>/worktrees/T1" }),
        agentSession({ session_id: "sess-phantom", managed: false, cwd: "/tmp/term" }),
      ],
    });
    const { streams, timers, store, state } = await live(hub);

    expect(Object.keys(state().agentFleetById).sort()).toEqual(["sess-alive", "sess-phantom"]);
    expect(state().agentFleetById["sess-alive"]?.cwd).toBe("<REPO_ROOT>/worktrees/T1");

    // Receive a worker_warning frame (and verify duplicate frames for same worker/code/path replace in place).
    const warning = wslMountWarning({ repo_path: "/mnt/c/work/panel" });
    stream(streams).emit("worker_warning", {
      type: "worker_warning",
      data: { worker_id: "worker-1", warning },
    });
    stream(streams).emit("worker_warning", {
      type: "worker_warning",
      data: { worker_id: "worker-1", warning: { ...warning, detected_at_ms: 9_999 } },
    });
    expect(state().workerWarnings).toHaveLength(1);
    expect(state().workerWarnings[0]?.worker_id).toBe("worker-1");
    expect(state().workerWarnings[0]?.detected_at_ms).toBe(9_999);

    // While offline, sess-phantom ends (so session_ended is missed). Reconnect heals from GET /api/v1/sessions.
    hub.reply("GET", SESSIONS_PATH, {
      sessions: [agentSession({ session_id: "sess-alive", managed: true })],
    });
    stream(streams).fail();
    await timers.runNext();
    await eventually(() => expect(store.getState().connection).toBe("live"));

    expect(Object.keys(state().agentFleetById)).toEqual(["sess-alive"]);
  });

  test("an onerror firing mid-loadSnapshot never leaves connection live on a closed socket (P1-11)", async () => {
    const hub = scriptedHub();
    let releaseInbox: (() => void) | undefined;
    let firstInboxCall = true;
    hub.route("GET", INBOX_PATH, async () => {
      if (firstInboxCall) {
        firstInboxCall = false;
        await new Promise<void>((resolve) => {
          releaseInbox = resolve;
        });
      }
      return { body: { cards: [cardWith("card-1")], batches: [], generated_at_ms: 10 } };
    });

    const { store, streams, timers } = wired(hub);
    const connecting = store.connect();
    await Promise.resolve();

    const firstSource = stream(streams);
    // Socket fails while the snapshot is still in flight.
    firstSource.fail();
    expect(firstSource.closed).toBe(true);
    expect(store.getState().connection).toBe("reconnecting");
    expect(timers.scheduled).toHaveLength(1);

    // The stale snapshot now resolves; establish() must NOT overwrite reconnecting with live!
    releaseInbox?.();
    await connecting;
    expect(store.getState().connection).toBe("reconnecting");
    expect(firstSource.closed).toBe(true);

    // The scheduled retry timer opens a second socket and heals cleanly to live.
    await timers.runNext();
    await eventually(() => expect(store.getState().connection).toBe("live"));
    expect(streams.opened).toBe(2);
    expect(stream(streams).closed).toBe(false);
  });

  test("disconnect wipes all in-memory state and ignores in-flight refreshes that resolve afterward (P1-11)", async () => {
    const hub = scriptedHub().reply("GET", SESSIONS_PATH, {
      sessions: [agentSession({ session_id: "sess-1" })],
    });
    const { store, streams, state } = await live(hub);

    stream(streams).emit("worker_warning", {
      type: "worker_warning",
      data: { worker_id: "worker-1", warning: wslMountWarning() },
    });
    expect(Object.keys(state().attentionCardsById).length).toBeGreaterThan(0);
    expect(Object.keys(state().projectsById).length).toBeGreaterThan(0);
    expect(Object.keys(state().briefsById).length).toBeGreaterThan(0);
    expect(Object.keys(state().roundsByBriefId).length).toBeGreaterThan(0);
    expect(Object.keys(state().ticketsByBriefId).length).toBeGreaterThan(0);
    expect(Object.keys(state().agentFleetById).length).toBeGreaterThan(0);
    expect(state().workerWarnings).toHaveLength(1);

    // Gate in-flight inbox, brief, and project refreshes before disconnecting.
    let releaseInbox: (() => void) | undefined;
    let releaseBrief: (() => void) | undefined;
    let releaseProjects: (() => void) | undefined;
    hub.route("GET", INBOX_PATH, async () => {
      await new Promise<void>((resolve) => {
        releaseInbox = resolve;
      });
      return { body: { cards: [cardWith("leaked-card")], batches: [], generated_at_ms: 99 } };
    });
    hub.route("GET", BRIEF_PATH, async () => {
      await new Promise<void>((resolve) => {
        releaseBrief = resolve;
      });
      return {
        body: briefDetail({
          brief: briefSummary({ brief_id: "brief-1", active_round: 2 }),
          round: roundResponse({ round: 2 }),
          tickets: [ticketResponse({ ticket_id: "leaked-ticket" })],
        }),
      };
    });
    hub.route("GET", PROJECTS_PATH, async () => {
      await new Promise<void>((resolve) => {
        releaseProjects = resolve;
      });
      return { body: [projectResponse({ project_id: "leaked-project" })] };
    });

    stream(streams).emit("attention_card_created", {
      type: "attention_card_created",
      data: { card: cardWith("card-99") },
    });
    stream(streams).emit("stage2_substate_changed", {
      type: "stage2_substate_changed",
      data: {
        brief_id: "brief-1",
        project_id: "project-1",
        proposal_round: 2,
        from: "worker_exploring",
        to: "wait_decision",
      },
    });
    stream(streams).emit("project_synced", {
      type: "project_synced",
      data: { project: projectResponse() },
    });

    // Disconnect wipes every map immediately.
    store.disconnect();
    expect(state().connection).toBe("idle");
    expect(state().snapshotAtMs).toBeNull();
    expect(state().attentionCardsById).toEqual({});
    expect(state().quickBatches).toEqual([]);
    expect(state().projectsById).toEqual({});
    expect(state().briefsById).toEqual({});
    expect(state().roundsByBriefId).toEqual({});
    expect(state().ticketsByBriefId).toEqual({});
    expect(state().agentFleetById).toEqual({});
    expect(state().workerWarnings).toEqual([]);

    // In-flight refreshes resolve after logout and must all be discarded.
    releaseInbox?.();
    releaseBrief?.();
    releaseProjects?.();
    await new Promise((resolve) => setTimeout(resolve, 20));

    expect(state().attentionCardsById).toEqual({});
    expect(state().projectsById).toEqual({});
    expect(state().briefsById).toEqual({});
    expect(state().roundsByBriefId).toEqual({});
    expect(state().ticketsByBriefId).toEqual({});
    expect(state().agentFleetById).toEqual({});
    expect(state().workerWarnings).toEqual([]);
  });

  test("applies spec_query_answered, implement_flow_ledger_updated, and implement_flow_completed SSE frames", async () => {
    const { streams, state } = await live();

    stream(streams).emit("spec_query_answered", {
      type: "spec_query_answered",
      data: {
        project_id: "project-1",
        result: {
          query_id: "q-1",
          brief_id: "brief-1",
          question: "Summarize the plan",
          answer: "Two tickets on main.",
          cited_files: ["GLOSSARY.md"],
          answered_at_ms: 100,
        },
      },
    });
    expect(state().specQueriesByBriefId["brief-1"]).toHaveLength(1);
    expect(state().specQueriesByBriefId["brief-1"]?.[0]?.answer).toBe("Two tickets on main.");

    stream(streams).emit("implement_flow_ledger_updated", {
      type: "implement_flow_ledger_updated",
      data: {
        project_id: "project-1",
        snapshot: {
          brief_id: "brief-1",
          integration_branch: "panel/brief-1/integration",
          state: "running",
          active_summary: "Running wave 1",
          tickets: [{ ticket_id: "T-1", status: "running", wave: 1 }],
          updated_at_ms: 200,
        },
      },
    });
    expect(state().implementFlowLedgersByBriefId["brief-1"]?.state).toBe("running");

    stream(streams).emit("implement_flow_completed", {
      type: "implement_flow_completed",
      data: {
        project_id: "project-1",
        brief_id: "brief-1",
        integration_branch: "panel/brief-1/integration",
        head_commit_sha: "abc1234",
        snapshot: {
          brief_id: "brief-1",
          integration_branch: "panel/brief-1/integration",
          state: "complete",
          final_review_status: "ready",
          updated_at_ms: 300,
        },
      },
    });
    expect(state().implementFlowLedgersByBriefId["brief-1"]?.state).toBe("complete");
    expect(state().implementFlowLedgersByBriefId["brief-1"]?.final_review_status).toBe("ready");
  });

  test("stores spec_query_answered error payloads and cancelled brief stage transitions", async () => {
    const { streams, state } = await live();

    stream(streams).emit("spec_query_answered", {
      type: "spec_query_answered",
      data: {
        project_id: "project-1",
        result: {
          query_id: "sq-err-1",
          brief_id: "brief-1",
          question: "Summarize ADR-0016",
          answer: "",
          cited_files: [],
          answered_at_ms: 400,
          error: "pi session exited with status 1",
        },
      },
    });
    expect(state().specQueriesByBriefId["brief-1"]?.[0]?.error).toBe(
      "pi session exited with status 1",
    );

    stream(streams).emit("project_stage_changed", {
      type: "project_stage_changed",
      data: {
        project_id: "project-1",
        brief_id: "brief-1",
        from: "discuss",
        to: "cancelled",
      },
    });
    expect(state().briefsById["brief-1"]?.stage).toBe("cancelled");
  });
});
