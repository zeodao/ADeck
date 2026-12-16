import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import type { AttentionCard, PanelClient } from "../src/api/client";
import {
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_WRAP_UP_GRILL,
  type BriefSummary,
  type RoundResponse,
} from "../src/api/hub_rest";
import { GrillReviewPanel } from "../src/components/workspace/GrillReviewPanel";
import { SpecifyTab } from "../src/components/workspace/SpecifyTab";
import { setLocale } from "../src/i18n";

function makeBrief(overrides: Partial<BriefSummary> = {}): BriefSummary {
  return {
    brief_id: "brief-grill-1",
    project_id: "proj-1",
    requirement: {
      brief_id: "brief-grill-1",
      project_id: "proj-1",
      created_at_ms: 1_700_000_000_000,
      fast_track: false,
      title: "Grill UX Upgrade",
      goal: "Upgrade **Stage 2** reading and per-question replies.",
      target_modules: ["packages/panel-web"],
      constraints: ["Pure frontend only"],
    },
    fast_track: false,
    stage2_substate: "wait_grill_answer",
    active_round: 1,
    stage: "specify",
    ...overrides,
  };
}

function makeGrillCard(): AttentionCard {
  return {
    card_id: "card-grill-1",
    project_id: "proj-1",
    brief_id: "brief-grill-1",
    kind: "stage2_grill",
    tier: "tier_1",
    priority: {
      business_priority: 1,
      downstream_blocked_count: 1,
      quick_win_speed: 1,
      stage_weight: 1,
      wait_age_ms: 0,
    },
    priority_score: 90,
    status: "open",
    title: "Grill Q&A",
    question: "Please answer Q1 and Q2",
    created_at_ms: 1_700_000_000_000,
    options: [
      { option_id: CARD_OPTION_REPLY_GRILL, label: "Reply", description: "" },
      { option_id: CARD_OPTION_WRAP_UP_GRILL, label: "Wrap Up", description: "" },
    ],
  };
}

function makeRoundWithQuestions(): RoundResponse {
  return {
    round: 1,
    head_commit_sha: null,
    has_worker_proposal: false,
    mcp_task_id: null,
    has_mcp_proposal: false,
    comparison_report: null,
    grill_round: 2,
    chat_turns: [
      {
        turn_index: 1,
        role: "assistant",
        content: "Initial scan complete.",
        created_at_ms: 1_700_000_000_000,
      },
      {
        turn_index: 2,
        role: "commander",
        content: "Proceed with deep dive.",
        created_at_ms: 1_700_000_060_000,
      },
      {
        turn_index: 3,
        role: "assistant",
        content: [
          "### Repo Findings",
          "",
          "Checked `tokens.css`.",
          "",
          "❓ **Q1** - **Scope Boundary**: Keep changes in `panel-web` only?",
          "",
          "> ➡️ **Recommendation**: Yes, keep `panel-protocol` untouched.",
          "",
          "❓ **Q2** - **Mobile Layout**: How should the dock behave on mobile?",
          "",
          "➡️ Position above the 4-tab bar.",
        ].join("\n"),
        created_at_ms: 1_700_000_120_000,
      },
    ],
  };
}

function makeMockClient(): PanelClient {
  return {
    resolveCard: vi.fn().mockResolvedValue({}),
    listRounds: vi.fn().mockResolvedValue({ rounds: [] }),
    getRound: vi.fn(),
  } as unknown as PanelClient;
}

