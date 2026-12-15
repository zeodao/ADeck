import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test } from "vitest";

import { PanelClient } from "../src/api/client";
import { GrillLedgerPanel } from "../src/components/spec";
import { RoundTimeline, SpecifyTab } from "../src/components/workspace";
import { setLocale } from "../src/i18n";
import {
  briefSummary,
  comparisonReport,
  roundResponse,
} from "./support/fixtures";
import { MockHub } from "./support/mock_transport";

afterEach(() => {
  localStorage.clear();
  window.location.hash = "";
  setLocale("en");
  cleanup();
});

describe("RoundTimeline & GrillLedgerPanel (D-BW5, D-BW6)", () => {
  test("renders 3-round timeline with outcomes and decisions, and navigates on click", async () => {
    const user = userEvent.setup();
    const hub = new MockHub().reply("GET", "/api/v1/briefs/brief-1/rounds", {
      rounds: [
        {
          round: 1,
          head_commit_sha: "abcdef1234567",
          grill_rounds: 2,
          qa_count: 3,
          has_comparison_report: true,
          outcome: "superseded",
          decision: "reject_and_re_explore",
        },
        {
          round: 2,
          head_commit_sha: "1234567abcdef",
          grill_rounds: 1,
          qa_count: 4,
          has_comparison_report: true,
          outcome: "superseded",
          decision: "refine_mcp_solution",
        },
        {
          round: 3,
          head_commit_sha: "9998887776665",
          grill_rounds: 1,
          qa_count: 5,
          has_comparison_report: true,
          outcome: "frozen",
          decision: "approve_and_freeze",
        },
      ],
    });
    const client = new PanelClient({ fetch: hub.fetch });

    render(
      <RoundTimeline
        client={client}
        projectId="project-1"
        briefId="brief-1"
        activeRound={3}
        viewingRound={null}
        substate="spec_frozen"
        briefStage="implement"
      />,
    );

    const timeline = await screen.findByTestId("round-timeline");
    expect(timeline).toBeTruthy();
    expect(screen.getByTestId("round-node-1").textContent).toContain("Superseded");
    expect(screen.getByTestId("round-node-1").textContent).toContain("Rejected & re-explored");
    expect(screen.getByTestId("round-node-2").textContent).toContain("Refined MCP solution");
    expect(screen.getByTestId("round-node-3").textContent).toContain("Frozen");
    expect(screen.getByTestId("round-node-3").getAttribute("aria-current")).toBe("step");

    await user.click(screen.getByTestId("round-node-1"));
    expect(window.location.hash).toBe("#/p/project-1/b/brief-1/specify?round=1");
  });

  test("collapses to a compact single line when only 1 round exists", async () => {
    const hub = new MockHub().reply("GET", "/api/v1/briefs/brief-1/rounds", {
      rounds: [
        {
          round: 1,
          head_commit_sha: "abcdef1234567",
          grill_rounds: 1,
          qa_count: 2,
          has_comparison_report: false,
          outcome: "cancelled",
          decision: null,
        },
      ],
    });
    const client = new PanelClient({ fetch: hub.fetch });

    render(
      <RoundTimeline
        client={client}
        projectId="project-1"
        briefId="brief-1"
        activeRound={1}
        viewingRound={null}
        substate="worker_exploring"
        briefStage="cancelled"
      />,
    );

    const compact = await screen.findByTestId("round-timeline-compact");
    expect(compact.textContent).toContain("Round 1");
    expect(compact.textContent).toContain("Cancelled");
    expect(screen.queryByTestId("round-timeline")).toBeNull();
  });

  test("SpecifyTab viewing historical round renders read-only ReportPanel without decision controls", async () => {
    const user = userEvent.setup();
    const hub = new MockHub()
      .reply("GET", "/api/v1/briefs/brief-1/rounds", {
        rounds: [
          {
            round: 1,
            head_commit_sha: "aaaa111",
            grill_rounds: 1,
            qa_count: 1,
            has_comparison_report: true,
            outcome: "superseded",
            decision: "reject_and_re_explore",
          },
          {
            round: 2,
            head_commit_sha: "bbbb222",
            grill_rounds: 1,
            qa_count: 1,
            has_comparison_report: false,
            outcome: "in_flight",
            decision: null,
          },
        ],
      })
      .reply(
        "GET",
        "/api/v1/briefs/brief-1/rounds/1",
        roundResponse({ round: 1, comparison_report: comparisonReport() }),
      );
    const client = new PanelClient({ fetch: hub.fetch });

    render(
      <SpecifyTab
        client={client}
        projectId="project-1"
        brief={briefSummary({ active_round: 2, stage2_substate: "worker_exploring" })}
        round={roundResponse({ round: 2, comparison_report: null })}
        cards={[]}
        specQueries={[]}
        viewingRound={1}
        hideCancelBrief
      />,
    );

    await waitFor(() => expect(screen.getByTestId("historical-round-banner")).toBeTruthy());
    await waitFor(() => expect(screen.getByTestId("report-panel")).toBeTruthy());
    expect(screen.queryByTestId("sticky-decision-bar")).toBeNull();

    await user.click(screen.getByTestId("return-active-round-btn"));
    expect(window.location.hash).toBe("#/p/project-1/b/brief-1/specify");
  });

  test("GrillLedgerPanel groups by grill_round, highlights options, marks custom answers, and renders EmptyState when empty", () => {
    const { rerender } = render(
      <GrillLedgerPanel
        defaultOpen
        ledger={{
          exposed_files: [],
          commander_notes: [],
          qa_history: [
            {
              grill_round: 1,
              question_id: "q-1",
              question: "Auth mode?",
              options: ["Cookie", "Bearer"],
              answer: "Cookie",
            },
            {
              grill_round: 2,
              question_id: "q-2",
              question: "Cache TTL?",
              options: ["60s", "300s"],
              answer: "120s custom",
            },
          ],
        }}
      />,
    );

    const group2 = screen.getByTestId("grill-round-group-2") as HTMLDetailsElement;
    const group1 = screen.getByTestId("grill-round-group-1") as HTMLDetailsElement;
    expect(group2.open).toBe(true);
    expect(group1.open).toBe(false);
    expect(group2.compareDocumentPosition(group1) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(screen.getByTestId("grill-custom-badge")).toBeTruthy();

    rerender(
      <GrillLedgerPanel
        defaultOpen
        ledger={{ exposed_files: [], commander_notes: [], qa_history: [] }}
      />,
    );
    expect(screen.getByTestId("grill-ledger-empty")).toBeTruthy();
  });
});
