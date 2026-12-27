import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { emptyPanelData } from "../src/api/events";
import type { PanelClient } from "../src/api/client";
import type { PanelState } from "../src/api/sse_store";
import {
  CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
  CARD_OPTION_RETRY_WORKTREE_CLEANUP,
} from "../src/api/hub_rest";
import { Stage1Form } from "../src/components/workspace/Stage1Form";
import { setLocale } from "../src/i18n";
import { AttentionInbox } from "../src/views/AttentionInbox";
import { attentionCard } from "./support/fixtures";

describe("worktree_cleanup_failed AttentionInbox card", () => {
  afterEach(() => {
    cleanup();
    setLocale("en");
  });

  it("renders in the notice deck even when the brief is archived/absent and submits retry or dismiss via drawer", async () => {
    const resolveCard = vi.fn().mockResolvedValue({});
    const client = { resolveCard } as unknown as PanelClient;

    const cleanupCard = attentionCard({
      card_id: "card-wt-cleanup-1",
      project_id: "proj-1",
      brief_id: "brief-archived-99",
      tier: "tier_1",
      kind: "worktree_cleanup_failed",
      question:
        "Worktree cleanup failed for brief-archived-99\nFailed paths:\n- <WORKTREES_DIR>/proj-1/brief-archived-99-integration.stale-123\nReason: Permission denied (os error 13)",
      options: [
        {
          option_id: CARD_OPTION_RETRY_WORKTREE_CLEANUP,
          label: "Retry Cleanup",
          description: "Retry removing residual worktree paths and branches.",
        },
        {
          option_id: CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
          label: "Dismiss",
          description: "Acknowledge and dismiss this alert.",
        },
      ],
    });

    const state: PanelState = {
      ...emptyPanelData(),
      connection: "live",
      snapshotAtMs: 10_000,
      projectsById: {
        "proj-1": {
          project_id: "proj-1",
          name: "Panel Repo",
          worker_id: "w-1",
          default_target_branch: "main",
          current_stage: "discuss",
          baseline_commit_sha: null,
          is_anonymous: false,
          baseline_facts: null,
        },
      },
      // Brief is intentionally absent from active briefsById to simulate archived state.
      briefsById: {},
      attentionCardsById: {
        [cleanupCard.card_id]: cleanupCard,
      },
    };

    render(<AttentionInbox state={state} client={client} now={() => 10_000} />);

    // Rendered inside the notice deck without crashing and NEVER counted as a pure dismissable notice.
    expect(screen.getByTestId("action-deck-notice")).toBeTruthy();
    expect(screen.queryByTestId("dismiss-all-notices-btn")).toBeNull();
    expect(screen.getByTestId("deck-card-card-wt-cleanup-1")).toBeTruthy();
    expect(screen.getByTestId("card-brief-chip-card-wt-cleanup-1")).toHaveTextContent(
      "brief-archived-99",
    );
    expect(screen.getByTestId("worktree-cleanup-detail-card-wt-cleanup-1")).toHaveTextContent(
      "Permission denied (os error 13)",
    );

    // Primary button opens DeckContextDrawer with both options (never blind-fires options[0]).
    fireEvent.click(screen.getByTestId("primary-action-card-wt-cleanup-1"));
    expect(resolveCard).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId(`drawer-option-${CARD_OPTION_RETRY_WORKTREE_CLEANUP}`));
    await waitFor(() => {
      expect(resolveCard).toHaveBeenCalledWith("card-wt-cleanup-1", {
        chosen_option_id: CARD_OPTION_RETRY_WORKTREE_CLEANUP,
      });
    });

    fireEvent.click(screen.getByTestId("primary-action-card-wt-cleanup-1"));
    fireEvent.click(screen.getByTestId(`drawer-option-${CARD_OPTION_DISMISS_WORKTREE_CLEANUP}`));
    await waitFor(() => {
      expect(resolveCard).toHaveBeenCalledWith("card-wt-cleanup-1", {
        chosen_option_id: CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
      });
    });
  });
});

describe("Project health inspection worktree_hygiene rendering", () => {
  afterEach(() => {
    cleanup();
    setLocale("en");
  });

  it("renders worktree_hygiene finding with localized title, path, and multiline detail", () => {
    const client = {} as unknown as PanelClient;
    render(
      <Stage1Form
        client={client}
        projectId="proj-1"
        now={() => 10_000}
        onFrozen={() => {}}
        facts={{
          project_id: "proj-1",
          scanned_at_ms: 1000,
          head_commit_sha: "abc1234",
          tech_stack: ["rust"],
          module_topology: [],
          build_and_test_cmds: [],
          health_findings: [
            {
              code: "worktree_hygiene",
              severity: "warning",
              summary: "2 residual worktrees and 1 dangling branch detected",
              path: "<WORKTREES_DIR>/proj-1",
              detail: "prunable: old-1\nstale: brief-x-integration.stale-1\nbranch: refs/heads/panel/brief-x/integration",
            },
          ],
        }}
      />,
    );

    const item = screen.getByTestId("health-finding-worktree_hygiene");
    expect(item).toHaveTextContent("Worktree & Branch Hygiene");
    expect(item).toHaveTextContent("2 residual worktrees and 1 dangling branch detected");
    expect(item).toHaveTextContent("<WORKTREES_DIR>/proj-1");
    expect(item).toHaveTextContent("stale: brief-x-integration.stale-1");
  });
});
