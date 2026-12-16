/**
 * The landing-view seam: `docs/specs/m5-panel-web.md` ticket M5-T2 (global #17)'s three acceptance
 * criteria —
 *
 * 1. `AttentionInbox` renders `Open` cards strictly by descending `priority_score`, each with its
 *    unlock-leverage badge, stage tag, wait duration and highlighted recommended option;
 * 2. homogeneous `Tier 1` cards sharing a `batch_group_id` are surfaced in a Quick Batch banner
 *    whose per-item exclusion toggles decide which card ids `POST …/batch-resolve` resolves;
 * 3. a `Superseded` or `Resolved` SSE frame removes the card from the live DOM, with no reload.
 *
 * The third criterion is driven the way the browser drives it: a real [`SseStore`] over the scripted
 * Mock REST + SSE transport (`docs/specs/m5-panel-web.md` §Testing Decisions §1), a real frame on the
 * stream, and a DOM assertion afterwards.
 */
import { useCallback, useSyncExternalStore } from "react";
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test, vi } from "vitest";

import { CSRF_HEADER, PanelClient } from "../src/api/client";
import type { AttentionCard } from "../src/api/client";
import { emptyPanelData } from "../src/api/events";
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
  briefSummary,
  projectResponse,
  quickBatch,
  requirementBrief,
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

/** `POST /api/v1/attention-inbox/{card_id}/resolve` for `cardId`. */
function resolvePath(cardId: string): string {
  return `${INBOX_PATH}/${cardId}/resolve`;
}

/** A fixed "now" for the wait durations, so the ages are readable in a failure message. */
const NOW = 1_700_000_100_000;

/** One state snapshot holding `cards`, with the live connection the shell would have. */
function stateWith(cards: AttentionCard[], overrides: Partial<PanelState> = {}): PanelState {
  const attentionCardsById: Record<string, AttentionCard> = {};
  for (const card of cards) attentionCardsById[card.card_id] = card;
  return { ...emptyPanelData(), connection: "live", snapshotAtMs: NOW, attentionCardsById, ...overrides };
}

/** A client that answers nothing: for the tests that never mutate. */
function silentClient(): PanelClient {
  return new PanelClient({ fetch: new MockHub().fetch });
}

/** A signed-in client over `hub`, so a mutation carries the CSRF token the Hub requires. */
function signedInClient(hub: MockHub): PanelClient {
  const client = new PanelClient({ fetch: hub.fetch });
  client.setCsrfToken("csrf-1");
  return client;
}

/** Render the inbox over one fixed snapshot. */
function renderState(state: PanelState, client: PanelClient = silentClient()): void {
  render(<AttentionInbox state={state} client={client} now={() => NOW} />);
}

/** The ranked card feed, which every card assertion is scoped to. */
function feed(): HTMLElement {
  return screen.getByTestId("inbox-cards");
}

/** The card titles in the rendered order of the feed. */
function feedTitles(): (string | null)[] {
  return within(feed())
    .getAllByRole("heading", { level: 3 })
    .map((heading) => heading.textContent);
}

/** One card's `<li>`, addressed by its card id. */
function cardElement(cardId: string): HTMLElement {
  const element = document.querySelector<HTMLElement>(`[data-testid="card-${cardId}"]`);
  if (element === null) throw new Error(`card ${cardId} is not rendered`);
  return element;
}

/** The `option_id` the inbox highlighted on `cardId`, read off the rendered option list. */
function highlightedOptionId(cardId: string): string | null | undefined {
  const recommended = within(cardElement(cardId)).getByText("Recommended");
  return recommended.closest("[data-option-id]")?.getAttribute("data-option-id");
}

/**
 * A live inbox: the shell's own wiring (`useSyncExternalStore` over the store) in miniature, so the
 * view under test is the one the Commander sees and not a mock of it.
 */
function LiveInbox({ store, client }: { store: SseStore; client: PanelClient }) {
  const subscribe = useCallback(
    (onChange: () => void) => store.subscribe(onChange),
    [store],
  );
  const getSnapshot = useCallback(() => store.getState(), [store]);
  const state = useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
  return <AttentionInbox state={state} client={client} now={() => NOW} />;
}

/** A Hub whose inbox read reflects `cards` as the test mutates them. */
function liveHub(cards: AttentionCard[]): {
  hub: MockHub;
  setCards: (next: AttentionCard[]) => void;
} {
  const hub = new MockHub();
  hub.route("GET", INBOX_PATH, () => ({
    body: { cards, batches: [], generated_at_ms: NOW },
  }));
  // The snapshot walks the read routes in order (`api/sse_store.ts`), so an unscripted project list
  // would fail the whole snapshot and leave the store with nothing.
  hub.reply("GET", PROJECTS_PATH, []);
  return {
    hub,
    setCards: (next) => {
      cards = next;
    },
  };
}

/** Connect a real store over `hub`, so a test can push frames at the live view. */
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

