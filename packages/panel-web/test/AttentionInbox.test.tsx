/**
 * Action Decks (`AttentionInbox`) integration & pure-derivation tests.
 *
 * Covers the contract in ADR-0025 / Ticket 04:
 * - Deterministic 4-deck bucketing (`spec` / `reply` / `accept` / `notice`) decoupled from `card.tier`
 * - Whole-card swipe & local `Skip to Back` rotation on ALL decks (including `stage2_grill`)
 * - Multi-option & review-gated cards open `DeckContextDrawer` (never blind-fire `options[0]`)
 * - `DeckContextDrawer` mutually exclusive `custom_decision` free-text submission
 * - Native `<dialog>` confirmation ONLY for merge/tag/cancel/delete
 * - `notice` deck header `Clear notices (N)` calls `POST /api/v1/attention-inbox/dismiss-notices`
 * - Live SSE `Resolved` frame updates & 30s age ticking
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
  CARD_OPTION_CUSTOM_DECISION,
  CARD_OPTION_DISMISS_NOTICE,
  CARD_OPTION_SNOOZE_LONG_TOOL,
  CARD_OPTION_STAGE4_REJECT_AND_REWORK,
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
import { attentionCard, projectResponse } from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";
import type { MockEventSource } from "./support/mock_transport";

afterEach(() => {
  vi.useRealTimers();
  navigate({ kind: "inbox", filterBriefId: null }, { replace: true });
  cleanup();
});

const INBOX_PATH = "/api/v1/attention-inbox";
const PROJECTS_PATH = "/api/v1/projects";
const DISMISS_NOTICES_PATH = "/api/v1/attention-inbox/dismiss-notices";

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
    test("buckets open cards into spec, reply, accept, and notice ignoring card.tier", () => {
      const specCard = attentionCard({
        card_id: "c-spec",
        tier: "tier_2",
        kind: "stage2_spec_gate",
        options: [{ option_id: CARD_OPTION_APPROVE_AND_FREEZE, label: "Freeze", description: "" }],
        priority_score: 40,
      });
      const replyCard = attentionCard({
        card_id: "c-reply",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        options: [
          { option_id: "opt-a", label: "Option A", description: "" },
          { option_id: "opt-b", label: "Option B", description: "" },
        ],
        priority_score: 30,
      });
      const acceptCard = attentionCard({
        card_id: "c-accept",
        tier: "tier_2",
        kind: "stage4_sign_off",
        options: [{ option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "" }],
        priority_score: 25,
      });
      const noticeCard = attentionCard({
        card_id: "c-notice",
        tier: "tier_1",
        kind: "unmanaged_notification",
        options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
        priority_score: 20,
      });
      const alertCard = attentionCard({
        card_id: "c-alert",
        tier: "tier_1",
        kind: "unmanaged_long_tool",
        options: [{ option_id: CARD_OPTION_SNOOZE_LONG_TOOL, label: "Snooze", description: "" }],
        priority_score: 10,
      });
      const resolvedCard = attentionCard({
        card_id: "c-resolved",
        status: "resolved",
        priority_score: 999,
      });

      render(
        <AttentionInbox
          state={stateWith([alertCard, replyCard, resolvedCard, specCard, acceptCard, noticeCard])}
          client={silentClient()}
          now={() => NOW}
        />,
      );

      expect(screen.getByTestId("deck-count-spec")).toHaveTextContent("1");
      expect(screen.getByTestId("deck-count-reply")).toHaveTextContent("1");
      expect(screen.getByTestId("deck-count-accept")).toHaveTextContent("1");
      expect(screen.getByTestId("deck-count-notice")).toHaveTextContent("2");

      expect(screen.getByTestId("deck-card-c-spec")).toBeInTheDocument();
      expect(screen.getByTestId("deck-card-c-reply")).toBeInTheDocument();
      expect(screen.getByTestId("deck-card-c-accept")).toBeInTheDocument();
      expect(screen.getByTestId("deck-card-c-notice")).toBeInTheDocument();
      expect(screen.queryByTestId("deck-card-c-resolved")).toBeNull();
    });

    test("an empty inbox renders the zero-state view", () => {
      render(<AttentionInbox state={stateWith([])} client={silentClient()} now={() => NOW} />);
      expect(screen.getByTestId("action-decks-view")).toBeInTheDocument();
      expect(screen.getByTestId("deck-count-spec")).toHaveTextContent("0");
      expect(screen.getByTestId("deck-count-reply")).toHaveTextContent("0");
      expect(screen.getByTestId("deck-count-accept")).toHaveTextContent("0");
      expect(screen.getByTestId("deck-count-notice")).toHaveTextContent("0");
    });

    test("Skip to Back rotates locally on stage2_grill without calling Hub or opening a dialog", async () => {
      const user = userEvent.setup();
      const hub = new MockHub();
      const c1 = attentionCard({
        card_id: "g-first",
        tier: "tier_2",
        kind: "stage2_grill",
        priority_score: 90,
        question: "First grill",
      });
      const c2 = attentionCard({
        card_id: "g-second",
        tier: "tier_2",
        kind: "stage2_grill",
        priority_score: 80,
        question: "Second grill",
      });

      render(
        <AttentionInbox state={stateWith([c1, c2])} client={signedInClient(hub)} now={() => NOW} />,
      );

      expect(screen.getByTestId("deck-card-g-first")).toBeInTheDocument();
      await user.click(screen.getByTestId("skip-card-g-first"));

      expect(screen.getByTestId("deck-card-g-second")).toBeInTheDocument();
      expect(screen.getByTestId("destructive-action-dialog").hasAttribute("open")).toBe(false);
      expect(hub.requestsTo("POST", resolvePath("g-first"))).toHaveLength(0);
    });
  });

  describe("drawer-gated multi-option cards, custom decision, and targeted dialogs", () => {
    test("Stage 4 accept_and_merge opens drawer first and triggers destructive <dialog> confirmation", async () => {
      const user = userEvent.setup();
      const hub = new MockHub().reply("POST", resolvePath("c-s4"), {
        card_id: "c-s4",
        chosen_option_id: CARD_OPTION_ACCEPT_AND_MERGE,
        resolved_card_ids: ["c-s4"],
        dispatched_ticket_ids: [],
      });
      const card = attentionCard({
        card_id: "c-s4",
        tier: "tier_2",
        kind: "stage4_sign_off",
        options: [
          { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "Merge PR" },
          { option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK, label: "Rework", description: "Fix" },
        ],
      });

      render(
        <AttentionInbox
          state={stateWith([card])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      // Card face primary CTA opens drawer without calling Hub or opening confirm dialog.
      await user.click(screen.getByTestId("primary-action-c-s4"));
      expect(hub.requestsTo("POST", resolvePath("c-s4"))).toHaveLength(0);
      expect(screen.getByTestId("deck-context-drawer")).toBeInTheDocument();

      // Choosing merge inside drawer closes drawer and opens native confirmation dialog.
      await user.click(screen.getByTestId(`drawer-option-${CARD_OPTION_ACCEPT_AND_MERGE}`));
      expect(screen.queryByTestId("deck-context-drawer")).toBeNull();
      expect(hub.requestsTo("POST", resolvePath("c-s4"))).toHaveLength(0);

      const dialog = screen.getByTestId("destructive-action-dialog");
      expect(dialog.hasAttribute("open")).toBe(true);

      await user.click(within(dialog).getByRole("button", { name: /confirm merge/i }));
      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("c-s4"))).toHaveLength(1));
      const [req] = hub.requestsTo("POST", resolvePath("c-s4"));
      expect(req?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
    });

    test("Stage 2 approve_and_freeze and Stage 4 rework resolve directly without confirm dialog", async () => {
      const user = userEvent.setup();
      const hub = new MockHub()
        .reply("POST", resolvePath("c-freeze"), {
          card_id: "c-freeze",
          chosen_option_id: CARD_OPTION_APPROVE_AND_FREEZE,
          resolved_card_ids: ["c-freeze"],
          dispatched_ticket_ids: [],
        })
        .reply("POST", resolvePath("c-rework"), {
          card_id: "c-rework",
          chosen_option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK,
          resolved_card_ids: ["c-rework"],
          dispatched_ticket_ids: [],
        });

      const freezeCard = attentionCard({
        card_id: "c-freeze",
        tier: "tier_2",
        kind: "stage2_spec_gate",
        options: [{ option_id: CARD_OPTION_APPROVE_AND_FREEZE, label: "Freeze", description: "" }],
      });
      const reworkCard = attentionCard({
        card_id: "c-rework",
        tier: "tier_2",
        kind: "stage4_sign_off",
        options: [
          { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "" },
          { option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK, label: "Rework", description: "" },
        ],
      });

      render(
        <AttentionInbox
          state={stateWith([freezeCard, reworkCard])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      await user.click(screen.getByTestId("primary-action-c-freeze"));
      await user.click(screen.getByTestId(`drawer-option-${CARD_OPTION_APPROVE_AND_FREEZE}`));
      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("c-freeze"))).toHaveLength(1));
      expect(screen.getByTestId("destructive-action-dialog").hasAttribute("open")).toBe(false);

      await user.click(screen.getByTestId("primary-action-c-rework"));
      await user.click(screen.getByTestId(`drawer-option-${CARD_OPTION_STAGE4_REJECT_AND_REWORK}`));
      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("c-rework"))).toHaveLength(1));
      expect(screen.getByTestId("destructive-action-dialog").hasAttribute("open")).toBe(false);
    });

    test("question card supports mutually exclusive custom_decision answer in DeckContextDrawer", async () => {
      const user = userEvent.setup();
      const hub = new MockHub()
        .reply("POST", resolvePath("c-q1"), {
          card_id: "c-q1",
          chosen_option_id: CARD_OPTION_CUSTOM_DECISION,
          resolved_card_ids: ["c-q1"],
          dispatched_ticket_ids: [],
        })
        .reply("POST", resolvePath("c-q2"), {
          card_id: "c-q2",
          chosen_option_id: "opt-a",
          resolved_card_ids: ["c-q2"],
          dispatched_ticket_ids: [],
        });

      const q1 = attentionCard({
        card_id: "c-q1",
        kind: "stage3_blocked_question",
        priority_score: 90,
        options: [
          { option_id: "opt-a", label: "Option A", description: "" },
          { option_id: "opt-b", label: "Option B", description: "" },
        ],
      });
      const q2 = attentionCard({
        card_id: "c-q2",
        kind: "unmanaged_human_question",
        priority_score: 80,
        options: [
          { option_id: "opt-a", label: "Option A", description: "" },
          { option_id: "opt-b", label: "Option B", description: "" },
        ],
      });

      render(
        <AttentionInbox
          state={stateWith([q1, q2])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      // Open drawer via card face primary button — never blind-fires options[0].
      await user.click(screen.getByTestId("primary-action-c-q1"));
      expect(hub.requestsTo("POST", resolvePath("c-q1"))).toHaveLength(0);

      const input = screen.getByTestId("drawer-custom-decision-input");
      await user.type(input, "Use SQLite WAL mode instead");
      await user.click(screen.getByTestId("drawer-custom-decision-submit"));

      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("c-q1"))).toHaveLength(1));
      expect(hub.requestsTo("POST", resolvePath("c-q1"))[0]?.body).toEqual({
        chosen_option_id: CARD_OPTION_CUSTOM_DECISION,
        note: "Use SQLite WAL mode instead",
      });
      expect(screen.queryByTestId("deck-context-drawer")).toBeNull();

      // Skip to q2, type draft custom text, then click preset option — draft MUST NOT be attached.
      await user.click(screen.getByTestId("skip-card-c-q1"));
      await user.click(screen.getByTestId("primary-action-c-q2"));
      await user.type(screen.getByTestId("drawer-custom-decision-input"), "ignored draft");
      await user.click(screen.getByTestId("drawer-option-opt-a"));

      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("c-q2"))).toHaveLength(1));
      expect(hub.requestsTo("POST", resolvePath("c-q2"))[0]?.body).toEqual({
        chosen_option_id: "opt-a",
      });
    });

    test("single-option notice card resolves in one click and surfaces Hub refusal errors", async () => {
      const user = userEvent.setup();
      const hub = new MockHub().fail("POST", resolvePath("c-n1"), 409, "card_already_resolved");
      const card = attentionCard({
        card_id: "c-n1",
        tier: "tier_1",
        kind: "unmanaged_notification",
        options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
      });

      render(
        <AttentionInbox
          state={stateWith([card])}
          client={signedInClient(hub)}
          now={() => NOW}
        />,
      );

      await user.click(screen.getByTestId("primary-action-c-n1"));
      expect(await screen.findByRole("alert")).toHaveTextContent(/card_already_resolved/i);
    });
  });

  describe("Bulk clear pure notices", () => {
    test("notice deck header button counts only pure notices and calls dismiss-notices endpoint", async () => {
      const user = userEvent.setup();
      const hub = new MockHub().reply("POST", DISMISS_NOTICES_PATH, {
        resolved_card_ids: ["n1", "n2"],
      });

      const n1 = attentionCard({
        card_id: "n1",
        kind: "unmanaged_notification",
        options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
      });
      const n2 = attentionCard({
        card_id: "n2",
        kind: "unmanaged_interactive_idle",
        agent_kind: "opencode",
        options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
      });
      const alert = attentionCard({
        card_id: "a1",
        kind: "unmanaged_long_tool",
        options: [{ option_id: CARD_OPTION_SNOOZE_LONG_TOOL, label: "Snooze", description: "" }],
      });

      render(
        <AttentionInbox
          state={stateWith([n1, n2, alert])}
          client={signedInClient(hub)}
          projectFilterId="project-1"
          now={() => NOW}
        />,
      );

      const clearBtn = screen.getByTestId("dismiss-all-notices-btn");
      expect(clearBtn).toHaveTextContent("2");

      await user.click(clearBtn);
      await waitFor(() => expect(hub.requestsTo("POST", DISMISS_NOTICES_PATH)).toHaveLength(1));
      expect(hub.requestsTo("POST", DISMISS_NOTICES_PATH)[0]?.body).toEqual({
        project_id: "project-1",
      });
    });

    test("hides clear-notices button when only operational alerts are present", () => {
      const alert = attentionCard({
        card_id: "a1",
        kind: "worker_offline",
        options: [{ option_id: "ack_worker_offline", label: "Ack", description: "" }],
      });
      render(
        <AttentionInbox state={stateWith([alert])} client={silentClient()} now={() => NOW} />,
      );
      expect(screen.queryByTestId("dismiss-all-notices-btn")).toBeNull();
    });
  });

  describe("Inspect, keyboard shortcuts, delete, and live frames", () => {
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

      await user.click(screen.getByTestId("primary-action-c-grill"));
      expect(onInspectCard).toHaveBeenCalledWith("project-1", "brief-1", "specify");
    });

    test("keyboard shortcuts: 1-4 focus decks, Space toggles drawer, Enter opens drawer on multi-option, E skips", async () => {
      const user = userEvent.setup();
      const c1 = attentionCard({
        card_id: "k1",
        kind: "stage3_blocked_question",
        priority_score: 50,
        options: [
          { option_id: "a", label: "A", description: "" },
          { option_id: "b", label: "B", description: "" },
        ],
      });
      const c2 = attentionCard({
        card_id: "k2",
        kind: "stage3_blocked_question",
        priority_score: 40,
        options: [
          { option_id: "a", label: "A", description: "" },
          { option_id: "b", label: "B", description: "" },
        ],
      });

      render(<AttentionInbox state={stateWith([c1, c2])} client={silentClient()} now={() => NOW} />);

      // Focus deck 2 (`reply`) and press Enter — opens drawer instead of blind-firing option A.
      await user.keyboard("2");
      await user.keyboard("{Enter}");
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
