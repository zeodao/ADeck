import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../src/App";
import { PanelClient } from "../src/api/client";
import { applyEvent, emptyPanelData, parseFrame } from "../src/api/events";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_STAGE4_REJECT_AND_REWORK,
  type BriefSummary,
  type Stage2SpecSnapshot,
} from "../src/api/hub_rest";
import { SseStore } from "../src/api/sse_store";
import { Sidebar } from "../src/components/layout/Sidebar";
import { GrillReviewPanel } from "../src/components/workspace/GrillReviewPanel";
import { ReportPanel } from "../src/components/workspace/ReportPanel";
import { SpecifyTab } from "../src/components/workspace/SpecifyTab";
import { SpecSnapshotGatePanel } from "../src/components/workspace/SpecSnapshotGatePanel";
import { setLocale } from "../src/i18n";
import { archivedOutcomeKey, isBriefArchivable } from "../src/lib/brief_archive";
import { BriefWorkspace } from "../src/views/BriefWorkspace";
import {
  acceptanceBundle,
  agentSession,
  attentionCard,
  briefDetail,
  comparisonReport,
  projectResponse,
  roundResponse,
  ticketResponse,
} from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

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
  it("parses brief_archived, removes the brief from active briefsById, retains it in archivedBriefsById, and preserves historical projections", () => {
    const brief = makeBrief();
    const round = roundResponse({ round: 1 });
    const ledger = {
      brief_id: brief.brief_id,
      state: "complete" as const,
      integration_branch: "panel/brief-1/integration",
      tickets: [{ ticket_id: "01", status: "done" }],
      active_summary: "done",
      notes_excerpt: "notes",
      updated_at_ms: 4000,
    };
    const tickets = { "01": ticketResponse({ ticket_id: "01", status: "succeeded" }) };
    const queries = [
      {
        query_id: "sq-1",
        brief_id: brief.brief_id,
        question: "Q?",
        answer: "A.",
        answered_at_ms: 4_100,
      },
    ];
    const initial = {
      ...emptyPanelData(),
      briefsById: { [brief.brief_id]: brief },
      roundsByBriefId: { [brief.brief_id]: round },
      implementFlowLedgersByBriefId: { [brief.brief_id]: ledger },
      ticketsByBriefId: { [brief.brief_id]: tickets },
      specQueriesByBriefId: { [brief.brief_id]: queries },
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
    expect(next.roundsByBriefId["brief-1"]).toBe(round);
    expect(next.implementFlowLedgersByBriefId["brief-1"]).toBe(ledger);
    expect(next.ticketsByBriefId["brief-1"]).toBe(tickets);
    expect(next.specQueriesByBriefId["brief-1"]).toBe(queries);
  });
});

