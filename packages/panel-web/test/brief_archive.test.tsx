import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { applyEvent, emptyPanelData, parseFrame } from "../src/api/events";
import type { BriefSummary } from "../src/api/hub_rest";
import { Sidebar } from "../src/components/layout/Sidebar";
import { isBriefArchivable } from "../src/lib/brief_archive";

function makeBrief(overrides: Partial<BriefSummary> = {}): BriefSummary {
  return {
    brief_id: "brief-1",
    project_id: "proj-1",
    requirement: {
      brief_id: "brief-1",
      project_id: "proj-1",
      title: "Archive test brief",
      goal: "Test archiving",
      target_modules: [],
      constraints: [],
      fast_track: false,
      created_at_ms: 1000,
    },
    fast_track: false,
    stage2_substate: "spec_frozen",
    active_round: 1,
    stage: "cancelled",
    ...overrides,
  };
}

describe("isBriefArchivable", () => {
  it("allows any unarchived brief regardless of stage, open cards, or running ledger", () => {
    expect(isBriefArchivable(makeBrief({ stage: "cancelled" }), 0)).toBe(true);
    expect(isBriefArchivable(makeBrief({ stage: "discuss" }), 0)).toBe(true);
    expect(isBriefArchivable(makeBrief({ stage: "accept" }), 0)).toBe(true);
    expect(
      isBriefArchivable(makeBrief({ stage: "specify", stage2_substate: "failed_degraded" }), 0),
    ).toBe(true);
    expect(isBriefArchivable(makeBrief({ stage: "cancelled" }), 1)).toBe(true);
    expect(
      isBriefArchivable(makeBrief({ stage: "specify", stage2_substate: "worker_exploring" }), 0),
    ).toBe(true);
    expect(
      isBriefArchivable(makeBrief({ stage: "specify", stage2_substate: "mcp_solving" }), 0),
    ).toBe(true);
    expect(
      isBriefArchivable(makeBrief({ stage: "specify", stage2_substate: "worker_comparing" }), 0),
    ).toBe(true);
    expect(isBriefArchivable(makeBrief({ stage: "implement" }), 0, null)).toBe(true);
    expect(
      isBriefArchivable(makeBrief({ stage: "implement" }), 0, {
        brief_id: "brief-1",
        state: "running",
        integration_branch: "panel/brief-1/integration",
        tickets: [],
        active_summary: "",
        notes_excerpt: "",
        updated_at_ms: 2000,
      }),
    ).toBe(true);
  });

  it("rejects briefs that are already archived", () => {
    expect(isBriefArchivable(makeBrief({ archived_at_ms: 12345 }), 0)).toBe(false);
    expect(isBriefArchivable(makeBrief({ stage: "cancelled", archived_at_ms: 99999 }), 0)).toBe(
      false,
    );
  });
});

describe("brief_archived SSE event", () => {
  it("parses brief_archived, removes the brief from active briefsById, and retains it in archivedBriefsById", () => {
    const brief = makeBrief();
    const initial = {
      ...emptyPanelData(),
      briefsById: { [brief.brief_id]: brief },
    };
    const parsed = parseFrame(
      "brief_archived",
      JSON.stringify({
        type: "brief_archived",
        data: { project_id: "proj-1", brief_id: "brief-1", archived_at_ms: 5000 },
      }),
    );
    expect(parsed).not.toBeNull();
    const next = applyEvent(initial, parsed!);
    expect(next.briefsById["brief-1"]).toBeUndefined();
    expect(next.archivedBriefsById?.["brief-1"]?.archived_at_ms).toBe(5000);
  });
});

describe("Sidebar brief archive action", () => {
  afterEach(() => {
    cleanup();
  });

  it("shows archive button for unarchived active and stopped briefs, hides for archived, and explains worktree reclamation", async () => {
    const onArchiveBrief = vi.fn().mockResolvedValue(undefined);
    const stoppedBrief = makeBrief({ brief_id: "brief-stopped", stage: "cancelled" });
    const busyBrief = makeBrief({
      brief_id: "brief-busy",
      stage: "specify",
      stage2_substate: "worker_exploring",
    });
    const archivedBrief = makeBrief({
      brief_id: "brief-archived",
      stage: "accept",
      archived_at_ms: 10000,
    });

    render(
      <Sidebar
        route={{ kind: "inbox", filterBriefId: null }}
        projects={[
          {
            project_id: "proj-1",
            name: "Panel",
            worker_id: "w-1",
            default_target_branch: "main",
            current_stage: "discuss",
            baseline_commit_sha: null,
            is_anonymous: false,
            baseline_facts: null,
          },
        ]}
        briefs={[stoppedBrief, busyBrief, archivedBrief]}
        openCardsByBriefId={{}}
        openCardCount={0}
        hasTier2Open={false}
        activeSessionCount={0}
        collapsed={false}
        onToggleCollapse={() => {}}
        username="admin"
        onLogout={() => {}}
        onArchiveBrief={onArchiveBrief}
      />,
    );

    const archiveBtn = screen.getByTestId("archive-brief-brief-stopped");
    expect(screen.getByTestId("archive-brief-brief-busy")).toBeTruthy();
    expect(screen.queryByTestId("archive-brief-brief-archived")).toBeNull();

    fireEvent.click(archiveBtn);
    expect(screen.getByText(/reclaimed|回收/)).toBeTruthy();
    const confirmBtn = screen.getByRole("button", { name: /Confirm Archive|确认归档/ });
    fireEvent.click(confirmBtn);

    await waitFor(() => {
      expect(onArchiveBrief).toHaveBeenCalledWith(stoppedBrief);
    });
  });
});