describe("GrillReviewPanel & SpecifyTab brief peek", () => {
  beforeEach(() => {
    setLocale("en");
    localStorage.clear();
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  test("auto-collapses history turns when > 2 and allows toggling all turns", async () => {
    const user = userEvent.setup();
    const client = makeMockClient();

    render(
      <GrillReviewPanel
        client={client}
        brief={makeBrief()}
        round={makeRoundWithQuestions()}
        activeRound={1}
        substate="wait_grill_answer"
        card={makeGrillCard()}
        onDecided={vi.fn()}
      />,
    );

    // Turn 1 is collapsed, Turn 2 (preceding commander) and Turn 3 (latest assistant) are expanded
    expect(screen.getByTestId("grill-turn-toggle-1")).toHaveAttribute("aria-expanded", "false");
    expect(screen.getByTestId("grill-turn-toggle-2")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("grill-turn-toggle-3")).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("grill-turn-time-3")).toBeInTheDocument();

    await user.click(screen.getByTestId("grill-toggle-all-turns"));
    expect(screen.getByTestId("grill-turn-toggle-1")).toHaveAttribute("aria-expanded", "true");
  });

  test("enforces all-questions gate, supports adopt/rediscuss/fill-all, preview, and submits assembled markdown", async () => {
    const user = userEvent.setup();
    const client = makeMockClient();
    const onDecided = vi.fn();

    render(
      <GrillReviewPanel
        client={client}
        brief={makeBrief()}
        round={makeRoundWithQuestions()}
        activeRound={1}
        substate="wait_grill_answer"
        card={makeGrillCard()}
        onDecided={onDecided}
      />,
    );

    const sendBtn = screen.getByTestId("grill-send-reply-btn");
    const wrapBtn = screen.getByTestId("grill-wrap-up-btn");
    const freeformBtn = screen.getByTestId("grill-toggle-freeform-btn");

    // Gate blocks submit & freeform while Q1 & Q2 are unanswered
    expect(sendBtn).toBeDisabled();
    expect(wrapBtn).toBeDisabled();
    expect(freeformBtn).toBeDisabled();
    expect(screen.getByTestId("grill-unanswered-hint")).toHaveTextContent("Q1, Q2");

    // Adopt Q1 recommendation and append extra constraint
    await user.click(screen.getByTestId("grill-adopt-rec-Q1"));
    expect(screen.getByTestId("grill-question-input-Q1")).toHaveValue(
      "Yes, keep panel-protocol untouched.",
    );
    expect(sendBtn).toBeDisabled();

    // Fill remaining (Q2) with recommendation
    await user.click(screen.getByTestId("grill-fill-recommendations-btn"));
    expect(screen.getByTestId("grill-question-input-Q2")).toHaveValue(
      "Position above the 4-tab bar.",
    );

    // Gate unlocks
    expect(sendBtn).toBeEnabled();
    expect(wrapBtn).toBeEnabled();
    expect(freeformBtn).toBeEnabled();

    // Toggle assembled preview
    await user.click(screen.getByTestId("grill-preview-toggle-btn"));
    const preview = screen.getByTestId("grill-assembled-preview");
    expect(preview).toHaveTextContent("Q1");
    expect(preview).toHaveTextContent("Q2");
    expect(preview).not.toHaveTextContent("Scope Boundary");
    expect(preview).not.toHaveTextContent("Mobile Layout");

    // Submit reply
    await user.click(sendBtn);
    await waitFor(() => {
      expect(client.resolveCard).toHaveBeenCalledWith("card-grill-1", {
        chosen_option_id: CARD_OPTION_REPLY_GRILL,
        note: [
          "### Q1",
          "Yes, keep panel-protocol untouched.",
          "",
          "### Q2",
          "Position above the 4-tab bar.",
        ].join("\n"),
      });
    });
    expect(onDecided).toHaveBeenCalledWith({ round: 1, substate: "worker_exploring" });
  });

  test("keeps dock visible during worker_exploring for pre-writing and persists draft across remount", async () => {
    const user = userEvent.setup();
    const client = makeMockClient();

    const { unmount } = render(
      <GrillReviewPanel
        client={client}
        brief={makeBrief({ stage2_substate: "worker_exploring" })}
        round={makeRoundWithQuestions()}
        activeRound={1}
        substate="worker_exploring"
        card={null}
        onDecided={vi.fn()}
      />,
    );

    const input = screen.getByTestId("grill-reply-input");
    await user.type(input, "Pre-written constraint");
    expect(screen.getByTestId("grill-send-reply-btn")).toBeDisabled();

    unmount();

    render(
      <GrillReviewPanel
        client={client}
        brief={makeBrief()}
        round={makeRoundWithQuestions()}
        activeRound={1}
        substate="wait_grill_answer"
        card={makeGrillCard()}
        onDecided={vi.fn()}
      />,
    );

    expect(screen.getByTestId("grill-reply-input")).toHaveValue("Pre-written constraint");
  });

  test("opens wrap-up ConfirmDialog and submits assembled note on confirm", async () => {
    const user = userEvent.setup();
    const client = makeMockClient();

    render(
      <GrillReviewPanel
        client={client}
        brief={makeBrief()}
        round={makeRoundWithQuestions()}
        activeRound={1}
        substate="wait_grill_answer"
        card={makeGrillCard()}
        onDecided={vi.fn()}
      />,
    );

    await user.click(screen.getByTestId("grill-fill-recommendations-btn"));
    await user.click(screen.getByTestId("grill-wrap-up-btn"));

    expect(screen.getByTestId("grill-wrap-up-confirm")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Confirm Wrap Up" }));

    await waitFor(() => {
      expect(client.resolveCard).toHaveBeenCalledWith(
        "card-grill-1",
        expect.objectContaining({
          chosen_option_id: CARD_OPTION_WRAP_UP_GRILL,
          note: expect.stringContaining("### Q1"),
        }),
      );
    });
  });

  test("SpecifyTab renders collapsible RequirementBrief peek card", () => {
    const client = makeMockClient();
    render(
      <SpecifyTab
        client={client}
        brief={makeBrief()}
        round={makeRoundWithQuestions()}
        cards={[makeGrillCard()]}
        specQueries={[]}
      />,
    );

    const peek = screen.getByTestId("specify-brief-peek");
    expect(peek).toBeInTheDocument();
    expect(peek).toHaveTextContent("packages/panel-web");
    expect(peek).toHaveTextContent("Pure frontend only");
  });
});