describe("on-demand archived brief loading and read-only workspace", () => {
  afterEach(() => {
    localStorage.clear();
    window.location.hash = "";
    setLocale("en");
    cleanup();
  });

  async function liveStore(hub: MockHub): Promise<{ store: SseStore; client: PanelClient }> {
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
    await store.connect();
    return { store, client };
  }

  it("fetches ?include_archived=true on demand when showArchived is enabled in App", async () => {
    const activeBrief = makeBrief({ brief_id: "brief-active", stage: "specify" });
    const archivedBrief = makeBrief({
      brief_id: "brief-old",
      stage: "accept",
      archived_at_ms: 1_700_000_000_000,
      accepted_at_ms: 1_700_000_000_000,
      requirement: {
        ...activeBrief.requirement,
        brief_id: "brief-old",
        title: "Old Archived Feature",
      },
    });
    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const hub = new MockHub()
      .reply("GET", "/api/v1/auth/session", {
        user_id: "user-1",
        username: "commander",
        csrf_token: "csrf-1",
        expires_at_ms: 1_700_000_000_000,
      })
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [project])
      .reply("GET", "/api/v1/projects/proj-1", { project, briefs: [activeBrief] })
      .reply("GET", "/api/v1/briefs/brief-active", briefDetail({ brief: activeBrief }))
      .reply("GET", "/api/v1/projects/proj-1/briefs?include_archived=true", [
        activeBrief,
        archivedBrief,
      ])
      .reply("GET", "/api/v1/briefs/brief-old", briefDetail({ brief: archivedBrief }))
      .reply("GET", "/api/v1/briefs/brief-old/acceptance-bundle", {
        brief_id: "brief-old",
        bundle: acceptanceBundle({ brief_id: "brief-old", project_id: "proj-1" }),
      })
      .reply("GET", "/api/v1/sessions", { sessions: [] })
      .reply("GET", "/api/v1/admin/worker-tokens", { workers: [] });

    window.location.hash = "#/p/proj-1/b/brief-active/specify";
    const client = new PanelClient({ fetch: hub.fetch });
    const streams = new MockEventSourceFactory();
    const timers = new FakeTimers();
    const store = new SseStore({
      client,
      createEventSource: (url) => streams.create(url),
      setTimeout: timers.setTimeout,
      clearTimeout: timers.clearTimeout,
      now: () => 10_000,
    });

    render(<App client={client} store={store} now={() => 10_000} />);
    await waitFor(() => expect(store.getState().connection).toBe("live"));
    expect(hub.requestsTo("GET", "/api/v1/projects/proj-1/briefs?include_archived=true")).toHaveLength(
      0,
    );

    const checkbox = await screen.findByTestId("workspace-show-archived");
    fireEvent.click(checkbox);

    await waitFor(() => {
      expect(
        hub.requestsTo("GET", "/api/v1/projects/proj-1/briefs?include_archived=true"),
      ).toHaveLength(1);
    });
    const switcher = screen.getByTestId("workspace-brief-switcher");
    await waitFor(() => {
      expect(within(switcher).getByText(/Old Archived Feature/)).toBeTruthy();
    });
  });

  it("renders archived BriefWorkspace with read-only banner, visible history, and disabled write controls across tabs", async () => {
    const archivedBrief = makeBrief({
      brief_id: "brief-arch",
      stage: "accept",
      archived_at_ms: 1_700_000_000_000,
      accepted_at_ms: 1_700_000_000_000,
    });
    const bundle = acceptanceBundle({ brief_id: "brief-arch", project_id: "proj-1" });
    const signOffCard = attentionCard({
      card_id: "card-s4",
      project_id: "proj-1",
      brief_id: "brief-arch",
      kind: "stage4_sign_off",
      options: [
        { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "merge" },
        { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Tag", description: "tag" },
        { option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK, label: "Rework", description: "rework" },
      ],
    });
    const ledger = {
      brief_id: "brief-arch",
      state: "complete" as const,
      integration_branch: "panel/brief-arch/integration",
      tickets: [{ ticket_id: "01", status: "done", title: "Ship it" }],
      active_summary: "All tickets completed",
      notes_excerpt: "Final notes",
      updated_at_ms: 9_000,
    };
    const queries = [
      {
        query_id: "sq-hist-1",
        brief_id: "brief-arch",
        question: "What changed?",
        answer: "Everything is read-only now.",
        answered_at_ms: 9_100,
      },
    ];
    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", {
        cards: [signOffCard],
        batches: [],
        generated_at_ms: 10,
      })
      .reply("GET", "/api/v1/projects", [project])
      .reply("GET", "/api/v1/projects/proj-1", { project, briefs: [] })
      .reply(
        "GET",
        "/api/v1/briefs/brief-arch",
        briefDetail({
          brief: archivedBrief,
          round: roundResponse({ round: 1 }),
          tickets: [ticketResponse({ ticket_id: "01", status: "succeeded" })],
          implement_flow_ledger: ledger,
          spec_queries: queries,
        }),
      )
      .reply("GET", "/api/v1/briefs/brief-arch/rounds", { rounds: [] })
      .reply("GET", "/api/v1/sessions", {
        sessions: [agentSession({ session_id: "sess-1", managed: true })],
      });

    const { store, client } = await liveStore(hub);
    await store.loadBriefDetail("brief-arch");

    // 1. Specify tab: banner + disabled header buttons + readable historical spec query + disabled form
    const { rerender } = render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="proj-1"
        briefId="brief-arch"
        stage="specify"
        bundle={bundle}
      />,
    );

    const banner = await screen.findByTestId("workspace-brief-archived-banner");
    expect(banner).toHaveTextContent(/Accepted \(Archived\)/);
    expect(banner).toHaveTextContent(/read-only/i);
    expect(screen.getByTestId("workspace-brief-archived-time").textContent).not.toBe("");
    expect(screen.getByTestId("workspace-archive-brief-btn")).toBeDisabled();
    expect(screen.getByTestId("workspace-cancel-brief-btn")).toBeDisabled();

    fireEvent.click(screen.getByTestId("toggle-spec-query"));
    const drawer = screen.getByTestId("spec-query-drawer");
    expect(within(drawer).getByTestId("spec-query-item-sq-hist-1")).toHaveTextContent(
      "Everything is read-only now.",
    );
    expect(within(drawer).getByRole("textbox")).toBeDisabled();

    // 2. Implement tab: ledger visible, session feedback & abort disabled
    rerender(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="proj-1"
        briefId="brief-arch"
        stage="implement"
        bundle={bundle}
      />,
    );
    expect(screen.getByTestId("implement-flow-ledger")).toHaveTextContent("All tickets completed");
    const sessionControls = screen.getByTestId("implement-flow-session-controls");
    expect(within(sessionControls).getByRole("textbox")).toBeDisabled();
    for (const btn of within(sessionControls).getAllByRole("button")) {
      expect(btn).toBeDisabled();
    }

    // 3. Accept tab: bundle visible, Stage 4 controls disabled
    rerender(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="proj-1"
        briefId="brief-arch"
        stage="accept"
        bundle={bundle}
      />,
    );
    expect(screen.getByTestId("stage4-readonly-notice")).toBeTruthy();
    expect(screen.getByLabelText(/Target branch/i)).toBeDisabled();
    expect(screen.getByTestId("stage4-rework-button")).toBeDisabled();
  });

  it("renders Merged vs Accepted (Tagged) outcomes in en and zh-CN", async () => {
    const mergedBrief = makeBrief({
      brief_id: "brief-merged",
      stage: "accept",
      archived_at_ms: 1_700_000_000_000,
      accepted_at_ms: 1_700_000_000_000,
      accepted_mode: "local_merge",
    });
    const taggedBrief = makeBrief({
      brief_id: "brief-tagged",
      stage: "accept",
      archived_at_ms: 1_700_000_000_000,
      accepted_at_ms: 1_700_000_000_000,
      accepted_mode: "tag_archive",
    });
    expect(archivedOutcomeKey(mergedBrief)).toBe("workspace.archived.outcomeMerged");
    expect(archivedOutcomeKey(taggedBrief)).toBe("workspace.archived.outcomeAcceptedTagged");
    expect(
      archivedOutcomeKey(
        makeBrief({ archived_at_ms: 1000, accepted_at_ms: 1000, accepted_mode: null }),
      ),
    ).toBe("workspace.archived.outcomeAccepted");
    expect(archivedOutcomeKey(makeBrief({ archived_at_ms: 1000 }))).toBe(
      "workspace.archived.outcomeClosed",
    );

    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [project])
      .reply("GET", "/api/v1/projects/proj-1", { project, briefs: [] })
      .reply("GET", "/api/v1/briefs/brief-merged", briefDetail({ brief: mergedBrief }))
      .reply("GET", "/api/v1/briefs/brief-tagged", briefDetail({ brief: taggedBrief }))
      .reply("GET", "/api/v1/sessions", { sessions: [] });

    const { store, client } = await liveStore(hub);
    await store.loadBriefDetail("brief-merged");
    await store.loadBriefDetail("brief-tagged");

    const { rerender } = render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="proj-1"
        briefId="brief-merged"
        stage="discuss"
        bundle={null}
      />,
    );
    expect(screen.getByTestId("workspace-brief-archived-outcome")).toHaveTextContent("Merged");

    setLocale("zh-CN");
    await waitFor(() => {
      expect(screen.getByTestId("workspace-brief-archived-outcome")).toHaveTextContent("已合并");
    });

    setLocale("en");
    rerender(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="proj-1"
        briefId="brief-tagged"
        stage="discuss"
        bundle={null}
      />,
    );
    await waitFor(() => {
      expect(screen.getByTestId("workspace-brief-archived-outcome")).toHaveTextContent(
        "Accepted (Tagged)",
      );
    });

    setLocale("zh-CN");
    await waitFor(() => {
      expect(screen.getByTestId("workspace-brief-archived-outcome")).toHaveTextContent(
        "已打标归档",
      );
    });
  });

  it("keeps Stage 2 GrillReviewPanel, ReportPanel, and SpecSnapshotGatePanel controls rendered, disabled, and dimmed when archived", () => {
    const client = new PanelClient({ fetch: new MockHub().fetch });
    const archivedBrief = makeBrief({
      brief_id: "brief-s2-arch",
      stage: "specify",
      stage2_substate: "wait_grill_answer",
      archived_at_ms: 1_700_000_000_000,
    });
    const snapshot: Stage2SpecSnapshot = {
      brief_id: "brief-s2-arch",
      head_commit_sha: "deadbeef",
      proposal_round: 1,
      spec_path: ".scratch/feat/spec.md",
      spec_markdown: "# Spec",
      integration_branch: "panel/feat-integ",
      tickets: [],
    };

    const { unmount: unmountGrill } = render(
      <GrillReviewPanel
        client={client}
        brief={archivedBrief}
        round={roundResponse({ round: 1 })}
        activeRound={1}
        substate="wait_grill_answer"
        card={null}
        onDecided={vi.fn()}
        readOnly
        archived
      />,
    );
    const grillComposer = screen.getByTestId("grill-composer");
    expect(grillComposer.querySelector('[aria-disabled="true"]')).toBeTruthy();
    expect(grillComposer.innerHTML).toContain("opacity-50");
    expect(screen.getByTestId("grill-reply-input")).toBeDisabled();
    expect(screen.getByTestId("grill-reply-input")).toHaveAttribute("aria-disabled", "true");
    expect(screen.getByTestId("grill-send-reply-btn")).toBeDisabled();
    expect(screen.getByTestId("grill-send-reply-btn")).toHaveAttribute("aria-disabled", "true");
    expect(screen.getByTestId("grill-wrap-up-btn")).toBeDisabled();
    expect(screen.getByTestId("grill-wrap-up-btn")).toHaveAttribute("aria-disabled", "true");
    unmountGrill();

    const { unmount: unmountReport } = render(
      <ReportPanel
        client={client}
        report={comparisonReport()}
        round={1}
        gate={null}
        onDecided={vi.fn()}
        readOnly
        archived
      />,
    );
    const decisionBar = screen.getByTestId("sticky-decision-bar");
    expect(decisionBar).toHaveAttribute("aria-disabled", "true");
    expect(decisionBar.className).toContain("opacity-50");
    expect(decisionBar.className).toContain("cursor-not-allowed");
    expect(within(decisionBar).getByRole("textbox")).toBeDisabled();
    for (const btn of within(decisionBar).getAllByRole("button")) {
      expect(btn).toBeDisabled();
      expect(btn).toHaveAttribute("aria-disabled", "true");
    }
    unmountReport();

    render(
      <SpecSnapshotGatePanel
        client={client}
        projectId="proj-1"
        briefId="brief-s2-arch"
        snapshot={snapshot}
        chatTurns={[]}
        gate={null}
        onDecided={vi.fn()}
        readOnly
        archived
      />,
    );
    const snapshotBar = screen.getByTestId("snapshot-decision-bar");
    expect(snapshotBar.querySelector('[aria-disabled="true"]')).toBeTruthy();
    expect(snapshotBar.innerHTML).toContain("opacity-50");
    expect(screen.getByTestId("approve-and-freeze-btn")).toBeDisabled();
    expect(screen.getByTestId("approve-and-freeze-btn")).toHaveAttribute("aria-disabled", "true");
    expect(screen.getByTestId("toggle-return-to-grill-btn")).toBeDisabled();
    expect(screen.getByTestId("toggle-return-to-grill-btn")).toHaveAttribute("aria-disabled", "true");
  });

  it("disables standalone SpecifyTab CancelBriefButton and keeps GrillReviewPanel freeform toggle inactive when archived", () => {
    const client = new PanelClient({ fetch: new MockHub().fetch });
    const archivedBrief = makeBrief({
      brief_id: "brief-s2-standalone",
      stage: "specify",
      stage2_substate: "wait_grill_answer",
      archived_at_ms: 1_700_000_000_000,
    });
    const roundWithQuestions = roundResponse({
      round: 1,
      chat_turns: [
        {
          turn_index: 1,
          role: "assistant",
          content: "### Q1: Scope\nKeep scope minimal?\n\n**Recommended:** Yes.",
          created_at_ms: 1_700_000_000_000,
        },
      ],
    });

    render(
      <SpecifyTab
        client={client}
        projectId="proj-1"
        brief={archivedBrief}
        round={roundWithQuestions}
        cards={[]}
        specQueries={[]}
      />,
    );

    const cancelBtn = screen.getByTestId("cancel-brief-btn");
    expect(cancelBtn).toBeDisabled();
    expect(cancelBtn.className).toContain("opacity-50");
    // Structured question controls (including freeform toggle) are not mounted when archived.
    expect(screen.queryByTestId("grill-toggle-freeform-btn")).toBeNull();
    expect(screen.queryByTestId("grill-unanswered-hint")).toBeNull();
    expect(screen.getByTestId("grill-reply-input")).toBeDisabled();
    expect(screen.getByTestId("grill-send-reply-btn")).toBeDisabled();
    expect(screen.getByTestId("grill-wrap-up-btn")).toBeDisabled();

    fireEvent.click(screen.getByTestId("toggle-spec-query"));
    const drawer = screen.getByTestId("spec-query-drawer");
    expect(within(drawer).getByRole("textbox")).toBeDisabled();
  });

  it("transitions in-place to read-only archived mode when archived from BriefWorkspace without navigating away", async () => {
    const activeBrief = makeBrief({ brief_id: "brief-live", stage: "specify" });
    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [project])
      .reply("GET", "/api/v1/projects/proj-1", { project, briefs: [activeBrief] })
      .reply(
        "GET",
        "/api/v1/briefs/brief-live",
        briefDetail({
          brief: activeBrief,
          round: roundResponse({ round: 1 }),
          spec_queries: [
            {
              query_id: "sq-keep",
              brief_id: "brief-live",
              question: "Keep?",
              answer: "Yes!",
              answered_at_ms: 9_200,
            },
          ],
        }),
      )
      .reply("POST", "/api/v1/briefs/brief-live/archive", {
        brief_id: "brief-live",
        archived_at_ms: 1_700_000_000_500,
      })
      .reply("GET", "/api/v1/sessions", { sessions: [] });

    window.location.hash = "#/p/proj-1/b/brief-live/specify";
    const { store, client } = await liveStore(hub);

    render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="proj-1"
        briefId="brief-live"
        stage="specify"
        bundle={null}
      />,
    );

    fireEvent.click(screen.getByTestId("workspace-archive-brief-btn"));
    fireEvent.click(screen.getByRole("button", { name: /Confirm Archive|确认归档/ }));

    await waitFor(() => {
      expect(screen.getByTestId("workspace-brief-archived-banner")).toBeTruthy();
    });
    expect(window.location.hash).toBe("#/p/proj-1/b/brief-live/specify");
    expect(store.getState().specQueriesByBriefId["brief-live"]).toHaveLength(1);
    expect(screen.getByTestId("workspace-archive-brief-btn")).toBeDisabled();
    expect(screen.getByTestId("workspace-cancel-brief-btn")).toBeDisabled();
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
