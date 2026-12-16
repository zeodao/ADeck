import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { AttentionCard, PanelClient } from "../src/api/client";
import { emptyPanelData } from "../src/api/events";
import { CARD_OPTION_DISMISS_NOTICE } from "../src/api/hub_rest";
import type { PanelState } from "../src/api/sse_store";
import { Sidebar } from "../src/components/layout/Sidebar";
import { AttentionInbox } from "../src/views/AttentionInbox";
import { FleetMonitor } from "../src/views/FleetMonitor";

function unmanagedCard(overrides: Partial<AttentionCard>): AttentionCard {
  return {
    card_id: "card-unm-1",
    project_id: "anon:worker-1",
    brief_id: null,
    proposal_round: null,
    ticket_id: null,
    session_id: "unm-sess-1",
    agent_kind: "pi",
    session_cwd: "<HOME>/scratch-demo",
    session_label: "scratch-demo",
    answer_to: null,
    tier2_approval: null,
    kind: "unmanaged_notification",
    tier: "tier_1",
    status: "open",
    title: "Build done",
    question: "All targets compiled cleanly.",
    options: [
      {
        option_id: CARD_OPTION_DISMISS_NOTICE,
        label: "Dismiss",
        description: "Dismiss notice",
      },
    ],
    priority: {
      downstream_blocked_count: 0,
      stage_weight: 0.1,
      quick_win_speed: 0.2,
      business_priority: 0,
      wait_age_ms: 0,
    },
    priority_score: 2.0,
    batch_group_id: "batch_notice",
    created_at_ms: 1_732_000_000_000,
    resolved_at_ms: null,
    ...overrides,
  };
}

function makeState(cards: AttentionCard[]): PanelState {
  const base = emptyPanelData();
  const attentionCardsById: Record<string, AttentionCard> = {};
  for (const c of cards) attentionCardsById[c.card_id] = c;
  return {
    ...base,
    connection: "live",
    snapshotAtMs: null,
    quickBatchesStale: false,
    projectsById: {
      "anon:worker-1": {
        project_id: "anon:worker-1",
        name: "Anonymous Project",
        worker_id: "worker-1",
        current_stage: "discuss",
        baseline_commit_sha: null,
        baseline_facts: null,
        is_anonymous: true,
      },
    },
    attentionCardsById,
    quickBatches: [
      {
        batch_group_id: "batch_notice",
        project_id: "anon:worker-1",
        kind: "unmanaged_notification",
        card_ids: cards
          .filter((c) => c.kind === "unmanaged_notification")
          .map((c) => c.card_id),
      },
    ],
  };
}

