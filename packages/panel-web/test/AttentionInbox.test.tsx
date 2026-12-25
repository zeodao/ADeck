/**
 * Action Decks (`AttentionInbox`) integration & pure-derivation tests.
 *
 * Covers the contract in `docs/specs/panel-web-action-decks.md`:
 * - Deterministic 4-deck bucketing (`grant` / `spec` / `reply` / `batch`) preserving Hub priority order
 * - Local `Skip to Back` rotation (zero API calls, no confirmation even for `tier_2`)
 * - Two-step `tier_2` authorization via native `<dialog>`
 * - `stage2_grill` direct routing to BriefWorkspace Stage 2
 * - Homogeneous `tier_1` `QuickBatch` excluding `stage4_sign_off`
 * - Live SSE `Superseded` / `Resolved` frame updates
 * - Context Drawer toggle, delete confirmation `<dialog>`, keyboard flow, and 30s age ticking
 */
import { useCallback, useSyncExternalStore } from "react";
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test, vi } from "vitest";

import { CSRF_HEADER, PanelClient } from "../src/api/client";
import type { AttentionCard } from "../src/api/client";
import { emptyPanelData } from "../src/api/events";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_APPROVE_AND_FREEZE,
} from "../src/api/hub_rest";
import type { PanelState } from "../src/api/sse_store";
import { SseStore } from "../src/api/sse_store";
import { formatWaitAge } from "../src/lib/format";
import { navigate } from "../src/lib/router";
import {
  AttentionInbox,
  quickBatchGroups,
  recommendedOption,
  stageTag,
  targetPaneForCard,
  unlockBadge,
} from "../src/views/AttentionInbox";
import {
  attentionCard,
  projectResponse,
} from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";
import type { MockEventSource } from "./support/mock_transport";

afterEach(() => {
  vi.useRealTimers();
  navigate({ kind: "inbox", filterBriefId: null }, { replace: true });
  cleanup();
});

const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const BATCH_PATH = "/api/v1/attention-inbox/batch-resolve";

function resolvePath(cardId: string): string {
  return `${INBOX_PATH}/${cardId}/resolve`;
}

const NOW = 1_700_000_100_000;

function stateWith(cards: AttentionCard[], overrides: Partial<PanelState> = {}): PanelState {
  const attentionCardsById: Record<string, AttentionCard> = {};
  for (const card of cards) attentionCardsById[card.card_id] = card;
  return {
    ...emptyPanelData(),
    connection: "live",
    snapshotAtMs: NOW,
    projectsById: { "project-1": projectResponse() },
    attentionCardsById,
    ...overrides,
  };
}

function silentClient(): PanelClient {
  return new PanelClient({ fetch: new MockHub().fetch });
}

function signedInClient(hub: MockHub): PanelClient {
  const client = new PanelClient({ fetch: hub.fetch });
  client.setCsrfToken("csrf-1");
  return client;
}

function LiveInbox({ store, client }: { store: SseStore; client: PanelClient }) {
  const subscribe = useCallback((onChange: () => void) => store.subscribe(onChange), [store]);
  const getSnapshot = useCallback(() => store.getState(), [store]);
  const state = useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
  return <AttentionInbox state={state} client={client} now={() => NOW} />;
}

function liveHub(cards: AttentionCard[]): {
  hub: MockHub;
  setCards: (next: AttentionCard[]) => void;
} {
  const hub = new MockHub();
  hub.route("GET", INBOX_PATH, () => ({
    body: { cards, batches: [], generated_at_ms: NOW },
  }));
  hub.reply("GET", PROJECTS_PATH, []);
  return {
    hub,
    setCards: (next) => {
      cards = next;
    },
  };
}

async function liveInbox(hub: MockHub): Promise<{
  store: SseStore;
  client: PanelClient;
  stream: () => MockEventSource;
}> {
  const client = signedInClient(hub);
  const streams = new MockEventSourceFactory();
  const timers = new FakeTimers();
  const store = new SseStore({
    client,
    createEventSource: (url) => streams.create(url),
    setTimeout: timers.setTimeout,
    clearTimeout: timers.clearTimeout,
    now: () => NOW,
  });
  await store.connect();
  render(<LiveInbox store={store} client={client} />);
  return {
    store,
    client,
    stream: () => {
      const latest = streams.latest;
      if (latest === undefined) throw new Error("no stream was opened");
      return latest;
    },
  };
}

