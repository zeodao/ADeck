import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { PanelClient } from "../src/api/client";
import type { TicketResponse } from "../src/api/hub_rest";
import { SseStore } from "../src/api/sse_store";
import { computeDagLayout } from "../src/components/dag/dag_layout";
import { usePanelState } from "../src/lib/use_panel_state";
import { DAG_VIEW_MODE_STORAGE_KEY, PipelineDagBoard } from "../src/views/PipelineDagBoard";
import {
  briefDetail,
  briefSummary,
  projectResponse,
  ticketResponse,
  ticketSpec,
} from "./support/fixtures";
import { FakeTimers, MockEventSourceFactory, MockHub } from "./support/mock_transport";

function makeTicket(
  ticketId: string,
  dependsOn: string[],
  status: TicketResponse["status"] = "pending",
): TicketResponse {
  return ticketResponse({
    ticket_id: ticketId,
    depends_on: dependsOn,
    status,
    spec: ticketSpec({ ticket_id: ticketId, title: `Ticket ${ticketId}`, depends_on: dependsOn }),
  });
}

describe("DagCanvas & computeDagLayout", () => {
  beforeEach(() => {
    localStorage.clear();
    if (typeof globalThis.ResizeObserver === "undefined") {
      vi.stubGlobal(
        "ResizeObserver",
        class {
          observe() {}
          unobserve() {}
          disconnect() {}
        },
      );
    }
    if (typeof globalThis.DOMMatrixReadOnly === "undefined") {
      vi.stubGlobal(
        "DOMMatrixReadOnly",
        class {
          m22 = 1;
          constructor() {}
        },
      );
    }
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    localStorage.clear();
  });

  test("computeDagLayout orders parents left of children, handles empty graphs, missing deps, and cycles", () => {
    expect(computeDagLayout([])).toEqual({ nodes: [], edges: [] });

    const layout = computeDagLayout([
      makeTicket("T1", [], "succeeded"),
      makeTicket("T2", ["T1"], "running"),
      makeTicket("T3", ["T2", "MISSING"], "pending"),
      makeTicket("T4", [], "ready"),
    ]);

    const byId = new Map(layout.nodes.map((node) => [node.ticket.ticket_id, node]));
    expect(byId.get("T1")!.x).toBeLessThan(byId.get("T2")!.x);
    expect(byId.get("T2")!.x).toBeLessThan(byId.get("T3")!.x);
    expect(byId.has("T4")).toBe(true);
    expect(layout.edges.map((edge) => edge.id).sort()).toEqual(["T1->T2", "T2->T3"]);

    // Cycle safety: must return finite coordinates without hanging or throwing.
    const cyclic = computeDagLayout([
      makeTicket("A", ["B"]),
      makeTicket("B", ["C"]),
      makeTicket("C", ["A"]),
    ]);
    expect(cyclic.nodes).toHaveLength(3);
    for (const node of cyclic.nodes) {
      expect(Number.isFinite(node.x)).toBe(true);
      expect(Number.isFinite(node.y)).toBe(true);
    }
  });

  test("PipelineDagBoard switches to Canvas mode, persists preference, and updates nodes live via SSE", async () => {
    const user = userEvent.setup();
    const t1 = makeTicket("T1", [], "succeeded");
    const t2 = makeTicket("T2", ["T1"], "running");
    const hub = new MockHub()
      .reply("GET", "/api/v1/attention-inbox", { cards: [], batches: [], generated_at_ms: 1 })
      .reply("GET", "/api/v1/projects", [projectResponse({ current_stage: "implement" })])
      .reply("GET", "/api/v1/projects/project-1", {
        project: projectResponse({ current_stage: "implement" }),
        briefs: [briefSummary({ stage2_substate: "spec_frozen" })],
      })
      .reply("GET", "/api/v1/briefs/brief-1", {
        ...briefDetail({
          brief: briefSummary({ stage2_substate: "spec_frozen" }),
          tickets: [t1, t2],
        }),
      })
      .reply("GET", "/api/v1/sessions", { sessions: [] });

    const client = new PanelClient({ fetch: hub.fetch });
    const sources = new MockEventSourceFactory();
    const timers = new FakeTimers();
    const store = new SseStore({
      client,
      createEventSource: (url) => sources.create(url),
      setTimeout: timers.setTimeout,
      clearTimeout: timers.clearTimeout,
      now: () => 10_000,
    });
    await store.connect();

    function BoardHarness() {
      const state = usePanelState(store);
      return <PipelineDagBoard state={state} client={client} briefId="brief-1" />;
    }

    render(<BoardHarness />);

    // Defaults to Swimlanes.
    expect(screen.getByTestId("dag-layer-0")).toBeTruthy();
    expect(screen.queryByTestId("dag-canvas")).toBeNull();

    // Switch to Canvas.
    await user.click(screen.getByRole("button", { name: "Canvas" }));
    expect(localStorage.getItem(DAG_VIEW_MODE_STORAGE_KEY)).toBe("canvas");
    expect(screen.getByTestId("dag-canvas")).toBeTruthy();
    expect(screen.queryByTestId("dag-layer-0")).toBeNull();
    expect(screen.getByTestId("dag-canvas-toolbar")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Fit to View" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Zoom in" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Zoom out" })).toBeTruthy();

    await waitFor(() => expect(screen.getByTestId("ticket-node-T2")).toBeTruthy());
    expect(screen.getByTestId("ticket-status-T2")).toHaveTextContent("Running");

    // Push live SSE ticket_status_changed frame onto Canvas node.
    act(() => {
      sources.latest?.emit("ticket_status_changed", {
        type: "ticket_status_changed",
        data: {
          brief_id: "brief-1",
          ticket_id: "T2",
          from: "running",
          to: "merging_integration",
        },
      });
    });

    await waitFor(() =>
      expect(screen.getByTestId("ticket-status-T2")).toHaveTextContent(
        "MergingIntegration (Phase B)",
      ),
    );
    expect(screen.getByTestId("ticket-lock-T2")).toBeTruthy();
  });
});
