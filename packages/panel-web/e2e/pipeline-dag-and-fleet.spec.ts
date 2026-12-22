import { expect, test } from "@playwright/test";

import {
  acceptanceBundle,
  agentHeartbeat,
  attentionCard,
  briefSummary,
  projectResponse,
  requirementBrief,
  ticketResponse,
  ticketSpec,
  wslMountWarning,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";

test.describe("Pipeline DAG Board & Stage 4 Acceptance", () => {
  test("renders layered DAG, live SSE ticket status & merge lock updates, and Stage 4 sign-off", async ({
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
    });
    const t1 = ticketResponse({
      ticket_id: "T1",
      status: "succeeded",
      depends_on: [],
      retry_count: 1,
      spec: ticketSpec({ ticket_id: "T1", title: "Core protocol", depends_on: [] }),
    });
    const t2 = ticketResponse({
      ticket_id: "T2",
      status: "merging_integration",
      depends_on: ["T1"],
      retry_count: 0,
      spec: ticketSpec({ ticket_id: "T2", title: "Hub router", depends_on: ["T1"] }),
    });
    const t3 = ticketResponse({
      ticket_id: "T3",
      status: "pending",
      depends_on: ["T2"],
      retry_count: 0,
      spec: ticketSpec({ ticket_id: "T3", title: "Console board", depends_on: ["T2"] }),
    });

    const signOffCard = attentionCard({
      card_id: "card-stage4",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage4_sign_off",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      options: [
        { option_id: "accept_and_merge", label: "Sign-off & Merge", description: "merge to main" },
      ],
    });
    const bundle = acceptanceBundle({ brief_id: "brief-1", project_id: "proj-1" });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      tickets: { "brief-1": [t1, t2, t3] },
      cards: [signOffCard],
      acceptanceBundles: { "brief-1": bundle },
    });

    await page.goto("/");
    await page.getByTestId("brief-tree-item-brief-1").click();
    await page.getByTestId("stage-tab-implement").click();

    // Verify 3 dependency layers and retry count.
    await expect(page.getByTestId("dag-layer-0")).toContainText("Core protocol");
    await expect(page.getByTestId("dag-layer-1")).toContainText("Hub router");
    await expect(page.getByTestId("dag-layer-2")).toContainText("Console board");
    await expect(page.getByTestId("ticket-retries-T1")).toHaveText("retry 1 / 3");

    // Verify IntegrationMergeLock is held by T2.
    await expect(page.getByTestId("merge-lock")).toContainText("held by T2");
    await expect(page.getByTestId("ticket-lock-T2")).toBeVisible();

    // Push live SSE ticket_status_changed frames: T2 succeeds, T3 takes the merge lock.
    await hub.emit("ticket_status_changed", {
      brief_id: "brief-1",
      ticket_id: "T2",
      from: "merging_integration",
      to: "succeeded",
    });
    await expect(page.getByTestId("ticket-status-T2")).toHaveText("Succeeded");
    await expect(page.getByTestId("merge-lock")).toContainText("free");

    await hub.emit("ticket_status_changed", {
      brief_id: "brief-1",
      ticket_id: "T3",
      from: "pending",
      to: "merging_integration",
    });
    await expect(page.getByTestId("ticket-status-T3")).toHaveText("MergingIntegration (Phase B)");
    await expect(page.getByTestId("merge-lock")).toContainText("held by T3");

    // Stage 4 acceptance bundle is fetched over REST and rendered with expandable log_tail.
    // Stage 4 sign-off lives in Accept tab.
    await page.getByTestId("stage-tab-accept").click();
    const stage4 = page.getByTestId("stage4");
    await expect(stage4).toBeVisible();
    await expect(page.getByTestId("bundle-files")).toContainText("packages/panel-web/src/App.tsx");
    await expect(page.getByTestId("bundle-contracts")).toContainText("pub fn resolve_card");
    await expect(page.getByTestId("verify-command-T1-0")).toContainText("cargo clippy");
    await expect(page.getByTestId("verify-exit-global-0")).toHaveText("2");

    const logDetails = page.getByTestId("verify-log-global-0");
    await expect(logDetails).not.toHaveAttribute("open", "");
    await logDetails.locator("summary").click();
    await expect(logDetails).toHaveAttribute("open", "");
    await expect(logDetails.locator("pre")).toContainText("2 tests failed");

    // Sign-off & Merge posts accept_and_merge with default target_branch "main".
    await expect(stage4.getByLabel("Target branch")).toHaveValue("main");
    await stage4.getByRole("button", { name: "Sign-off & Merge" }).click();
    await expect(page.getByTestId("sign-off-note")).toContainText(
      "Signed off panel/brief-1/integration",
    );

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-stage4/resolve");
    expect(resolveReqs).toHaveLength(1);
    expect(resolveReqs[0]?.body).toEqual({
      chosen_option_id: "accept_and_merge",
      target_branch: "main",
    });
  });

  test("Stage 4 Accept & Tag sends accept_and_tag with custom target_branch", async ({ page }) => {
    const project = projectResponse({ project_id: "proj-1", current_stage: "accept" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage: "accept",
      stage2_substate: "spec_frozen",
    });
    const signOffCard = attentionCard({
      card_id: "card-stage4-tag",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage4_sign_off",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      options: [
        { option_id: "accept_and_merge", label: "Sign-off & Merge", description: "merge" },
        { option_id: "accept_and_tag", label: "Accept & Tag", description: "archive as tag" },
      ],
    });
    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      tickets: { "brief-1": [ticketResponse({ ticket_id: "T1", status: "succeeded" })] },
      cards: [signOffCard],
      acceptanceBundles: { "brief-1": acceptanceBundle({ brief_id: "brief-1", project_id: "proj-1" }) },
    });

    await page.goto("/");
    await page.getByTestId("brief-tree-item-brief-1").click();

    // Stage 4 sign-off lives in Accept tab.
    await page.getByTestId("stage-tab-accept").click();
    const stage4 = page.getByTestId("stage4");
    await stage4.getByLabel("Target branch").fill("release/1.0");
    await stage4.getByRole("button", { name: "Accept & Tag" }).click();
    await expect(page.getByTestId("sign-off-note")).toContainText("Accepted & tagged");

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-stage4-tag/resolve");
    expect(resolveReqs).toHaveLength(1);
    expect(resolveReqs[0]?.body).toEqual({
      chosen_option_id: "accept_and_tag",
      target_branch: "release/1.0",
    });
  });
});

