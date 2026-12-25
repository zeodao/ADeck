import { expect, test } from "@playwright/test";

import {
  acceptanceBundle,
  attentionCard,
  briefSummary,
  projectResponse,
  requirementBrief,
  ticketResponse,
  ticketSpec,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";
import { goToBrief, selectTheme } from "./support/nav";

test.describe("Phase 2: Interactive Zoom/Pan DAG Canvas", () => {
  test("switches to Canvas mode, updates live via SSE without resetting zoom, supports controls & Dark/Light themes, and snapshots", async ({
    page,
  }) => {
    const project = projectResponse({
      project_id: "proj-1",
      name: "Panel",
      current_stage: "implement",
    });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage: "accept",
      stage2_substate: "spec_frozen",
      requirement: requirementBrief({
        brief_id: "brief-1",
        project_id: "proj-1",
        title: "Interactive Canvas Graph",
      }),
    });
    const t1 = ticketResponse({
      ticket_id: "T1",
      status: "succeeded",
      depends_on: [],
      retry_count: 0,
      spec: ticketSpec({ ticket_id: "T1", title: "Protocol Schema", depends_on: [] }),
    });
    const t2 = ticketResponse({
      ticket_id: "T2",
      status: "running",
      depends_on: ["T1"],
      retry_count: 1,
      spec: ticketSpec({ ticket_id: "T2", title: "Hub Workflow Engine", depends_on: ["T1"] }),
    });
    const t3 = ticketResponse({
      ticket_id: "T3",
      status: "verifying_ticket",
      depends_on: ["T1"],
      retry_count: 0,
      spec: ticketSpec({ ticket_id: "T3", title: "Worker Sandbox", depends_on: ["T1"] }),
    });
    const t4 = ticketResponse({
      ticket_id: "T4",
      status: "pending",
      depends_on: ["T2", "T3"],
      retry_count: 0,
      spec: ticketSpec({ ticket_id: "T4", title: "Web DAG Canvas", depends_on: ["T2", "T3"] }),
    });
    const signOffCard = attentionCard({
      card_id: "card-s4",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage4_sign_off",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      options: [
        { option_id: "accept_and_merge", label: "Sign-off & Merge", description: "merge" },
      ],
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      tickets: { "brief-1": [t1, t2, t3, t4] },
      cards: [signOffCard],
      acceptanceBundles: { "brief-1": acceptanceBundle({ brief_id: "brief-1", project_id: "proj-1" }) },
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToBrief(page, "brief-1");
    await page.getByTestId("stage-tab-implement").click();

    // Defaults to Swimlanes.
    await expect(page.getByTestId("dag-layer-0")).toBeVisible();

    // Switch to Canvas.
    await page.getByRole("button", { name: "Canvas" }).click();
    const canvas = page.getByTestId("dag-canvas");
    await expect(canvas).toBeVisible();
    await expect(page.getByTestId("ticket-node-T1")).toBeVisible();
    await expect(page.getByTestId("ticket-node-T4")).toBeVisible();

    // Capture Dark desktop Canvas snapshot.
    await page.getByRole("button", { name: "Fit to View" }).click();
    await expect(page).toHaveScreenshot("dag-canvas-dark-desktop.png");

    // Zoom in and verify zoom readout changes, then push live SSE frame and confirm zoom persists.
    const zoomReadout = page.getByTestId("dag-canvas-zoom");
    const initialZoom = (await zoomReadout.textContent()) ?? "";
    await page.getByRole("button", { name: "Zoom in" }).click();
    let previousZoom = "";
    await expect
      .poll(
        async () => {
          const current = (await zoomReadout.textContent()) ?? "";
          const settled = current !== initialZoom && current === previousZoom;
          previousZoom = current;
          return settled;
        },
        { intervals: [120] },
      )
      .toBe(true);
    const zoomedText = (await zoomReadout.textContent()) ?? "";

    await hub.emit("ticket_status_changed", {
      brief_id: "brief-1",
      ticket_id: "T2",
      from: "running",
      to: "merging_integration",
    });

    await expect(page.getByTestId("ticket-status-T2")).toHaveText("MergingIntegration (Phase B)");
    await expect(page.getByTestId("ticket-lock-T2")).toBeVisible();
    await expect(zoomReadout).toHaveText(zoomedText ?? "");

    // Light theme legibility check + reload persistence of Canvas mode + deep link.
    await selectTheme(page, "Light");
    await page.keyboard.press("Escape");
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "light");
    await page.reload();
    await expect(page.getByTestId("dag-canvas")).toBeVisible();

    // Accept tab shows Stage 4 sign-off.
    await page.getByTestId("stage-tab-accept").click();
    await expect(page.getByTestId("stage4")).toBeVisible();
  });
});