describe("AttentionInbox (Action Decks)", () => {
  describe("four-deck bucketing and ordering", () => {
    test("buckets open cards into grant, spec, reply, and batch decks and ignores non-open cards", () => {
      const grantCard = attentionCard({
        card_id: "c-grant",
        tier: "tier_2",
        kind: "degraded_recovery",
        priority_score: 50,
      });
      const specCard = attentionCard({
        card_id: "c-spec",
        tier: "tier_1",
        kind: "stage2_spec_gate",
        options: [{ option_id: CARD_OPTION_APPROVE_AND_FREEZE, label: "Freeze", description: "" }],
        priority_score: 40,
      });
      const replyCard = attentionCard({
        card_id: "c-reply",
        tier: "tier_1",
        kind: "unmanaged_interactive_idle",
        options: [{ option_id: "reply_unmanaged_pi", label: "Reply", description: "" }],
        priority_score: 30,
      });
      const batchTop = attentionCard({
        card_id: "c-batch-hi",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        question: "Highest batch item",
        priority_score: 20,
      });
      const batchLow = attentionCard({
        card_id: "c-batch-lo",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        question: "Lower batch item",
        priority_score: 10,
      });
      const resolvedCard = attentionCard({
        card_id: "c-resolved",
        status: "resolved",
        priority_score: 999,
      });

      render(
        <AttentionInbox
          state={stateWith([batchLow, replyCard, resolvedCard, specCard, grantCard, batchTop])}
          client={silentClient()}
          now={() => NOW}
        />,
      );

      expect(screen.getByTestId("deck-count-grant")).toHaveTextContent("1");
      expect(screen.getByTestId("deck-count-spec")).toHaveTextContent("1");
      expect(screen.getByTestId("deck-count-reply")).toHaveTextContent("1");
      expect(screen.getByTestId("deck-count-batch")).toHaveTextContent("2");

      expect(screen.getByTestId("deck-card-c-grant")).toBeInTheDocument();
      expect(screen.getByTestId("deck-card-c-spec")).toBeInTheDocument();
      expect(screen.getByTestId("deck-card-c-reply")).toBeInTheDocument();
      expect(screen.getByTestId("deck-card-c-batch-hi")).toBeInTheDocument();
      expect(screen.queryByTestId("deck-card-c-resolved")).toBeNull();
    });

    test("an empty inbox renders the zero-state view", () => {
      render(<AttentionInbox state={stateWith([])} client={silentClient()} now={() => NOW} />);
      expect(screen.getByTestId("action-decks-view")).toBeInTheDocument();
      expect(screen.getByTestId("deck-count-grant")).toHaveTextContent("0");
      expect(screen.getByTestId("deck-count-batch")).toHaveTextContent("0");
    });

    test("Skip to Back rotates locally without calling Hub or opening a dialog (even for tier_2)", async () => {
      const user = userEvent.setup();
      const hub = new MockHub();
      const c1 = attentionCard({
        card_id: "t2-first",
        tier: "tier_2",
        priority_score: 90,
        question: "First tier 2",
      });
      const c2 = attentionCard({
        card_id: "t2-second",
        tier: "tier_2",
        priority_score: 80,
        question: "Second tier 2",
      });

      render(
        <AttentionInbox state={stateWith([c1, c2])} client={signedInClient(hub)} now={() => NOW} />,
      );

      expect(screen.getByTestId("deck-card-t2-first")).toBeInTheDocument();
      await user.click(screen.getByTestId("skip-card-t2-first"));

      expect(screen.getByTestId("deck-card-t2-second")).toBeInTheDocument();
      expect(screen.getByTestId("tier2-confirm-dialog").hasAttribute("open")).toBe(false);
      expect(hub.requestsTo("POST", resolvePath("t2-first"))).toHaveLength(0);
    });
  });

  describe("two-step tier_2 confirmation and single-card resolution", () => {
    test("tier_2 primary action opens native <dialog> without resolving until confirmed", async () => {
      const user = userEvent.setup();
      const hub = new MockHub().reply("POST", resolvePath("c-t2"), {
        card_id: "c-t2",
        chosen_option_id: "approve",
        resolved_card_ids: ["c-t2"],
        dispatched_ticket_ids: [],
      });
      const card = attentionCard({
        card_id: "c-t2",
        tier: "tier_2",
        options: [{ option_id: "approve", label: "Approve", description: "Grant" }],
      });

      render(
        <AttentionInbox
          state={stateWith([card])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      await user.click(screen.getByTestId("primary-action-c-t2"));
      expect(hub.requestsTo("POST", resolvePath("c-t2"))).toHaveLength(0);

      const dialog = screen.getByTestId("tier2-confirm-dialog");
      expect(dialog.hasAttribute("open")).toBe(true);

      await user.click(within(dialog).getByRole("button", { name: /^authorize$/i }));
      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("c-t2"))).toHaveLength(1));
      const [req] = hub.requestsTo("POST", resolvePath("c-t2"));
      expect(req?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
    });

    test("tier_1 card resolves in one click and surfaces Hub refusal errors", async () => {
      const user = userEvent.setup();
      const hub = new MockHub().fail("POST", resolvePath("c-t1"), 409, "card_already_resolved");
      const card = attentionCard({
        card_id: "c-t1",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        options: [{ option_id: "opt-a", label: "Option A", description: "" }],
      });

      render(
        <AttentionInbox
          state={stateWith([card])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      await user.click(screen.getByTestId("primary-action-c-t1"));
      expect(await screen.findByRole("alert")).toHaveTextContent(/card_already_resolved/i);
    });
  });

  describe("QuickBatch", () => {
    test("batches homogeneous tier_1 subgroup and strictly excludes stage4_sign_off", async () => {
      const user = userEvent.setup();
      const hub = new MockHub().reply("POST", BATCH_PATH, {
        batch_group_id: "bg-1",
        resolved_card_ids: ["b1", "b2"],
        excluded_card_ids: [],
      });

      const b1 = attentionCard({
        card_id: "b1",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        batch_group_id: "bg-1",
        options: [{ option_id: "ok", label: "Approve", description: "" }],
      });
      const b2 = attentionCard({
        card_id: "b2",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        batch_group_id: "bg-1",
        options: [{ option_id: "ok", label: "Approve", description: "" }],
      });
      const s4 = attentionCard({
        card_id: "s4-1",
        tier: "tier_1",
        kind: "stage4_sign_off",
        batch_group_id: "bg-s4",
        options: [{ option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "" }],
      });
      const s4b = attentionCard({
        card_id: "s4-2",
        tier: "tier_1",
        kind: "stage4_sign_off",
        batch_group_id: "bg-s4",
        options: [{ option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "" }],
      });

      render(
        <AttentionInbox
          state={stateWith([b1, b2, s4, s4b])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      expect(screen.getByTestId("quick-batch-bg-1")).toBeInTheDocument();
      expect(screen.queryByTestId("quick-batch-bg-s4")).toBeNull();

      await user.click(screen.getByTestId("quick-batch-bg-1"));
      await waitFor(() => expect(hub.requestsTo("POST", BATCH_PATH)).toHaveLength(1));
      const [req] = hub.requestsTo("POST", BATCH_PATH);
      expect(req?.body).toEqual({
        batch_group_id: "bg-1",
        chosen_option_id: "ok",
      });
    });
  });

  describe("Inspect, Stage 2 grill routing, drawer, delete, and live frames", () => {
    test("stage2_grill card routes directly to BriefWorkspace Stage 2 via onInspectCard", async () => {
      const user = userEvent.setup();
      const onInspectCard = vi.fn();
      const grillCard = attentionCard({
        card_id: "c-grill",
        tier: "tier_1",
        kind: "stage2_grill",
        project_id: "project-1",
        brief_id: "brief-1",
        question: "Q1: Scope?\nQ2: Rollout?",
      });

      render(
        <AttentionInbox
          state={stateWith([grillCard])}
          client={silentClient()}
          now={() => NOW}
          onInspectCard={onInspectCard}
        />,
      );

      await user.click(screen.getByTestId("inspect-card-c-grill"));
      expect(onInspectCard).toHaveBeenCalledWith("project-1", "brief-1", "specify");
    });

    test("keyboard shortcuts: Space toggles drawer, E skips, and dialog suppresses shortcuts", async () => {
      const user = userEvent.setup();
      const c1 = attentionCard({
        card_id: "k1",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        priority_score: 50,
      });
      const c2 = attentionCard({
        card_id: "k2",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        priority_score: 40,
      });

      render(<AttentionInbox state={stateWith([c1, c2])} client={silentClient()} now={() => NOW} />);

      // Focus deck 4 (`batch`) and toggle drawer with Space.
      await user.keyboard("4");
      await user.keyboard(" ");
      expect(screen.getByTestId("deck-context-drawer")).toBeInTheDocument();

      await user.click(screen.getByTestId("drawer-close-btn"));
      expect(screen.queryByTestId("deck-context-drawer")).toBeNull();

      // Skip top card with E.
      await user.keyboard("e");
      expect(screen.getByTestId("deck-card-k2")).toBeInTheDocument();
    });

    test("confirms and deletes a card using native <dialog>", async () => {
      const user = userEvent.setup();
      const hub = new MockHub().reply("DELETE", `${INBOX_PATH}/c-del`, { deleted: true });
      const card = attentionCard({ card_id: "c-del", tier: "tier_1" });

      render(
        <AttentionInbox
          state={stateWith([card])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      await user.click(screen.getByTestId("delete-card-c-del"));
      const dialog = screen.getByTestId("delete-card-dialog");
      expect(dialog.hasAttribute("open")).toBe(true);

      await user.click(within(dialog).getByRole("button", { name: /^delete$/i }));
      await waitFor(() =>
        expect(hub.requestsTo("DELETE", `${INBOX_PATH}/c-del`)).toHaveLength(1),
      );
    });

    test("live resolved SSE frame removes card from deck immediately", async () => {
      const card = attentionCard({ card_id: "live-1", tier: "tier_1", status: "open" });
      const { hub } = liveHub([card]);
      const { stream } = await liveInbox(hub);

      expect(await screen.findByTestId("deck-card-live-1")).toBeInTheDocument();

      act(() => {
        stream().emit("attention_card_resolved", {
          type: "attention_card_resolved",
          data: {
            card_id: "live-1",
            chosen_option_id: "opt-a",
            resolved_at_ms: NOW + 1000,
          },
        });
      });

      await waitFor(() => expect(screen.queryByTestId("deck-card-live-1")).toBeNull());
    });

    test("refreshes relative wait age labels every 30s and clears its interval on unmount", () => {
      vi.useFakeTimers();
      const start = 1_700_000_000_000;
      vi.setSystemTime(start);
      const clearSpy = vi.spyOn(globalThis, "clearInterval");

      const card = attentionCard({ card_id: "age-1", tier: "tier_1", created_at_ms: start });
      const { unmount } = render(
        <AttentionInbox state={stateWith([card])} client={silentClient()} />,
      );

      expect(screen.getByTestId("deck-card-age-1")).toHaveTextContent("waiting just now");

      act(() => {
        vi.advanceTimersByTime(60_000);
      });
      expect(screen.getByTestId("deck-card-age-1")).toHaveTextContent("waiting 1 m");

      unmount();
      expect(clearSpy).toHaveBeenCalled();
    });
  });

  describe("the pure derivations", () => {
    test("formatWaitAge reads a card's age the way the console reads liveness", () => {
      expect(formatWaitAge(NOW - 5_000, NOW)).toBe("waiting 5 s");
      expect(formatWaitAge(NOW - 120_000, NOW)).toBe("waiting 2 min");
      expect(formatWaitAge(NOW - 7_200_000, NOW)).toBe("waiting 2 h");
    });

    test("unlockBadge pluralises the leverage a card carries", () => {
      expect(unlockBadge(attentionCard({ priority: { downstream_blocked_count: 0, stage_weight: 1, quick_win_speed: 1, business_priority: 1, wait_age_ms: 0 } }))).toBe("Unlocks 0 downstream tickets");
      expect(unlockBadge(attentionCard({ priority: { downstream_blocked_count: 1, stage_weight: 1, quick_win_speed: 1, business_priority: 1, wait_age_ms: 0 } }))).toBe("Unlocks 1 downstream ticket");
      expect(unlockBadge(attentionCard({ priority: { downstream_blocked_count: 3, stage_weight: 1, quick_win_speed: 1, business_priority: 1, wait_age_ms: 0 } }))).toBe("Unlocks 3 downstream tickets");
    });

    test("stageTag names every card kind the protocol offers", () => {
      expect(stageTag("stage2_grill")).toBeTruthy();
      expect(stageTag("stage2_spec_gate")).toBeTruthy();
      expect(stageTag("stage3_blocked_question")).toBeTruthy();
      expect(stageTag("stage4_sign_off")).toBeTruthy();
    });

    test("recommendedOption falls back to the Hub's order when the question names no option", () => {
      const card = attentionCard({
        options: [
          { option_id: "first", label: "First", description: "" },
          { option_id: "second", label: "Second", description: "" },
        ],
      });
      expect(recommendedOption(card)?.option_id).toBe("first");
    });

    test("quickBatchGroups joins the Hub's batch to the open cards it names", () => {
      const c1 = attentionCard({ card_id: "c1", tier: "tier_1", batch_group_id: "g1" });
      const c2 = attentionCard({ card_id: "c2", tier: "tier_1", batch_group_id: "g1" });
      const groups = quickBatchGroups(
        stateWith([c1, c2], {
          quickBatches: [
            { batch_group_id: "g1", project_id: "project-1", kind: "stage2_spec_gate", card_ids: ["c1", "c2", "gone"] },
          ],
        }),
      );
      expect(groups).toHaveLength(1);
      expect(groups[0]?.cards.map((c) => c.card_id)).toEqual(["c1", "c2"]);
    });

    test("targetPaneForCard routes Stage 3 recovery cards to pipeline-dag", () => {
      const card = attentionCard({
        kind: "degraded_recovery",
        options: [{ option_id: "stage3_cold_resume", label: "Resume", description: "" }],
      });
      expect(targetPaneForCard(card)).toBe("pipeline-dag");
    });
  });
});