describe("Unmanaged AttentionInbox, Anonymous Project & FleetMonitor", () => {
  afterEach(() => {
    window.location.hash = "";
  });

  it("renders brief-less unmanaged cards, filters by category, and inspects to #/fleet?session=...", async () => {
    const qCard = unmanagedCard({
      card_id: "card-q",
      kind: "unmanaged_human_question",
      agent_kind: "antigravity",
      title: "Antigravity asks",
      question: "Proceed with refactor?",
      priority_score: 20,
      batch_group_id: null,
      options: [
        { option_id: "yes", label: "Yes", description: "Proceed" },
        { option_id: "no", label: "No", description: "Stop" },
      ],
    });
    const nCard = unmanagedCard({
      card_id: "card-n",
      kind: "unmanaged_notification",
      agent_kind: "opencode",
      title: "OpenCode notice",
      priority_score: 2,
    });
    const state = makeState([qCard, nCard]);
    const client = {
      decideCard: vi.fn(),
      resolveBatch: vi.fn(),
      deleteCard: vi.fn(),
    } as unknown as PanelClient;

    render(<AttentionInbox state={state} client={client} now={() => 1_732_000_010_000} />);

    expect(screen.getByTestId("card-runtime-card-q")).toHaveTextContent("Antigravity");
    expect(screen.getByTestId("card-cwd-card-q")).toHaveTextContent("<HOME>/scratch-demo");
    expect(screen.getByTestId("card-label-card-q")).toHaveTextContent("scratch-demo");
    expect(screen.getByTestId("card-brief-chip-card-q")).toHaveTextContent("Anonymous Project");

    // Filter to Blocking Decisions -> hides notification card
    fireEvent.click(screen.getByTestId("inbox-category-blocking"));
    expect(screen.getByTestId("card-card-q")).toBeInTheDocument();
    expect(screen.queryByTestId("card-card-n")).not.toBeInTheDocument();

    // Filter to Alerts & Notices -> hides question card
    fireEvent.click(screen.getByTestId("inbox-category-alerts_and_notices"));
    expect(screen.queryByTestId("card-card-q")).not.toBeInTheDocument();
    expect(screen.getByTestId("card-card-n")).toBeInTheDocument();

    // Inspect brief-less card routes to #/fleet?session=unm-sess-1
    fireEvent.click(screen.getByTestId("inspect-card-card-n"));
    await waitFor(() => {
      expect(window.location.hash).toBe("#/fleet?session=unm-sess-1");
    });
  });

  it("Sidebar omits New Brief for Anonymous Project", () => {
    render(
      <Sidebar
        route={{ kind: "inbox", filterBriefId: null }}
        projects={[
          {
            project_id: "proj-1",
            name: "ADeck",
            worker_id: "worker-1",
            current_stage: "discuss",
            baseline_commit_sha: null,
            baseline_facts: null,
            is_anonymous: false,
          },
          {
            project_id: "anon:worker-1",
            name: "Anonymous Project",
            worker_id: "worker-1",
            current_stage: "discuss",
            baseline_commit_sha: null,
            baseline_facts: null,
            is_anonymous: true,
          },
        ]}
        briefs={[]}
        openCardsByBriefId={{}}
        openCardCount={0}
        hasTier2Open={false}
        activeSessionCount={1}
        collapsed={false}
        onToggleCollapse={() => {}}
        username="commander"
        onLogout={() => {}}
      />,
    );

    expect(screen.getByTestId("new-brief-link-proj-1")).toBeInTheDocument();
    expect(screen.queryByTestId("new-brief-link-anon:worker-1")).not.toBeInTheDocument();
  });

  it("FleetMonitor displays Idle state, runtime badge, session_label, and >=1h long-tool warning", () => {
    const nowMs = 1_732_004_000_000;
    const base = emptyPanelData();
    const state: PanelState = {
      ...base,
      connection: "live",
      snapshotAtMs: null,
      quickBatchesStale: false,
      agentFleetById: {
        "unm-1": {
          session_id: "unm-1",
          managed: false,
          agent_kind: "pi",
          state: "idle",
          active_tool: "cargo_test",
          tool_started_at_ms: nowMs - 3_700_000,
          cwd: "<HOME>/proj",
          session_label: "proj",
          reported_at_ms: nowMs - 5_000,
        },
      },
    };

    render(
      <FleetMonitor
        state={state}
        now={() => nowMs}
        highlightSessionId="unm-1"
      />,
    );

    expect(screen.getByTestId("session-unm-1")).toHaveAttribute("data-highlighted", "true");
    expect(screen.getByTestId("session-runtime-unm-1")).toHaveTextContent("pi");
    expect(screen.getByTestId("session-label-unm-1")).toHaveTextContent("proj");
    expect(screen.getByTestId("session-tool-elapsed-unm-1")).toHaveTextContent("(>1h)");
  });

  it("renders multi-line idle message, inline pi reply composer, read-only opencode card, and dismiss_notice QuickBatch", async () => {
    const user = userEvent.setup();
    const resolveCard = vi.fn(async () => ({
      card_id: "card-pi",
      chosen_option_id: "reply_unmanaged_pi",
      resolved_card_ids: ["card-pi"],
      dispatched_ticket_ids: [],
    }));
    const resolveBatch = vi.fn(async () => ({
      batch_group_id: "batch-idle",
      resolved_card_ids: ["card-pi", "card-pi-2"],
      excluded_card_ids: [],
    }));

    const base = emptyPanelData();
    const state: PanelState = {
      ...base,
      connection: "live",
      snapshotAtMs: 1_732_000_010_000,
      quickBatchesStale: false,
      projectsById: {
        "anon:w1": {
          project_id: "anon:w1",
          name: "Anonymous Project (w1)",
          is_anonymous: true,
          worker_id: "w1",
          current_stage: "discuss",
          baseline_commit_sha: null,
          baseline_facts: null,
        },
      },
      attentionCardsById: {
        "card-pi": unmanagedCard({
          card_id: "card-pi",
          kind: "unmanaged_interactive_idle",
          agent_kind: "pi",
          session_id: "pi-1",
          question: "Line 1\nLine 2\nShould I apply plan A?",
          options: [
            { option_id: "reply_unmanaged_pi", label: "Reply & Continue", description: "" },
            { option_id: "dismiss_notice", label: "Dismiss", description: "" },
          ],
        }),
        "card-pi-2": unmanagedCard({
          card_id: "card-pi-2",
          kind: "unmanaged_interactive_idle",
          agent_kind: "pi",
          session_id: "pi-2",
          question: "Second idle pi",
          options: [
            { option_id: "reply_unmanaged_pi", label: "Reply & Continue", description: "" },
            { option_id: "dismiss_notice", label: "Dismiss", description: "" },
          ],
        }),
        "card-oc": unmanagedCard({
          card_id: "card-oc",
          kind: "unmanaged_interactive_idle",
          agent_kind: "opencode",
          session_id: "oc-1",
          question: "OpenCode idle",
          options: [{ option_id: "dismiss_notice", label: "Dismiss", description: "" }],
        }),
      },
      quickBatches: [
        {
          batch_group_id: "batch-idle",
          project_id: "anon:w1",
          kind: "unmanaged_interactive_idle",
          card_ids: ["card-pi", "card-pi-2"],
        },
      ],
    };

    const client = { resolveCard, resolveBatch } as unknown as PanelClient;
    render(<AttentionInbox state={state} client={client} now={() => 1_732_000_010_000} />);

    // Markdown formatting is rendered via .panel-md.
    const questionEl = screen.getByTestId("card-question-card-pi");
    expect(questionEl.querySelector(".panel-md")).not.toBeNull();

    // pi card has inline reply composer; opencode card does not.
    const input = screen.getByTestId("unmanaged-pi-reply-input-card-pi");
    expect(screen.queryByTestId("unmanaged-pi-reply-input-card-oc")).not.toBeInTheDocument();

    await user.type(input, "Proceed with plan A");
    await user.click(screen.getByTestId("unmanaged-pi-reply-send-card-pi"));
    expect(resolveCard).toHaveBeenCalledWith("card-pi", {
      chosen_option_id: "reply_unmanaged_pi",
      note: "Proceed with plan A",
    });

    // QuickBatch defaults to dismiss_notice (never reply_unmanaged_pi).
    const batchCard = screen.getByTestId("quick-batch-batch-idle");
    await user.click(within(batchCard).getByRole("button", { name: /apply/i }));
    expect(resolveBatch).toHaveBeenCalledWith(
      expect.objectContaining({
        batch_group_id: "batch-idle",
        chosen_option_id: "dismiss_notice",
      }),
    );
  });
});
