import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import type { AttentionCard, PanelClient } from "../src/api/client";
import {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_RETURN_TO_GRILL,
  type Stage2SpecSnapshot,
} from "../src/api/hub_rest";
import { SpecSnapshotGatePanel } from "../src/components/workspace/SpecSnapshotGatePanel";
import { setLocale } from "../src/i18n";

function makeSnapshot(): Stage2SpecSnapshot {
  return {
    brief_id: "brief-1",
    head_commit_sha: "deadbeef",
    proposal_round: 1,
    spec_path: ".scratch/feat/spec.md",
    spec_markdown: "# Feature Spec\n\n- **Item 1**\n- `code()`",
    integration_branch: "panel/feat-integ",
    domain_doc_commit_sha: "abc1234567890",
    domain_doc_diff: [
      "diff --git a/GLOSSARY.md b/GLOSSARY.md",
      "--- a/GLOSSARY.md",
      "+++ b/GLOSSARY.md",
      "@@ -1,2 +1,3 @@",
      " # Glossary",
      "+- NewTerm: definition",
    ].join("\n"),
    tickets: [
      {
        number: "01",
        slug: "foundation",
        path: ".scratch/feat/issues/01-foundation.md",
        title: "Foundation",
        status: "ready-for-agent",
        blocked_by: [],
        markdown: "## Ticket 01\n\nBuild **foundation**.",
      },
      {
        number: "02",
        slug: "integration",
        path: ".scratch/feat/issues/02-integration.md",
        title: "Integration",
        status: "ready-for-agent",
        blocked_by: ["01"],
        markdown: "## Ticket 02\n\nWire integration.",
      },
    ],
  };
}

function makeGateCard(): AttentionCard {
  return {
    card_id: "card-gate-1",
    project_id: "proj-1",
    brief_id: "brief-1",
    kind: "stage2_spec_gate",
    tier: "tier_2",
    priority: {
      business_priority: 1,
      downstream_blocked_count: 2,
      quick_win_speed: 1,
      stage_weight: 2,
      wait_age_ms: 0,
    },
    priority_score: 95,
    status: "open",
    title: "Approve Spec",
    question: "Review spec snapshot",
    created_at_ms: 1_700_000_000_000,
    options: [
      { option_id: CARD_OPTION_APPROVE_AND_FREEZE, label: "Approve", description: "" },
      { option_id: CARD_OPTION_RETURN_TO_GRILL, label: "Return", description: "" },
    ],
  };
}

describe("SpecSnapshotGatePanel", () => {
  beforeEach(() => {
    setLocale("en");
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  test("renders jump nav, formatted Markdown spec, expand-all tickets, unified diff, and floating decision dock", async () => {
    const user = userEvent.setup();
    const client = {
      resolveCard: vi.fn().mockResolvedValue({}),
    } as unknown as PanelClient;

    render(
      <SpecSnapshotGatePanel
        client={client}
        projectId="proj-1"
        briefId="brief-1"
        snapshot={makeSnapshot()}
        chatTurns={[
          {
            turn_index: 1,
            role: "assistant",
            content: "**Turn 1** summary",
            created_at_ms: 1_700_000_000_000,
          },
        ]}
        gate={makeGateCard()}
        onDecided={vi.fn()}
      />,
    );

    // Jump nav present
    const jumpNav = screen.getByTestId("snapshot-jump-nav");
    expect(jumpNav).toHaveTextContent("Specification");
    expect(jumpNav).toHaveTextContent("Tickets (2)");
    expect(jumpNav).toHaveTextContent("Domain Docs Diff");
    expect(jumpNav).toHaveTextContent("Conversation (1)");

    // Spec markdown rendered via MarkdownContent
    const specContainer = screen.getByTestId("snapshot-spec-markdown");
    expect(specContainer.querySelector("h1")).toHaveTextContent("Feature Spec");
    expect(specContainer.querySelector("code")).toHaveTextContent("code()");

    // UnifiedDiffView rendered
    const diffView = screen.getByTestId("snapshot-unified-diff");
    expect(diffView).toHaveTextContent("+1 additions");

    // Expand all / collapse all tickets
    const toggleAllBtn = screen.getByTestId("snapshot-tickets-toggle-all");
    await user.click(toggleAllBtn);
    expect(screen.getByTestId("snapshot-ticket-01")).toHaveTextContent("Build foundation.");
    expect(screen.getByTestId("snapshot-ticket-02")).toHaveTextContent("Wire integration.");

    await user.click(toggleAllBtn);
    expect(screen.getByTestId("snapshot-ticket-01")).not.toHaveTextContent("Build foundation.");

    // Minimize and expand decision dock
    await user.click(screen.getByTestId("snapshot-decision-dock-toggle"));
    expect(screen.queryByTestId("approve-and-freeze-btn")).toBeNull();
    await user.click(screen.getByTestId("snapshot-decision-dock-toggle"));
    expect(screen.getByTestId("approve-and-freeze-btn")).toBeInTheDocument();

    // Return to grill form validation
    await user.click(screen.getByTestId("toggle-return-to-grill-btn"));
    const submitReturn = screen.getByTestId("submit-return-to-grill-btn");
    expect(submitReturn).toBeDisabled();
    await user.type(screen.getByTestId("return-to-grill-input"), "Add more tests");
    expect(submitReturn).toBeEnabled();
    await user.click(submitReturn);

    await waitFor(() => {
      expect(client.resolveCard).toHaveBeenCalledWith("card-gate-1", {
        chosen_option_id: CARD_OPTION_RETURN_TO_GRILL,
        note: "Add more tests",
      });
    });
  });
});
