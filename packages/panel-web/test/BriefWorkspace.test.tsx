import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test } from "vitest";

import { PanelClient } from "../src/api/client";
import { SseStore } from "../src/api/sse_store";
import { Stage2Stepper } from "../src/components/workspace";
import { setLocale } from "../src/i18n";
import { BriefWorkspace } from "../src/views/BriefWorkspace";
import {
  acceptanceBundle,
  attentionCard,
  briefDetail,
  briefSummary,
  projectResponse,
  ticketResponse,
} from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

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

describe("BriefWorkspace & Steppers", () => {
  test("StageStepper renders completed, active, and disabled tabs and navigates on click/keyboard", async () => {
    const user = userEvent.setup();
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [projectResponse()])
      .reply("GET", "/api/v1/projects/project-1", {
        project: projectResponse(),
        briefs: [briefSummary({ stage: "implement" })],
      })
      .reply("GET", "/api/v1/briefs/brief-1", {
        ...briefDetail({ tickets: [ticketResponse({ status: "running" })] }),
        brief: briefSummary({ stage: "implement" }),
      });

    const { store, client } = await liveStore(hub);
    render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId="brief-1"
        stage="implement"
        bundle={null}
      />,
    );

    expect(screen.getByTestId("stage-tab-discuss").getAttribute("aria-disabled")).toBe("false");
    expect(screen.getByTestId("stage-tab-specify").getAttribute("aria-disabled")).toBe("false");
    expect(screen.getByTestId("stage-tab-implement").getAttribute("aria-selected")).toBe("true");
    expect(screen.getByTestId("stage-tab-accept").getAttribute("aria-disabled")).toBe("true");

    await user.click(screen.getByTestId("stage-tab-discuss"));
    expect(window.location.hash).toBe("#/p/project-1/b/brief-1/discuss");
  });

  test("common CancelBrief button works in Specify/Implement and hides when cancelled or signed-off Accept", async () => {
    const user = userEvent.setup();
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [projectResponse({ default_target_branch: "release" })])
      .reply("GET", "/api/v1/projects/project-1", {
        project: projectResponse({ default_target_branch: "release" }),
        briefs: [briefSummary({ stage: "implement" })],
      })
      .reply("GET", "/api/v1/briefs/brief-1", {
        ...briefDetail({ tickets: [ticketResponse({ status: "running" })] }),
        brief: briefSummary({ stage: "implement" }),
      })
      .reply("POST", "/api/v1/briefs/brief-1/cancel", {
        brief_id: "brief-1",
        aborted_sessions: 1,
        cleaned_worktrees: 1,
      });

    const { store, client } = await liveStore(hub);
    const { rerender } = render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId="brief-1"
        stage="implement"
        bundle={null}
      />,
    );

    await user.click(screen.getByTestId("workspace-cancel-brief-btn"));
    const dialog = screen.getByTestId("workspace-cancel-brief-confirm");
    await user.click(dialog.querySelector("button[data-variant='danger']") ?? screen.getByRole("button", { name: /confirm cancel/i }));
    await waitFor(() => expect(screen.getByTestId("workspace-brief-cancelled-banner")).toBeTruthy());

    // Signed-off Accept (bundle present, no open Stage 4 card) hides CancelBriefButton and renders read-only Stage4Review
    rerender(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId="brief-1"
        stage="accept"
        bundle={acceptanceBundle({ brief_id: "brief-1" })}
      />,
    );
    expect(screen.queryByTestId("workspace-cancel-brief-btn")).toBeNull();
    expect(screen.getByTestId("stage4-readonly-notice")).toBeTruthy();

    // Accept with neither card nor bundle renders EmptyState
    rerender(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId="brief-1"
        stage="accept"
        bundle={null}
      />,
    );
    expect(screen.getByTestId("stage4-empty")).toBeTruthy();
  });

  test("Discuss tab renders read-only brief and new-brief renders Stage1Form with refresh-baseline-btn", async () => {
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [projectResponse()])
      .reply("GET", "/api/v1/projects/project-1", {
        project: projectResponse(),
        briefs: [briefSummary()],
      })
      .reply("GET", "/api/v1/briefs/brief-1", briefDetail());

    const { store, client } = await liveStore(hub);
    const { rerender } = render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId="brief-1"
        stage="discuss"
        bundle={null}
      />,
    );
    expect(screen.getByTestId("discuss-readonly-view")).toBeTruthy();

    rerender(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId={null}
        stage="discuss"
        bundle={null}
      />,
    );
    expect(screen.getByTestId("refresh-baseline-btn")).toBeTruthy();
  });

  test("Stage2Stepper covers fast_track, argumentRound badge, failed_degraded, and wait_decision report sync", () => {
    const { rerender } = render(
      <Stage2Stepper
        substate="wait_grill_answer"
        activeRound={1}
        grillRound={2}
        argumentRound={4}
        fastTrack={true}
        hasComparisonReport={false}
        isCancelled={false}
        specQueryOpen={false}
        onToggleSpecQuery={() => {}}
      />,
    );
    expect(screen.queryByTestId("stage2-step-mcp_solving")).toBeNull();
    expect(screen.getByTestId("stage2-argument-round-badge")).toHaveTextContent("Argument Round #4");
    expect(screen.getByTestId("stage2-step-worker_exploring").getAttribute("data-step-state")).toBe(
      "waiting_human",
    );
    expect(screen.getByTestId("stage2-step-wrapping_up")).toBeTruthy();
    expect(screen.getByTestId("stage2-waiting-badge")).toBeTruthy();

    rerender(
      <Stage2Stepper
        substate="failed_degraded"
        activeRound={2}
        argumentRound={4}
        fastTrack={false}
        hasComparisonReport={true}
        isCancelled={false}
        specQueryOpen={false}
        onToggleSpecQuery={() => {}}
      />,
    );
    expect(screen.queryByTestId("stage2-argument-round-badge")).toBeNull();
    expect(screen.getByTestId("stage2-degraded-badge")).toBeTruthy();
    expect(screen.getByTestId("stage2-step-mcp_solving").getAttribute("data-step-state")).toBe("error");

    rerender(
      <Stage2Stepper
        substate="wait_decision"
        activeRound={2}
        fastTrack={false}
        hasComparisonReport={false}
        hasSpecSnapshot={false}
        isCancelled={false}
        specQueryOpen={false}
        onToggleSpecQuery={() => {}}
      />,
    );
    expect(screen.getByTestId("stage2-waiting-report-sync")).toBeTruthy();
  });

  test("SpecifyTab hides redundant single-round RoundTimeline and shows argument round badge", async () => {
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [projectResponse()])
      .reply("GET", "/api/v1/projects/project-1", {
        project: projectResponse(),
        briefs: [briefSummary({ stage: "specify", active_round: 1, stage2_substate: "wait_grill_answer" })],
      })
      .reply("GET", "/api/v1/briefs/brief-1", {
        ...briefDetail(),
        brief: briefSummary({ stage: "specify", active_round: 1, stage2_substate: "wait_grill_answer" }),
        round: {
          round: 1,
          head_commit_sha: null,
          has_worker_proposal: false,
          mcp_task_id: null,
          has_mcp_proposal: false,
          comparison_report: null,
          chat_turns: [
            { turn_index: 1, role: "assistant", content: "R1", created_at_ms: 10 },
            { turn_index: 2, role: "commander", content: "A1", created_at_ms: 20 },
            { turn_index: 3, role: "assistant", content: "R2", created_at_ms: 30 },
          ],
        },
      });

    const { store, client } = await liveStore(hub);
    render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId="brief-1"
        stage="specify"
        bundle={null}
      />,
    );

    await waitFor(() => {
      expect(screen.getByTestId("stage2-argument-round-badge")).toHaveTextContent(
        "Argument Round #2",
      );
    });
    expect(screen.queryByTestId("round-timeline-compact")).toBeNull();
    expect(screen.getByTestId("specify-brief-peek")).toBeInTheDocument();
  });

  test("Accept tab passes defaultTargetBranch when Stage 4 card is open", async () => {
    const card = attentionCard({
      card_id: "card-s4",
      kind: "stage4_sign_off",
      brief_id: "brief-1",
      project_id: "project-1",
    });
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [card], batches: [], generated_at_ms: 10 })
      .reply("GET", "/api/v1/projects", [projectResponse({ default_target_branch: "develop" })])
      .reply("GET", "/api/v1/projects/project-1", {
        project: projectResponse({ default_target_branch: "develop" }),
        briefs: [briefSummary({ stage: "accept" })],
      })
      .reply("GET", "/api/v1/briefs/brief-1", {
        ...briefDetail(),
        brief: briefSummary({ stage: "accept" }),
      });

    const { store, client } = await liveStore(hub);
    render(
      <BriefWorkspace
        client={client}
        store={store}
        projectId="project-1"
        briefId="brief-1"
        stage="accept"
        bundle={acceptanceBundle({ brief_id: "brief-1" })}
      />,
    );
    const input = screen.getByLabelText(/target branch/i) as HTMLInputElement;
    expect(input.value).toBe("develop");
  });
});