test.describe("Agent Fleet Monitor", () => {
  test("displays live managed and unmanaged sessions via SSE and removes ended sessions", async ({
    page,
  }) => {
    const blockedCard = attentionCard({
      card_id: "card-ask-1",
      ticket_id: "T1",
      kind: "stage3_blocked_question",
      answer_to: { session_id: "sess-managed-1", ask_id: "ask-1" },
    });

    const hub = await MockHub.install(page, { cards: [blockedCard] });

    await page.goto("/");
    await page.getByRole("button", { name: "Fleet Monitor" }).click();

    await expect(page.getByText("No agent session is reporting.")).toBeVisible();
    await expect(page.getByTestId("fleet-actions-unavailable")).toBeHidden();

    // Emit a WSL 9P warning frame and confirm the banner appears live.
    await hub.emit("worker_warning", {
      worker_id: "worker-1",
      warning: wslMountWarning({ repo_path: "/mnt/c/work/panel" }),
    });
    await expect(page.getByTestId("wsl-warning")).toContainText("/mnt/c/work/panel");

    // Emit managed and unmanaged heartbeats.
    const now = Date.now();
    await hub.emit("agent_telemetry", {
      heartbeat: agentHeartbeat({
        session_id: "sess-managed-1",
        managed: true,
        state: "awaiting_human",
        active_tool: "human_ask",
        reported_at_ms: now - 3_000,
      }),
    });
    await hub.emit("agent_telemetry", {
      heartbeat: agentHeartbeat({
        session_id: "sess-unmanaged-1",
        managed: false,
        state: "running",
        active_tool: "bash",
        cwd: "/home/dev/panel",
        reported_at_ms: now - 2_000,
      }),
    });

    const managedRow = page.getByTestId("session-sess-managed-1");
    await expect(managedRow).toBeVisible();
    await expect(managedRow.getByTestId("session-tag")).toHaveText("Managed · Worktree T1");
    await expect(managedRow.getByTestId("session-binding")).toHaveText("Ticket T1");
    await expect(managedRow.getByRole("button", { name: "Inject Feedback" })).toBeEnabled();
    await expect(managedRow.getByRole("button", { name: "Abort Session" })).toBeEnabled();

    // Inject Feedback and two-step Abort Session post with CSRF token to the Hub session routes.
    await managedRow.getByRole("button", { name: "Inject Feedback" }).click();
    await managedRow.getByLabel("Feedback for sess-managed-1").fill("Check edge cases");
    await managedRow.getByRole("button", { name: "Send feedback" }).click();
    await expect.poll(() => hub.recorded("POST", "/api/v1/sessions/sess-managed-1/feedback").length).toBe(1);
    await expect(managedRow.getByTestId("session-status-sess-managed-1")).toContainText(
      "Feedback sent to sess-managed-1.",
    );
    const fbReq = hub.recorded("POST", "/api/v1/sessions/sess-managed-1/feedback")[0];
    expect(fbReq?.csrfHeader).toBe("csrf-playwright-token");
    expect(fbReq?.body).toEqual({ message: "Check edge cases" });

    // Two-step abort confirmation: Cancel keeps running, Confirm abort posts to Hub.
    await managedRow.getByRole("button", { name: "Abort Session" }).click();
    await expect(managedRow.getByTestId("abort-confirm-sess-managed-1")).toBeVisible();
    expect(hub.recorded("POST", "/api/v1/sessions/sess-managed-1/abort")).toHaveLength(0);
    await managedRow.getByRole("button", { name: "Cancel" }).click();
    await expect(managedRow.getByTestId("abort-confirm-sess-managed-1")).toBeHidden();

    await managedRow.getByRole("button", { name: "Abort Session" }).click();
    await managedRow.getByRole("button", { name: "Confirm abort" }).click();
    await expect.poll(() => hub.recorded("POST", "/api/v1/sessions/sess-managed-1/abort").length).toBe(1);
    await expect(managedRow.getByTestId("session-status-sess-managed-1")).toContainText(
      "Abort requested for sess-managed-1.",
    );
    const abortReq = hub.recorded("POST", "/api/v1/sessions/sess-managed-1/abort")[0];
    expect(abortReq?.csrfHeader).toBe("csrf-playwright-token");

    const unmanagedRow = page.getByTestId("session-sess-unmanaged-1");
    await expect(unmanagedRow).toBeVisible();
    await expect(unmanagedRow.getByTestId("session-tag")).toHaveText(
      "Unmanaged · Terminal /home/dev/panel",
    );
    await expect(unmanagedRow.getByRole("button")).toHaveCount(0);

    // End the managed session via SSE and verify it leaves the table.
    await hub.emit("session_ended", {
      event: {
        session_id: "sess-managed-1",
        managed: true,
        final_state: "completed",
      },
    });
    await expect(managedRow).toBeHidden();
    await expect(page.getByText("No managed session is running.")).toBeVisible();
    await expect(unmanagedRow).toBeVisible();
  });

  test("hovering a DAG ticket highlights SVG edges & chain and captures Stage 3/4 + Fleet visual snapshots", async ({
    page,
  }) => {
    const fixedNow = Date.parse("2026-12-01T12:00:00.000Z");
    await page.clock.install({ time: fixedNow });
    await page.clock.pauseAt(fixedNow);

    const project = projectResponse({
      project_id: "proj-1",
      name: "Panel",
      current_stage: "accept",
    });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage: "accept",
      stage2_substate: "spec_frozen",
      requirement: requirementBrief({
        brief_id: "brief-1",
        project_id: "proj-1",
        title: "Mission Control Pipeline",
      }),
    });
    const t1 = ticketResponse({
      ticket_id: "T1",
      status: "succeeded",
      depends_on: [],
      retry_count: 1,
      spec: ticketSpec({ ticket_id: "T1", title: "Protocol Contracts", depends_on: [] }),
    });
    const t2 = ticketResponse({
      ticket_id: "T2",
      status: "merging_integration",
      depends_on: ["T1"],
      retry_count: 0,
      spec: ticketSpec({ ticket_id: "T2", title: "Hub Router", depends_on: ["T1"] }),
    });
    const t3 = ticketResponse({
      ticket_id: "T3",
      status: "pending",
      depends_on: ["T2"],
      retry_count: 0,
      spec: ticketSpec({ ticket_id: "T3", title: "Web Console", depends_on: ["T2"] }),
    });
    const signOffCard = attentionCard({
      card_id: "card-stage4-snap",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage4_sign_off",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      options: [
        { option_id: "accept_and_merge", label: "Sign-off & Merge", description: "merge to main" },
        { option_id: "accept_and_tag", label: "Accept & Tag", description: "archive as tag" },
      ],
    });
    const bundle = acceptanceBundle({ brief_id: "brief-1", project_id: "proj-1" });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      tickets: { "brief-1": [t1, t2, t3] },
      cards: [
        signOffCard,
        attentionCard({
          card_id: "card-ask-snap",
          ticket_id: "T2",
          kind: "stage3_blocked_question",
          answer_to: { session_id: "sess-managed-1", ask_id: "ask-1" },
        }),
      ],
      acceptanceBundles: { "brief-1": bundle },
      ledgers: {
        "brief-1": {
          brief_id: "brief-1",
          updated_at_ms: fixedNow,
          state: "complete",
          integration_branch: "panel/brief-1/integration",
          tickets: [],
          final_review_status: "ready",
          active_summary: "",
          notes_excerpt: "",
          acceptance_gate: null,
          acceptance_guide_excerpt: [
            "## Module: Stage 4 Review",
            "- [ ] Verify acceptance guide card expands cleanly without inner scroll box",
            "- [ ] Run smoke check command and verify exit code 0",
            "```sh",
            "pnpm --filter panel-web test:unit",
            "```",
          ].join("\n"),
        },
      },
      sessions: [
        {
          session_id: "sess-managed-1",
          worker_id: "worker-1",
          managed: true,
          state: "awaiting_human",
          active_tool: "human_ask",
          cwd: null,
          reported_at_ms: fixedNow - 12_000,
        },
        {
          session_id: "sess-unmanaged-1",
          worker_id: "worker-1",
          managed: false,
          state: "running",
          active_tool: "bash",
          cwd: "/home/dev/panel",
          reported_at_ms: fixedNow - 4_000,
        },
      ],
    });

    await page.goto("/");
    await page.getByTestId("brief-tree-item-brief-1").click();
    await page.getByTestId("stage-tab-implement").click();
    await expect(page.getByTestId("dag-edges")).toBeVisible();

    // Hover T2 and verify transitive chain + SVG edge highlight.
    await page.getByTestId("ticket-node-T2").hover();
    await expect(page.getByTestId("ticket-node-T1")).toHaveAttribute("data-chain", "upstream");
    await expect(page.getByTestId("ticket-node-T3")).toHaveAttribute("data-chain", "downstream");
    await expect(page.locator('[data-edge="T1->T2"]')).toHaveAttribute("data-highlighted", "true");
    await expect(page.locator('[data-edge="T2->T3"]')).toHaveAttribute("data-highlighted", "true");

    // Reset hover to top-left before snapshot.
    await page.mouse.move(0, 0);
    await expect(page).toHaveScreenshot("dag-stage3-stage4-dark-desktop.png");

    // Switch to Fleet Monitor, emit WSL 9P warning, and snapshot.
    await page.getByRole("button", { name: "Fleet Monitor" }).click();
    await hub.emit("worker_warning", {
      worker_id: "worker-1",
      warning: wslMountWarning({ repo_path: "/mnt/c/work/panel" }),
    });
    await expect(page.getByTestId("wsl-warning")).toBeVisible();
    await expect(page).toHaveScreenshot("fleet-wsl-warning-dark-desktop.png");
  });

  test("Stage 4 acceptance guide renders cleanly on mobile without nested scroll box", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    const fixedNow = Date.parse("2026-12-01T12:00:00.000Z");
    await page.clock.install({ time: fixedNow });
    await page.clock.pauseAt(fixedNow);

    const project = projectResponse({
      project_id: "proj-1",
      name: "Panel",
      current_stage: "accept",
    });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage: "accept",
      stage2_substate: "spec_frozen",
    });
    const signOffCard = attentionCard({
      card_id: "card-stage4-mobile",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage4_sign_off",
      title: "Stage 4 sign-off: panel/brief-1/integration",
      options: [
        { option_id: "accept_and_merge", label: "Sign-off & Merge", description: "merge to main" },
        { option_id: "accept_and_tag", label: "Accept & Tag", description: "archive as tag" },
      ],
    });
    const bundle = acceptanceBundle({ brief_id: "brief-1", project_id: "proj-1" });

    await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      tickets: { "brief-1": [ticketResponse({ ticket_id: "T1", status: "succeeded" })] },
      cards: [signOffCard],
      acceptanceBundles: { "brief-1": bundle },
      ledgers: {
        "brief-1": {
          brief_id: "brief-1",
          updated_at_ms: fixedNow,
          state: "complete",
          integration_branch: "panel/brief-1/integration",
          tickets: [],
          final_review_status: "ready",
          active_summary: "",
          notes_excerpt: "",
          acceptance_gate: null,
          acceptance_guide_excerpt: [
            "## Module: Stage 4 Review",
            "- [ ] Verify acceptance guide card expands cleanly on mobile",
            "- [ ] Confirm sign-off action remains reachable",
            "```sh",
            "pnpm --filter panel-web test:unit",
            "```",
          ].join("\n"),
        },
      },
    });

    await page.goto("/");
    await goToBrief(page, "brief-1");
    await page.getByTestId("stage-tab-accept").click();

    const guideCard = page.getByTestId("stage4-acceptance-guide");
    await expect(guideCard).toBeVisible();
    await expect(page.getByTestId("stage4-acceptance-guide-progress")).toHaveText("Verified 0/2");
    await page.getByTestId("stage4-acceptance-guide-checkbox-0").click();
    await expect(page.getByTestId("stage4-acceptance-guide-progress")).toHaveText("Verified 1/2");
    await expect(page.getByRole("button", { name: "Sign-off & Merge" })).toBeVisible();

    await expect(page).toHaveScreenshot("dag-stage4-acceptance-guide-dark-mobile.png");
  });
});