describe("AttentionInbox", () => {
  describe("ranking and per-card leverage", () => {
    test("renders open cards strictly by descending priority_score", () => {
      renderState(
        stateWith([
          attentionCard({
            card_id: "card-45",
            title: "Low leverage",
            priority_score: 45,
            created_at_ms: NOW - 300_000,
          }),
          attentionCard({
            card_id: "card-92",
            title: "Highest leverage",
            priority_score: 92,
            created_at_ms: NOW - 60_000,
          }),
          attentionCard({
            card_id: "card-60",
            title: "Mid leverage",
            priority_score: 60,
            created_at_ms: NOW - 30_000,
          }),
        ]),
      );

      expect(feedTitles()).toEqual(["Highest leverage", "Mid leverage", "Low leverage"]);
      // The snapshot order is not the render order: priority_score decides, not the map's insertion.
      expect(feed()).toHaveTextContent("Highest leverage");
    });

    test("a card whose status is not open never reaches the feed", () => {
      renderState(
        stateWith([
          attentionCard({ card_id: "card-open", title: "Still open", priority_score: 50 }),
          attentionCard({
            card_id: "card-done",
            title: "Already decided",
            priority_score: 99,
            status: "resolved",
            resolved_at_ms: NOW,
          }),
          attentionCard({
            card_id: "card-old",
            title: "Round 1 leftover",
            priority_score: 98,
            status: "superseded",
          }),
        ]),
      );

      expect(feedTitles()).toEqual(["Still open"]);
    });

    test("a card carries its unlock-leverage badge, stage tag, wait age and recommended option", () => {
      renderState(
        stateWith([
          attentionCard({
            card_id: "card-1",
            title: "Stage 3 blocked: strong console",
            priority_score: 92,
            kind: "stage3_blocked_question",
            tier: "tier_2",
            created_at_ms: NOW - 5 * 60_000,
            priority: {
              business_priority: 0,
              downstream_blocked_count: 6,
              quick_win_speed: 0.5,
              stage_weight: 2,
              wait_age_ms: 0,
            },
          }),
        ]),
      );

      const card = cardElement("card-1");
      expect(card).toHaveTextContent("Unlocks 6 downstream tickets");
      expect(card).toHaveTextContent("Stage 3 · Blocked question");
      expect(card).toHaveTextContent("Tier 2");
      expect(card).toHaveTextContent("waiting 5 min");
      // The Hub's card builders put the recommended/affirmative option first.
      expect(highlightedOptionId("card-1")).toBe("approve");
      expect(within(card).getByText("Reject").closest("[data-option-id]")).toHaveAttribute(
        "data-recommended",
        "false",
      );
    });

    test("an agent's own recommendation is the highlighted option, not simply the first one", () => {
      renderState(
        stateWith([
          attentionCard({
            card_id: "card-ask",
            title: "Ticket 3 is blocked on a decision",
            priority_score: 88,
            kind: "stage3_blocked_question",
            tier: "tier_1",
            // `panel-hub::web_api::stage3_question_card` folds `recommended_option` into the question.
            question:
              "Which insert path? (agent recommends `Bulk insert`; context: 12k rows in the fixture)",
            options: [
              { option_id: "single_insert", label: "Single insert", description: "one row at a time" },
              { option_id: "bulk_insert", label: "Bulk insert", description: "one statement" },
            ],
          }),
        ]),
      );

      expect(highlightedOptionId("card-ask")).toBe("bulk_insert");
      expect(within(cardElement("card-ask")).getAllByText("Recommended")).toHaveLength(1);
    });

    test("an empty inbox says so instead of rendering an empty list", () => {
      renderState(stateWith([]));

      expect(screen.queryByTestId("inbox-cards")).toBeNull();
      expect(screen.getByText(/nothing is waiting on you/i)).toBeTruthy();
    });
  });

  describe("Quick Batch", () => {
    /** Three homogeneous Tier 1 cards the Hub grouped into one batch. */
    function batchedCards(): AttentionCard[] {
      return ["card-a", "card-b", "card-c"].map((cardId, index) =>
        attentionCard({
          card_id: cardId,
          title: `Confirm ${cardId}`,
          kind: "stage3_blocked_question",
          tier: "tier_1",
          batch_group_id: "bg-1",
          priority_score: 90 - index,
          created_at_ms: NOW - 60_000,
        }),
      );
    }

    function batchedState(): PanelState {
      return stateWith(batchedCards(), {
        quickBatches: [
          quickBatch({
            batch_group_id: "bg-1",
            kind: "stage3_blocked_question",
            card_ids: ["card-a", "card-b", "card-c"],
          }),
        ],
      });
    }

    /** A Hub that resolves whatever the console sends. */
    function batchHub(): MockHub {
      return new MockHub().reply("POST", BATCH_PATH, {
        batch_group_id: "bg-1",
        resolved_card_ids: ["card-a", "card-c"],
        excluded_card_ids: ["card-b"],
      });
    }

    test("the hub's batch is surfaced in a banner with one toggle per member", () => {
      renderState(batchedState(), signedInClient(batchHub()));

      const banner = screen.getByTestId("quick-batch-bg-1");
      expect(within(banner).getAllByRole("checkbox")).toHaveLength(3);
      for (const label of ["Confirm card-a", "Confirm card-b", "Confirm card-c"]) {
        expect(within(banner).getByRole("checkbox", { name: new RegExp(label) })).toBeChecked();
      }
      expect(within(banner).getByRole("button", { name: "Approve Batch (3)" })).toBeEnabled();
    });

    test("deselecting one card approves only the remaining members", async () => {
      const user = userEvent.setup();
      const hub = batchHub();
      renderState(batchedState(), signedInClient(hub));

      const banner = screen.getByTestId("quick-batch-bg-1");
      await user.click(within(banner).getByRole("checkbox", { name: /Confirm card-b/ }));
      expect(within(banner).getByRole("checkbox", { name: /Confirm card-b/ })).not.toBeChecked();
      await user.click(within(banner).getByRole("button", { name: "Approve Batch (2)" }));

      await waitFor(() => expect(hub.requestsTo("POST", BATCH_PATH)).toHaveLength(1));
      const [request] = hub.requestsTo("POST", BATCH_PATH);
      expect(request?.credentials).toBe("same-origin");
      expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
      // The Hub's batch route resolves `card_ids` minus `exclude_card_ids`
      // (`panel-hub::web_api::resolve_batch`), so the deselected card is the one that is sent.
      expect(request?.body).toEqual({
        batch_group_id: "bg-1",
        chosen_option_id: "approve",
        exclude_card_ids: ["card-b"],
      });
      const excluded = (request?.body as { exclude_card_ids: string[] }).exclude_card_ids;
      expect(["card-a", "card-b", "card-c"].filter((id) => !excluded.includes(id))).toEqual([
        "card-a",
        "card-c",
      ]);
      expect(await screen.findByRole("status")).toHaveTextContent("Approved 2 cards");
    });

    test("a refused batch reports the Hub's reason and leaves every card open", async () => {
      const user = userEvent.setup();
      const hub = batchHub().fail(
        "POST",
        BATCH_PATH,
        409,
        "unknown_batch",
        "no open batch holds that group id",
      );
      renderState(batchedState(), signedInClient(hub));

      await user.click(screen.getByRole("button", { name: "Approve Batch (3)" }));

      expect(await screen.findByRole("alert")).toHaveTextContent("no open batch holds that group id");
      expect(feedTitles()).toEqual(["Confirm card-a", "Confirm card-b", "Confirm card-c"]);
      expect(screen.getByRole("button", { name: "Approve Batch (3)" })).toBeEnabled();
    });

    test("a group the Hub did not name is not batched, and a stale grouping says so", () => {
      const cards = batchedCards();
      renderState(
        stateWith(cards, {
          // `card-batch_group_id` is set on the cards, but membership is the Hub's answer.
          quickBatches: [],
          quickBatchesStale: true,
        }),
      );

      expect(screen.queryByTestId("quick-batch-bg-1")).toBeNull();
      expect(screen.getByRole("status")).toHaveTextContent(/may be out of date/i);
    });

    test("allows choosing a different shared option in Quick Batch and displays each card's question summary", async () => {
      const user = userEvent.setup();
      const cards = [
        attentionCard({
          card_id: "card-q1",
          title: "Confirm card-q1",
          question: "Apply migration to staging DB?",
          kind: "stage3_blocked_question",
          tier: "tier_1",
          batch_group_id: "bg-opt",
          priority_score: 80,
        }),
        attentionCard({
          card_id: "card-q2",
          title: "Confirm card-q2",
          question: "Apply migration to analytics DB?",
          kind: "stage3_blocked_question",
          tier: "tier_1",
          batch_group_id: "bg-opt",
          priority_score: 75,
        }),
      ];
      const hub = new MockHub().reply("POST", BATCH_PATH, {
        batch_group_id: "bg-opt",
        resolved_card_ids: ["card-q1", "card-q2"],
        excluded_card_ids: [],
      });
      renderState(
        stateWith(cards, {
          quickBatches: [
            quickBatch({
              batch_group_id: "bg-opt",
              kind: "stage3_blocked_question",
              card_ids: ["card-q1", "card-q2"],
            }),
          ],
        }),
        signedInClient(hub),
      );

      const banner = screen.getByTestId("quick-batch-bg-opt");
      expect(within(banner).getByTestId("quick-batch-summary-card-q1")).toHaveTextContent(
        "Apply migration to staging DB?",
      );
      expect(within(banner).getByTestId("quick-batch-summary-card-q2")).toHaveTextContent(
        "Apply migration to analytics DB?",
      );

      const optionSelect = within(banner).getByLabelText(/batch option/i);
      expect(optionSelect).toHaveValue("approve");
      await user.selectOptions(optionSelect, "reject");

      await user.click(within(banner).getByRole("button", { name: /apply “reject” \(2\)/i }));

      await waitFor(() => expect(hub.requestsTo("POST", BATCH_PATH)).toHaveLength(1));
      expect(hub.requestsTo("POST", BATCH_PATH)[0]?.body).toEqual({
        batch_group_id: "bg-opt",
        chosen_option_id: "reject",
        exclude_card_ids: [],
      });
      expect(await screen.findByRole("status")).toHaveTextContent("Applied “Reject” to 2 cards.");
    });
  });

  describe("Inspect navigation & relative age ticking", () => {
    test("renders Inspect button on brief/ticket-scoped cards and invokes onInspectCard with target pane", async () => {
      const user = userEvent.setup();
      const onInspectCard = vi.fn();
      const stage2 = attentionCard({
        card_id: "card-s2",
        project_id: "proj-alpha",
        brief_id: "brief-s2",
        kind: "stage2_spec_gate",
        priority_score: 90,
      });
      const stage3 = attentionCard({
        card_id: "card-s3",
        project_id: "proj-beta",
        brief_id: "brief-s3",
        ticket_id: "T4",
        kind: "stage3_blocked_question",
        priority_score: 80,
      });
      const unscoped = attentionCard({
        card_id: "card-unscoped",
        project_id: "proj-beta",
        brief_id: "",
        ticket_id: null,
        kind: "degraded_recovery",
        priority_score: 50,
      });

      render(
        <AttentionInbox
          state={stateWith([stage2, stage3, unscoped])}
          client={silentClient()}
          now={() => NOW}
          onInspectCard={onInspectCard}
        />,
      );

      await user.click(screen.getByTestId("inspect-card-card-s2"));
      expect(onInspectCard).toHaveBeenCalledWith("proj-alpha", "brief-s2", "specify");

      await user.click(screen.getByTestId("inspect-card-card-s3"));
      expect(onInspectCard).toHaveBeenCalledWith("proj-beta", "brief-s3", "implement");

      expect(screen.queryByTestId("inspect-card-card-unscoped")).toBeNull();
    });

    test("refreshes relative wait age labels every 30s and clears its interval on unmount", async () => {
      vi.useFakeTimers();
      const clearSpy = vi.spyOn(globalThis, "clearInterval");
      let currentNow = NOW;
      const card = attentionCard({
        card_id: "card-age",
        created_at_ms: NOW - 20_000,
      });

      const { unmount } = render(
        <AttentionInbox
          state={stateWith([card])}
          client={silentClient()}
          now={() => currentNow}
        />,
      );

      expect(cardElement("card-age")).toHaveTextContent("waiting 20 s");

      currentNow = NOW + 60_000;
      await act(async () => {
        vi.advanceTimersByTime(30_000);
      });
      expect(cardElement("card-age")).toHaveTextContent("waiting 1 min");

      unmount();
      expect(clearSpy).toHaveBeenCalled();
      clearSpy.mockRestore();
    });
  });

  describe("deciding a single card", () => {
    /** A Tier 2 gate: the Hub never batches one, so the card itself must be decidable. */
    function tier2Card(): AttentionCard {
      return attentionCard({
        card_id: "card-tier2",
        title: "Tier 2 approval: bash on Ticket 1",
        kind: "stage3_blocked_question",
        tier: "tier_2",
        priority_score: 70,
        options: [
          { option_id: "tier2_approve", label: "Allow", description: "run it once" },
          { option_id: "tier2_deny", label: "Refuse", description: "never run it" },
        ],
      });
    }

    /** The Hub's answer to one `resolveCard` call. */
    function resolveHub(cardId: string): MockHub {
      return new MockHub().reply("POST", resolvePath(cardId), {
        card_id: cardId,
        chosen_option_id: "tier2_approve",
        resolved_card_ids: [cardId],
        dispatched_ticket_ids: [],
      });
    }

    test("every option is a control, not a read-only list item", () => {
      renderState(stateWith([tier2Card()]), signedInClient(resolveHub("card-tier2")));

      const card = cardElement("card-tier2");
      expect(within(card).getByRole("button", { name: "Allow" })).toBeEnabled();
      expect(within(card).getByRole("button", { name: "Refuse" })).toBeEnabled();
      // The recommendation is still a hint on the option, not a default decision.
      expect(highlightedOptionId("card-tier2")).toBe("tier2_approve");
    });

    test("one click sends that option to the resolve route and the Hub's frame removes the card", async () => {
      const user = userEvent.setup();
      const card = tier2Card();
      const { hub, setCards } = liveHub([card]);
      hub.reply("POST", resolvePath(card.card_id), {
        card_id: card.card_id,
        chosen_option_id: "tier2_approve",
        resolved_card_ids: [card.card_id],
        dispatched_ticket_ids: [],
      });
      const { stream } = await liveInbox(hub);

      await user.click(within(cardElement(card.card_id)).getByRole("button", { name: "Allow" }));

      await waitFor(() =>
        expect(hub.requestsTo("POST", resolvePath(card.card_id))).toHaveLength(1),
      );
      const [request] = hub.requestsTo("POST", resolvePath(card.card_id));
      expect(request?.credentials).toBe("same-origin");
      expect(request?.headers[CSRF_HEADER.toLowerCase()]).toBe("csrf-1");
      // `web_api::resolution_for` takes the option the Commander chose and nothing invented.
      expect(request?.body).toEqual({ chosen_option_id: "tier2_approve" });
      expect(await screen.findByRole("status")).toHaveTextContent("Decided “Allow”.");

      // The card leaves on the Hub's own frame — the view never removes it optimistically.
      expect(screen.queryByText(/Tier 2 approval/)).not.toBeNull();
      setCards([]);
      stream().emit("attention_card_resolved", {
        type: "attention_card_resolved",
        data: {
          card_id: card.card_id,
          card_kind: "stage3_blocked_question",
          resolution: {
            card_id: card.card_id,
            chosen_option_id: "tier2_approve",
            note: "",
            open_question_answers: [],
            resolution_kind: "resolved",
            resolved_at_ms: NOW,
            resolved_by: "commander",
          },
        },
      });
      await waitFor(() => expect(screen.queryByText(/Tier 2 approval/)).toBeNull());
      expect(screen.getByText(/nothing is waiting on you/i)).toBeTruthy();
    });

    test("a refused decision surfaces the Hub's reason and leaves the card decidable", async () => {
      const user = userEvent.setup();
      const card = tier2Card();
      const hub = resolveHub(card.card_id).fail(
        "POST",
        resolvePath(card.card_id),
        409,
        "conflict",
        "attention card card-tier2 is not open",
      );
      renderState(stateWith([card]), signedInClient(hub));

      await user.click(within(cardElement(card.card_id)).getByRole("button", { name: "Refuse" }));

      expect(await screen.findByRole("alert")).toHaveTextContent("is not open");
      expect(within(cardElement(card.card_id)).getByRole("button", { name: "Refuse" })).toBeEnabled();
      expect(within(cardElement(card.card_id)).getByRole("button", { name: "Allow" })).toBeEnabled();
    });

    test("the option in flight shows its own pending state and blocks a second click", async () => {
      const user = userEvent.setup();
      const card = tier2Card();
      let release: (() => void) | undefined;
      const hub = new MockHub().route("POST", resolvePath(card.card_id), async () => {
        await new Promise<void>((resolve) => {
          release = resolve;
        });
        return {
          body: {
            card_id: card.card_id,
            chosen_option_id: "tier2_approve",
            resolved_card_ids: [card.card_id],
            dispatched_ticket_ids: [],
          },
        };
      });
      renderState(stateWith([card]), signedInClient(hub));

      await user.click(within(cardElement(card.card_id)).getByRole("button", { name: "Allow" }));

      const pending = await within(cardElement(card.card_id)).findByRole("button", {
        name: /deciding allow/i,
      });
      expect(pending).toBeDisabled();
      expect(within(cardElement(card.card_id)).getByRole("button", { name: "Refuse" })).toBeDisabled();
      release?.();
      await waitFor(() =>
        expect(within(cardElement(card.card_id)).getByRole("button", { name: "Allow" })).toBeEnabled(),
      );
    });
  });

  describe("live Superseded and Resolved frames", () => {
    test("a superseded card leaves the feed at once and the new round's card takes the top", async () => {
      const round1 = attentionCard({
        card_id: "card-92",
        title: "Stage 2 spec gate: round 1",
        priority_score: 92,
        tier: "tier_2",
        proposal_round: 1,
      });
      const mid = attentionCard({
        card_id: "card-60",
        title: "Ticket 2 is blocked",
        priority_score: 60,
        kind: "stage3_blocked_question",
      });
      const round2 = attentionCard({
        card_id: "card-95",
        title: "Stage 2 spec gate: round 2",
        priority_score: 95,
        tier: "tier_2",
        proposal_round: 2,
      });
      const { hub, setCards } = liveHub([round1, mid]);
      const { stream } = await liveInbox(hub);

      expect(feedTitles()).toEqual([
        "Stage 2 spec gate: round 1",
        "Ticket 2 is blocked",
      ]);

      // The Hub's post-supersede inbox, which the store re-reads for Quick Batch membership.
      setCards([round2, mid]);
      stream().emit("attention_card_superseded", {
        type: "attention_card_superseded",
        data: {
          card_id: "card-92",
          brief_id: "brief-1",
          proposal_round: 1,
          superseded_at_ms: NOW,
        },
      });
      stream().emit("attention_card_created", {
        type: "attention_card_created",
        data: { card: round2 },
      });

      await waitFor(() => expect(screen.queryByText("Stage 2 spec gate: round 1")).toBeNull());
      expect(feedTitles()).toEqual(["Stage 2 spec gate: round 2", "Ticket 2 is blocked"]);
      // No reload happened: the frame did it, and the store's healing read is what confirms it.
      expect(hub.requestsTo("GET", INBOX_PATH).length).toBeGreaterThanOrEqual(2);
    });

    test("a resolved card leaves the feed at once, and an emptied inbox says so", async () => {
      const card = attentionCard({
        card_id: "card-tier2",
        title: "Tier 2 approval: bash on Ticket 1",
        priority_score: 70,
        kind: "stage3_blocked_question",
        tier: "tier_2",
      });
      const { hub, setCards } = liveHub([card]);
      const { stream } = await liveInbox(hub);

      expect(feedTitles()).toEqual(["Tier 2 approval: bash on Ticket 1"]);

      setCards([]);
      stream().emit("attention_card_resolved", {
        type: "attention_card_resolved",
        data: {
          card_id: "card-tier2",
          card_kind: "stage3_blocked_question",
          resolution: {
            card_id: "card-tier2",
            chosen_option_id: "tier2_approve",
            note: "allow once",
            open_question_answers: [],
            resolution_kind: "resolved",
            resolved_at_ms: NOW,
            resolved_by: "commander",
          },
        },
      });

      await waitFor(() => expect(screen.queryByText(/Tier 2 approval/)).toBeNull());
      expect(screen.getByText(/nothing is waiting on you/i)).toBeTruthy();
    });
  });

  describe("the pure derivations", () => {
    test("formatWaitAge reads a card's age the way the console reads liveness", () => {
      expect(formatWaitAge(NOW, NOW)).toBe("waiting just now");
      expect(formatWaitAge(NOW - 20_000, NOW)).toBe("waiting 20 s");
      expect(formatWaitAge(NOW - 5 * 60_000, NOW)).toBe("waiting 5 min");
      expect(formatWaitAge(NOW - 3 * 3_600_000, NOW)).toBe("waiting 3 h");
      expect(formatWaitAge(NOW - 2 * 86_400_000, NOW)).toBe("waiting 2 d");
      // A clock skew must not render a negative age.
      expect(formatWaitAge(NOW + 60_000, NOW)).toBe("waiting just now");
    });

    test("unlockBadge pluralises the leverage a card carries", () => {
      expect(
        unlockBadge(
          attentionCard({
            priority: {
              business_priority: 0,
              downstream_blocked_count: 6,
              quick_win_speed: 1,
              stage_weight: 1,
              wait_age_ms: 0,
            },
          }),
        ),
      ).toBe("Unlocks 6 downstream tickets");
      expect(
        unlockBadge(
          attentionCard({
            priority: {
              business_priority: 0,
              downstream_blocked_count: 1,
              quick_win_speed: 1,
              stage_weight: 1,
              wait_age_ms: 0,
            },
          }),
        ),
      ).toBe("Unlocks 1 downstream ticket");
    });

    test("stageTag names every card kind the protocol offers", () => {
      expect(stageTag("stage2_spec_gate")).toBe("Stage 2 · Spec gate");
      expect(stageTag("pre_flight_dirty_tree")).toBe("Pre-flight · Dirty tree");
      expect(stageTag("stage3_blocked_question")).toBe("Stage 3 · Blocked question");
      expect(stageTag("stage4_sign_off")).toBe("Stage 4 · Sign-off");
      expect(stageTag("degraded_recovery")).toBe("Recovery · Degraded");
    });

    test("recommendedOption falls back to the Hub's order when the question names no option", () => {
      expect(recommendedOption(attentionCard())?.option_id).toBe("approve");
      expect(recommendedOption(attentionCard({ options: [] }))).toBeNull();
      // A named recommendation that matches no option is not a highlight.
      expect(
        recommendedOption(
          attentionCard({
            question: "Which one? (agent recommends `not an option`; context: none)",
          }),
        )?.option_id,
      ).toBe("approve");
    });

    test("quickBatchGroups joins the Hub's batch to the open cards it names", () => {
      const state = stateWith(
        [attentionCard({ card_id: "card-a" }), attentionCard({ card_id: "card-done", status: "resolved" })],
        {
          quickBatches: [
            quickBatch({ batch_group_id: "bg-1", card_ids: ["card-a", "card-done"] }),
            quickBatch({ batch_group_id: "bg-empty", card_ids: ["card-gone"] }),
          ],
        },
      );

      const groups = quickBatchGroups(state);
      expect(groups).toHaveLength(1);
      expect(groups[0]?.batchGroupId).toBe("bg-1");
      expect(groups[0]?.cards.map((card) => card.card_id)).toEqual(["card-a"]);
    });

    test("renders inline backtick code spans as <code> elements in card questions", () => {
      render(
        <AttentionInbox
          state={stateWith([
            attentionCard({
              card_id: "card-code",
              question: "Run `cargo test --workspace` before `git push`?",
            }),
          ])}
          client={new PanelClient({ fetch: new MockHub().fetch })}
          now={() => NOW}
        />,
      );

      const card = cardElement("card-code");
      const codes = Array.from(card.querySelectorAll("code")).map((el) => el.textContent);
      expect(codes).toEqual(["cargo test --workspace", "git push"]);
    });

    test("keyboard flow: j/k navigates, 1 resolves Tier 1, Tier 2 opens native <dialog> guard, Enter inspects, and input focus suppresses shortcuts", async () => {
      const user = userEvent.setup();
      const onInspectCard = vi.fn();
      const tier2 = attentionCard({
        card_id: "card-t2",
        tier: "tier_2",
        kind: "stage3_blocked_question",
        priority_score: 90,
        title: "Dangerous git push",
        project_id: "proj-1",
        brief_id: "brief-1",
        options: [
          { option_id: "tier2_approve", label: "Approve command", description: "allow" },
          { option_id: "tier2_deny", label: "Deny", description: "deny" },
        ],
      });
      const tier1 = attentionCard({
        card_id: "card-t1",
        tier: "tier_1",
        kind: "stage3_blocked_question",
        priority_score: 50,
        title: "Pick cache mode",
        project_id: "proj-1",
        brief_id: "brief-1",
        options: [
          { option_id: "lru", label: "LRU", description: "local" },
          { option_id: "none", label: "None", description: "disabled" },
        ],
      });
      const hub = new MockHub()
        .reply("POST", resolvePath("card-t2"), {
          card_id: "card-t2",
          chosen_option_id: "tier2_approve",
          resolved_card_ids: ["card-t2"],
          dispatched_ticket_ids: [],
        })
        .reply("POST", resolvePath("card-t1"), {
          card_id: "card-t1",
          chosen_option_id: "lru",
          resolved_card_ids: ["card-t1"],
          dispatched_ticket_ids: [],
        });

      render(
        <div>
          <input aria-label="Search filter" />
          <AttentionInbox
            state={stateWith([tier2, tier1])}
            client={new PanelClient({ fetch: hub.fetch })}
            now={() => NOW}
            onInspectCard={onInspectCard}
          />
        </div>,
      );

      // Focus inside <input> must suppress j/k/? shortcuts.
      const input = screen.getByLabelText("Search filter");
      input.focus();
      await user.keyboard("j");
      expect(cardElement("card-t2")).toHaveAttribute("data-keyboard-active", "false");

      // Blur input and press j -> activates first card (card-t2).
      input.blur();
      await user.keyboard("j");
      expect(cardElement("card-t2")).toHaveAttribute("data-keyboard-active", "true");

      // Enter triggers Inspect on active card.
      await user.keyboard("{Enter}");
      expect(onInspectCard).toHaveBeenCalledWith("proj-1", "brief-1", "implement");

      // Pressing "1" on Tier 2 NEVER submits silently; opens native <dialog> confirmation.
      await user.keyboard("1");
      expect(hub.requestsTo("POST", resolvePath("card-t2"))).toHaveLength(0);
      const confirmDialog = screen.getByTestId("tier2-keyboard-confirm");
      expect(confirmDialog.tagName).toBe("DIALOG");
      expect(confirmDialog.hasAttribute("open")).toBe(true);

      // Cancel does not POST.
      await user.click(within(confirmDialog).getByRole("button", { name: /^cancel$/i }));
      expect(hub.requestsTo("POST", resolvePath("card-t2"))).toHaveLength(0);

      // Re-trigger "1" and confirm -> POSTs resolve.
      await user.keyboard("1");
      await user.click(
        within(screen.getByTestId("tier2-keyboard-confirm")).getByRole("button", {
          name: /confirm approve command/i,
        }),
      );
      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("card-t2"))).toHaveLength(1));

      // Move down with j to Tier 1 card and press "1" -> resolves immediately without modal.
      await user.keyboard("j");
      expect(cardElement("card-t1")).toHaveAttribute("data-keyboard-active", "true");
      await user.keyboard("1");
      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("card-t1"))).toHaveLength(1));

      // Pressing "?" toggles the shortcut cheat-sheet popover.
      await user.keyboard("?");
      expect(screen.getByTestId("inbox-shortcuts-popover")).toBeVisible();
      await user.keyboard("?");
      expect(screen.getByTestId("inbox-shortcuts-popover")).not.toBeVisible();
    });
  });

  describe("pre_flight_dirty_tree cards", () => {
    test("renders PreFlightDirtyTree card with the 3 resolution options and submits chosen option", async () => {
      const user = userEvent.setup();
      const preflight = attentionCard({
        card_id: "card-preflight",
        kind: "pre_flight_dirty_tree",
        tier: "tier_2",
        title: "Pre-flight dirty tree on `panel/brief-1/integration`",
        question: "Uncommitted files found.\nDirty paths: src/main.rs, README.md",
        options: [
          {
            option_id: "commit_all",
            label: "Commit All Dirty Files",
            description: "Commit all uncommitted changes.",
          },
          {
            option_id: "stash_unrelated_and_commit_docs",
            label: "Stash Unrelated & Commit Docs",
            description: "Stash unrelated dirty files.",
          },
          {
            option_id: "retry_after_manual_cleanup",
            label: "Retry After Manual Cleanup",
            description: "Re-run clean-tree check.",
          },
        ],
      });
      const hub = new MockHub().reply("POST", resolvePath("card-preflight"), {
        card_id: "card-preflight",
        chosen_option_id: "stash_unrelated_and_commit_docs",
        resolved_card_ids: ["card-preflight"],
        dispatched_ticket_ids: [],
      });
      renderState(stateWith([preflight]), signedInClient(hub));

      const card = cardElement("card-preflight");
      expect(within(card).getByText("Pre-flight · Dirty tree")).toBeInTheDocument();
      expect(within(card).getByText(/Dirty paths: src\/main\.rs, README\.md/)).toBeInTheDocument();
      await user.click(
        within(card).getByRole("button", { name: "Stash Unrelated & Commit Docs" }),
      );

      await waitFor(() =>
        expect(hub.requestsTo("POST", resolvePath("card-preflight"))).toHaveLength(1),
      );
      expect(hub.requestsTo("POST", resolvePath("card-preflight"))[0]?.body).toEqual({
        chosen_option_id: "stash_unrelated_and_commit_docs",
      });
    });
  });

  describe("delete card", () => {
    test("confirms and deletes a card from the inbox", async () => {
      const user = userEvent.setup();
      const card = attentionCard({
        card_id: "card-delete-1",
        title: "Stale grill question",
      });
      const hub = new MockHub().reply("DELETE", "/api/v1/attention-inbox/card-delete-1", {
        card_id: "card-delete-1",
        deleted: true,
      });
      renderState(stateWith([card]), signedInClient(hub));

      await user.click(screen.getByTestId("delete-card-card-delete-1"));
      const dialog = screen.getByTestId("delete-card-confirm");
      expect(dialog).toBeInTheDocument();

      await user.click(within(dialog).getByRole("button", { name: "Delete" }));

      await waitFor(() =>
        expect(hub.requestsTo("DELETE", "/api/v1/attention-inbox/card-delete-1")).toHaveLength(1),
      );
      expect(await screen.findByRole("status")).toHaveTextContent(
        'Deleted "Stale grill question" from the Attention Inbox.',
      );
    });

    test("gate-card delete allows cancelling the owning requirement via cancel_brief=true", async () => {
      const user = userEvent.setup();
      const card = attentionCard({
        card_id: "card-gate-cancel",
        brief_id: "brief-1",
        kind: "stage2_spec_gate",
        title: "Freeze spec",
      });
      const hub = new MockHub().reply(
        "DELETE",
        "/api/v1/attention-inbox/card-gate-cancel?cancel_brief=true",
        {
          card_id: "card-gate-cancel",
          deleted: true,
        },
      );
      renderState(stateWith([card]), signedInClient(hub));

      await user.click(screen.getByTestId("delete-card-card-gate-cancel"));
      const dialog = screen.getByTestId("delete-card-confirm");
      await user.click(within(dialog).getByTestId("delete-card-cancel-brief"));

      await waitFor(() =>
        expect(
          hub.requestsTo("DELETE", "/api/v1/attention-inbox/card-gate-cancel?cancel_brief=true"),
        ).toHaveLength(1),
      );
      expect(await screen.findByRole("status")).toHaveTextContent(/cancelled/i);
    });
  });

  test("targetPaneForCard routes Stage 3 recovery cards to pipeline-dag", () => {
    const stage3Card = attentionCard({
      kind: "degraded_recovery",
      options: [
        { option_id: "stage3_cold_resume", label: "Cold Resume Stage 3", description: "" },
        { option_id: "cancel_brief", label: "Cancel Requirement", description: "" },
      ],
    });
    const stage2Card = attentionCard({
      kind: "degraded_recovery",
      options: [{ option_id: "retry_mcp", label: "Retry MCP", description: "" }],
    });
    expect(targetPaneForCard(stage3Card)).toBe("pipeline-dag");
    expect(targetPaneForCard(stage2Card)).toBe("spec-studio");
  });

  describe("project / brief chip and brief filtering (Ticket 06)", () => {
    test("renders project / brief chip for brief-scoped cards and project-only chip when brief_id is empty", () => {
      const project = projectResponse({ project_id: "p1", name: "ADeck Panel" });
      const brief = briefSummary({
        brief_id: "b1",
        project_id: "p1",
        requirement: requirementBrief({ brief_id: "b1", project_id: "p1", title: "Brief Workspace" }),
      });
      const briefCard = attentionCard({ card_id: "c1", project_id: "p1", brief_id: "b1" });
      const projectOnlyCard = attentionCard({
        card_id: "c2",
        project_id: "p1",
        brief_id: "",
        kind: "pre_flight_dirty_tree",
      });
      const unknownCard = attentionCard({ card_id: "c3", project_id: "p-missing", brief_id: "b-missing" });

      renderState(
        stateWith([briefCard, projectOnlyCard, unknownCard], {
          projectsById: { p1: project },
          briefsById: { b1: brief },
        }),
      );

      const chip1 = screen.getByTestId("card-brief-chip-c1");
      expect(chip1.tagName).toBe("BUTTON");
      expect(chip1).toHaveTextContent("ADeck Panel / Brief Workspace");
      expect(chip1).toHaveAttribute("title", "ADeck Panel / Brief Workspace");

      const chip2 = screen.getByTestId("card-brief-chip-c2");
      expect(chip2.tagName).toBe("SPAN");
      expect(chip2).toHaveTextContent("ADeck Panel");
      expect(chip2).toHaveAttribute("title", "ADeck Panel");

      const chip3 = screen.getByTestId("card-brief-chip-c3");
      expect(chip3.tagName).toBe("BUTTON");
      expect(chip3).toHaveTextContent("Unknown project / Unknown brief");
    });

    test("clicking a brief chip filters the feed via #/inbox?brief=X while preserving global priority order, and Clear filter restores all cards", async () => {
      const user = userEvent.setup();
      const project = projectResponse({ project_id: "p1", name: "ADeck Panel" });
      const b1 = briefSummary({
        brief_id: "b1",
        project_id: "p1",
        requirement: requirementBrief({ brief_id: "b1", project_id: "p1", title: "Alpha Brief" }),
      });
      const b2 = briefSummary({
        brief_id: "b2",
        project_id: "p1",
        requirement: requirementBrief({ brief_id: "b2", project_id: "p1", title: "Beta Brief" }),
      });
      const cards = [
        attentionCard({ card_id: "c1", project_id: "p1", brief_id: "b1", title: "B1 High", priority_score: 90 }),
        attentionCard({ card_id: "c2", project_id: "p1", brief_id: "b2", title: "B2 Mid", priority_score: 70 }),
        attentionCard({ card_id: "c3", project_id: "p1", brief_id: "b1", title: "B1 Low", priority_score: 50 }),
      ];

      renderState(
        stateWith(cards, {
          projectsById: { p1: project },
          briefsById: { b1, b2 },
        }),
      );

      expect(feedTitles()).toEqual(["B1 High", "B2 Mid", "B1 Low"]);

      await user.click(screen.getByTestId("card-brief-chip-c1"));
      expect(window.location.hash).toBe("#/inbox?brief=b1");
      expect(feedTitles()).toEqual(["B1 High", "B1 Low"]);
      expect(screen.getByTestId("inbox-brief-filter-bar")).toHaveTextContent("Showing cards for Alpha Brief");

      await user.click(screen.getByTestId("inbox-clear-filter"));
      expect(window.location.hash).toBe("#/inbox");
      expect(screen.queryByTestId("inbox-brief-filter-bar")).toBeNull();
      expect(feedTitles()).toEqual(["B1 High", "B2 Mid", "B1 Low"]);
    });

    test("QuickBatch under brief filter excludes all hidden cards from other briefs in the same batch_group_id", async () => {
      const user = userEvent.setup();
      const hub = new MockHub();
      hub.reply("POST", BATCH_PATH, {
        batch_group_id: "batch-cross",
        chosen_option_id: "approve",
        resolved_card_ids: ["c1"],
      });

      const cards = [
        attentionCard({ card_id: "c1", kind: "stage3_blocked_question", brief_id: "b1", title: "B1 Card 1", priority_score: 80 }),
        attentionCard({ card_id: "c2", kind: "stage3_blocked_question", brief_id: "b1", title: "B1 Card 2", priority_score: 70 }),
        attentionCard({ card_id: "c3", kind: "stage3_blocked_question", brief_id: "b2", title: "B2 Hidden Card", priority_score: 60 }),
      ];
      const batch = quickBatch({
        batch_group_id: "batch-cross",
        card_ids: ["c1", "c2", "c3"],
      });

      navigate({ kind: "inbox", filterBriefId: "b1" }, { replace: true });
      renderState(stateWith(cards, { quickBatches: [batch] }), signedInClient(hub));

      const batchBanner = screen.getByTestId("quick-batch-batch-cross");
      expect(within(batchBanner).getByText("B1 Card 1")).toBeInTheDocument();
      expect(within(batchBanner).getByText("B1 Card 2")).toBeInTheDocument();
      expect(within(batchBanner).queryByText("B2 Hidden Card")).toBeNull();

      // Uncheck c2 so only c1 is selected; c3 (hidden) + c2 (unchecked) must both be excluded.
      const checkboxes = within(batchBanner).getAllByRole("checkbox");
      expect(checkboxes).toHaveLength(2);
      await user.click(checkboxes[1]!);
      await user.click(within(batchBanner).getByRole("button", { name: /approve batch \(1\)/i }));

      await waitFor(() => expect(hub.requestsTo("POST", BATCH_PATH)).toHaveLength(1));
      const payload = hub.requestsTo("POST", BATCH_PATH)[0]?.body as {
        batch_group_id: string;
        chosen_option_id: string;
        exclude_card_ids: string[];
      };
      expect(payload.batch_group_id).toBe("batch-cross");
      expect(payload.chosen_option_id).toBe("approve");
      expect(payload.exclude_card_ids).toEqual(expect.arrayContaining(["c2", "c3"]));
      expect(payload.exclude_card_ids).toHaveLength(2);
    });

    test("long question and option description clamp by default and toggle with Show more / Show less", async () => {
      const user = userEvent.setup();
      const longQuestion = Array.from({ length: 8 }, (_, idx) => `Question line ${idx + 1}`).join("\n");
      const longDesc = Array.from({ length: 8 }, (_, idx) => `Option line ${idx + 1}`).join("\n");
      const card = attentionCard({
        card_id: "c-long",
        kind: "stage3_blocked_question",
        question: longQuestion,
        options: [
          { option_id: "opt1", label: "Option 1", description: longDesc },
        ],
      });

      renderState(stateWith([card]));

      const questionEl = screen.getByTestId("card-question-c-long");
      const questionToggle = screen.getByTestId("card-question-c-long-toggle");
      expect(questionEl.className).toContain("panel-md-expandable__body--collapsed");
      expect(questionToggle).toHaveTextContent("Show more");
      expect(questionToggle).toHaveAttribute("aria-expanded", "false");

      await user.click(questionToggle);
      expect(questionEl.className).not.toContain("panel-md-expandable__body--collapsed");
      expect(questionToggle).toHaveTextContent("Show less");
      expect(questionToggle).toHaveAttribute("aria-expanded", "true");

      await user.click(questionToggle);
      expect(questionEl.className).toContain("panel-md-expandable__body--collapsed");

      const descEl = screen.getByTestId("card-option-desc-c-long-opt1");
      const descToggle = screen.getByTestId("card-option-desc-c-long-opt1-toggle");
      expect(descEl.className).toContain("panel-md-expandable__body--collapsed");
      expect(descToggle).toHaveTextContent("Show more");

      await user.click(descToggle);
      expect(descEl.className).not.toContain("panel-md-expandable__body--collapsed");
      expect(descToggle).toHaveTextContent("Show less");
    });

    test("keyboard navigation (j/k, 1-9, Enter) operates on the filtered visible card list", async () => {
      const user = userEvent.setup();
      const hub = new MockHub();
      hub.reply("POST", resolvePath("c2"), {
        card_id: "c2",
        resolution: { chosen_option_id: "approve", resolved_at_ms: NOW },
        dispatched_ticket_ids: [],
      });
      const onInspectCard = vi.fn();

      const cards = [
        attentionCard({ card_id: "c1", project_id: "p1", brief_id: "b1", title: "Hidden B1", priority_score: 90 }),
        attentionCard({ card_id: "c2", project_id: "p1", brief_id: "b2", title: "Visible B2 First", priority_score: 70 }),
        attentionCard({ card_id: "c3", project_id: "p1", brief_id: "b2", title: "Visible B2 Second", priority_score: 50 }),
      ];

      navigate({ kind: "inbox", filterBriefId: "b2" }, { replace: true });
      render(
        <AttentionInbox
          state={stateWith(cards)}
          client={signedInClient(hub)}
          now={() => NOW}
          onInspectCard={onInspectCard}
        />,
      );

      // j moves to first visible card (c2), second j moves to c3, third j stays at c3
      await user.keyboard("j");
      expect(cardElement("c2")).toHaveAttribute("data-keyboard-active", "true");
      await user.keyboard("j");
      expect(cardElement("c3")).toHaveAttribute("data-keyboard-active", "true");
      await user.keyboard("j");
      expect(cardElement("c3")).toHaveAttribute("data-keyboard-active", "true");

      // Enter inspects active visible card c3
      await user.keyboard("{Enter}");
      expect(onInspectCard).toHaveBeenCalledWith("p1", "b2", "specify");

      // k moves back to c2, then 1 resolves c2
      await user.keyboard("k");
      expect(cardElement("c2")).toHaveAttribute("data-keyboard-active", "true");
      await user.keyboard("1");
      await waitFor(() => expect(hub.requestsTo("POST", resolvePath("c2"))).toHaveLength(1));
    });

    test("stage2_grill and stage2_spec_gate cards prevent blind one-click submission", async () => {
      const grillCard = attentionCard({
        card_id: "c-s2-grill",
        kind: "stage2_grill",
        question: "请确认并发策略？",
        options: [
          { option_id: "reply_grill", label: "发送回复", description: "继续" },
          { option_id: "wrap_up_grill", label: "确认收尾", description: "收尾" },
        ],
      });
      const gateCard = attentionCard({
        card_id: "c-s2-gate",
        kind: "stage2_spec_gate",
        question: "Spec 已生成",
        options: [
          { option_id: "approve_and_freeze", label: "确认冻结", description: "冻结" },
          { option_id: "return_to_grill", label: "退回修改", description: "退回" },
        ],
      });

      renderState(stateWith([grillCard, gateCard]));

      expect(screen.getByTestId("stage2-inbox-guard-c-s2-grill")).toBeInTheDocument();
      expect(screen.getByTestId("stage2-grill-reply-send-c-s2-grill")).toBeDisabled();
      expect(screen.queryByRole("button", { name: "确认收尾" })).toBeNull();

      expect(screen.getByTestId("stage2-inbox-guard-c-s2-gate")).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "确认冻结" })).toBeNull();
    });

    test("stage2_grill with structured Q1..Qn routes to Specify and hides single-box reply", () => {
      const multiQCard = attentionCard({
        card_id: "c-s2-multi",
        kind: "stage2_grill",
        question: [
          "❓ **Q1** - **Scope**: Keep in `panel-web`?",
          "❓ **Q2** - **Layout**: Dock on bottom?",
        ].join("\n"),
        options: [
          { option_id: "reply_grill", label: "Send Reply", description: "Continue" },
          { option_id: "wrap_up_grill", label: "Wrap Up", description: "Finish" },
        ],
      });

      const onInspectCard = vi.fn();
      render(
        <AttentionInbox
          state={stateWith([multiQCard])}
          client={silentClient()}
          now={() => NOW}
          onInspectCard={onInspectCard}
        />,
      );

      expect(screen.getByTestId("stage2-inbox-guard-c-s2-multi")).toHaveTextContent("2 questions");
      expect(screen.queryByTestId("stage2-grill-reply-input-c-s2-multi")).toBeNull();
      expect(screen.getByTestId("stage2-go-specify-c-s2-multi")).toHaveTextContent(
        "Answer in Specify",
      );
    });
  });
});
