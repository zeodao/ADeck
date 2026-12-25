import { expect, test } from "@playwright/test";

import type { ResolveCardRequest } from "../src/api/hub_rest";
import {
  attentionCard,
  briefSummary,
  comparisonReport,
  openQuestion,
  projectResponse,
  repoBaselineFacts,
  roundResponse,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";
import { goToBrief, selectTheme } from "./support/nav";

test.describe("Discuss & Spec Studio", () => {
  test("Stage 1: displays baseline facts, scopes modules & Fast-Track, and freezes brief into Stage 2", async ({
    page,
  }) => {
    const project = projectResponse({
      project_id: "proj-1",
      name: "Panel",
      baseline_facts: repoBaselineFacts({
        project_id: "proj-1",
        head_commit_sha: "abc1234",
        tech_stack: ["rust", "typescript", "react"],
        build_and_test_cmds: ["cargo test --workspace", "pnpm -r test"],
        module_topology: [
          { path: "crates/panel-hub", summary: "Central Hub", depends_on: [] },
          { path: "packages/panel-web", summary: "Web Console", depends_on: ["crates/panel-hub"] },
        ],
      }),
    });

    const hub = await MockHub.install(page, { projects: [project], briefs: [] });

    await page.goto("/");
    await page.getByTestId("topbar-new-brief").click();

    await expect(page.getByRole("heading", { name: "Stage 1 · Requirement brief" })).toBeVisible();
    await expect(page.getByLabel("Tech stack")).toContainText("rust");
    await expect(page.getByLabel("Baseline commands")).toContainText("pnpm -r test");

    const freezeBtn = page.getByRole("button", { name: "Freeze brief & start Stage 2" });
    await expect(freezeBtn).toBeDisabled();

    // Pick a module, fill Title/Goal/Constraints, and toggle Fast-Track.
    await page.getByLabel(/packages\/panel-web/).check();
    await page.getByLabel("Title").fill("Add Playwright coverage");
    await page.getByLabel("Goal").fill("Verify all five console views in Chromium");
    await page.getByLabel("Constraints (one per line)").fill("No real network\nKeep suite fast");
    await page.getByLabel("Fast-Track").check();

    await expect(freezeBtn).toBeEnabled();
    await freezeBtn.click();

    // Transitions directly to Stage 2 waiting state.
    await expect(page.getByRole("heading", { name: "Stage 2 · Proposal review" })).toBeVisible();
    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 1");
    await expect(page.getByTestId("stage2-step-worker_exploring")).toHaveAttribute(
      "data-step-state",
      "running",
    );

    const createReqs = hub.recorded("POST", "/api/v1/projects/proj-1/briefs");
    expect(createReqs).toHaveLength(1);
    expect(createReqs[0]?.csrfHeader).toBe("csrf-playwright-token");
    expect(createReqs[0]?.body).toMatchObject({
      head_commit_sha: "abc1234",
      brief: {
        project_id: "proj-1",
        title: "Add Playwright coverage",
        goal: "Verify all five console views in Chromium",
        constraints: ["No real network", "Keep suite fast"],
        target_modules: ["packages/panel-web"],
        fast_track: true,
      },
    });
  });

  test("Stage 2 wait_decision: reality checks, raw proposals drawer, open_questions gate, DAG editing, and freeze", async ({
    page,
  }) => {
    const project = projectResponse({ project_id: "proj-1" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "wait_decision",
      active_round: 1,
    });
    const report = comparisonReport({ brief_id: "brief-1", project_id: "proj-1" });
    const round = roundResponse({ round: 1, comparison_report: report });
    const gateCard = attentionCard({
      card_id: "card-gate-1",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage2_spec_gate",
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": round },
      cards: [gateCard],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToBrief(page, "brief-1");

    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 1");
    await expect(page.getByTestId("stage2-step-wait_decision")).toHaveAttribute(
      "data-step-state",
      "waiting_human",
    );
    await expect(page.getByTestId("stat-verified")).toContainText("1");
    await expect(page.getByTestId("stat-conflict")).toContainText("1");
    await expect(page.getByTestId("stat-infeasible")).toContainText("1");
    await expect(page.getByTestId("stat-adopted")).toContainText("1");
    await expect(page.getByTestId("stat-open-questions")).toContainText("2");

    // Raw proposals are hidden behind a collapsible DisclosureCard by default.
    const rawSummary = page.getByTestId("raw-proposals-disclosure").locator("summary");
    await expect(page.locator("#raw-proposals")).toBeHidden();
    await rawSummary.click();
    await expect(page.locator("#raw-proposals")).toBeVisible();
    await expect(page.locator("#raw-proposals")).toContainText("Worker: one screen with tabs");
    await expect(page.locator("#raw-proposals")).toContainText("MCP: split review from authoring");
    await rawSummary.click();
    await expect(page.locator("#raw-proposals")).toBeHidden();

    // Approve & Freeze Spec is gated until all open questions are answered.
    const approveBtn = page.getByRole("button", { name: "Approve & Freeze Spec" });
    await expect(approveBtn).toBeDisabled();
    await expect(page.getByTestId("approve-gate")).toContainText("Answer 2 open questions");

    await page.getByLabel("own proposal").check();
    await page.getByRole("radio", { name: "drawer" }).check();
    await expect(approveBtn).toBeEnabled();

    // Expand TicketDAGDraft and clear a ticket's verify_cmds -> blocks approval.
    await page.getByTestId("ticket-dag-disclosure").locator("summary").click();
    const t1Verify = page.getByLabel("T1 verify_cmds");
    await t1Verify.fill("");
    await expect(approveBtn).toBeDisabled();
    await expect(page.getByTestId("approve-gate")).toContainText("T1: verify_cmds must not be empty.");

    // Edit verify_cmds and approve.
    await t1Verify.fill("pnpm --filter panel-web test SpecStudio\npnpm --filter panel-web typecheck");
    await expect(approveBtn).toBeEnabled();
    await approveBtn.click();

    await expect(page.getByTestId("stage2-step-spec_frozen")).toHaveAttribute(
      "data-step-state",
      "done",
    );
    await expect(page.getByText("The spec is frozen; the ticket DAG is dispatching.")).toBeVisible();

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-gate-1/resolve");
    expect(resolveReqs).toHaveLength(1);
    const payload = resolveReqs[0]?.body as ResolveCardRequest;
    expect(payload.chosen_option_id).toBe("approve_and_freeze");
    expect(payload.open_question_answers).toEqual([
      { question_id: "q-owner", answer: "own proposal" },
      { question_id: "q-drawer", answer: "drawer" },
    ]);
    expect(payload.ticket_dag?.tickets[0]?.verify_cmds).toEqual([
      "pnpm --filter panel-web test SpecStudio",
      "pnpm --filter panel-web typecheck",
    ]);
  });

  test("Stage 2 send-back requires feedback note and advances round", async ({ page }) => {
    const project = projectResponse({ project_id: "proj-1" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "wait_decision",
      active_round: 1,
    });
    const round = roundResponse({ round: 1, comparison_report: comparisonReport() });
    const gateCard = attentionCard({
      card_id: "card-gate-2",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage2_spec_gate",
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": round },
      cards: [gateCard],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToBrief(page, "brief-1");

    const rejectBtn = page.getByRole("button", { name: "Reject & Re-Explore (Round + 1)" });
    await expect(rejectBtn).toBeDisabled();

    await page.getByLabel("Feedback for the next round").fill("Split the API client into two tickets");
    await expect(rejectBtn).toBeEnabled();
    await rejectBtn.click();

    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 2");
    await expect(page.getByTestId("stage2-step-worker_exploring")).toHaveAttribute(
      "data-step-state",
      "running",
    );

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-gate-2/resolve");
    expect(resolveReqs).toHaveLength(1);
    expect(resolveReqs[0]?.body).toEqual({
      chosen_option_id: "reject_and_re_explore",
      note: "Split the API client into two tickets",
    });
  });

  test("Stage 2 failed_degraded shows recovery banner and allows degrading to single proposal", async ({
    page,
  }) => {
    const project = projectResponse({ project_id: "proj-1" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "failed_degraded",
      active_round: 1,
    });
    const recoveryCard = attentionCard({
      card_id: "card-rec-1",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "degraded_recovery",
      question: "solution-mcp timed out after 180s",
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      cards: [recoveryCard],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToBrief(page, "brief-1");

    await expect(page.getByRole("heading", { name: "Degraded recovery" })).toBeVisible();
    await expect(page.getByText("solution-mcp timed out after 180s")).toBeVisible();

    await page.getByRole("button", { name: "Degrade to Single Proposal" }).click();
    await expect(page.getByTestId("stage2-step-worker_comparing")).toHaveAttribute(
      "data-step-state",
      "running",
    );

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-rec-1/resolve");
    expect(resolveReqs).toHaveLength(1);
    expect(resolveReqs[0]?.body).toEqual({
      chosen_option_id: "degrade_to_single_proposal",
    });
  });

  test("Stage 2 worker_exploring session failure renders Retry Stage 2 Session recovery action", async ({
    page,
  }) => {
    const project = projectResponse({ project_id: "proj-1" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "worker_exploring",
      active_round: 1,
    });
    const retryCard = attentionCard({
      card_id: "card-stage2-crash",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "degraded_recovery",
      question: "Stage 2 Worker exploration crashed with exit code 1.",
      options: [
        {
          option_id: "retry_stage2_session",
          label: "Retry Stage 2 Session",
          description: "Re-run Stage 2 exploration",
        },
      ],
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      cards: [retryCard],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToBrief(page, "brief-1");

    await expect(page.getByTestId("stage2-session-recovery")).toBeVisible();
    await expect(page.getByTestId("stage2-session-recovery")).toContainText(
      "Stage 2 Worker exploration crashed with exit code 1.",
    );
    await page.getByRole("button", { name: "Retry Stage 2 Session" }).click();
    await expect(page.getByTestId("stage2-retry-status")).toContainText(
      "Retry dispatched for Round 1",
    );

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-stage2-crash/resolve");
    expect(resolveReqs).toHaveLength(1);
    expect(resolveReqs[0]?.body).toEqual({
      chosen_option_id: "retry_stage2_session",
    });
  });

  test("Stage 2 wait_decision gates freeze only on mandatory open_questions", async ({ page }) => {
    const project = projectResponse({ project_id: "proj-1" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "wait_decision",
      active_round: 1,
    });
    const report = comparisonReport({
      brief_id: "brief-1",
      project_id: "proj-1",
      open_questions: [
        openQuestion({
          question_id: "q-req",
          question: "Required transport?",
          options: ["HTTP", "gRPC"],
          mandatory: true,
        }),
        openQuestion({
          question_id: "q-opt",
          question: "Optional log format?",
          options: ["JSON", "Text"],
          mandatory: false,
        }),
      ],
    });
    const gateCard = attentionCard({
      card_id: "card-gate-opt",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage2_spec_gate",
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": roundResponse({ round: 1, comparison_report: report }) },
      cards: [gateCard],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToBrief(page, "brief-1");

    const approveBtn = page.getByRole("button", { name: "Approve & Freeze Spec" });
    await expect(approveBtn).toBeDisabled();
    await page.getByLabel("HTTP").check();
    await expect(approveBtn).toBeEnabled();
    await approveBtn.click();

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-gate-opt/resolve");
    expect(resolveReqs).toHaveLength(1);
    const payload = resolveReqs[0]?.body as ResolveCardRequest;
    expect(payload.open_question_answers).toEqual([{ question_id: "q-req", answer: "HTTP" }]);
  });

  test("visual snapshots: spec-stage1-dark-desktop, spec-stage2-dark-desktop, and spec-stage2-light-desktop", async ({
    page,
  }) => {
    const fixedNow = Date.parse("2026-12-01T12:00:00.000Z");
    await page.clock.install({ time: fixedNow });
    await page.clock.pauseAt(fixedNow);

    // Stage 1 snapshot
    const project = projectResponse({
      project_id: "proj-1",
      name: "Panel",
      baseline_facts: repoBaselineFacts({
        project_id: "proj-1",
        head_commit_sha: "abc1234",
        tech_stack: ["rust", "typescript", "react"],
        build_and_test_cmds: ["cargo test --workspace", "pnpm -r test"],
        module_topology: [
          { path: "crates/panel-hub", summary: "Central Hub", depends_on: [] },
          { path: "packages/panel-web", summary: "Web Console", depends_on: ["crates/panel-hub"] },
        ],
      }),
    });
    await MockHub.install(page, { projects: [project], briefs: [] });
    await page.goto("/");
    await page.getByTestId("topbar-new-brief").click();
    await expect(page.getByRole("heading", { name: "Stage 1 · Requirement brief" })).toBeVisible();
    await expect(page).toHaveScreenshot("spec-stage1-dark-desktop.png");

    // Stage 2 Dark & Light snapshots
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage2_substate: "wait_decision",
      active_round: 1,
    });
    const report = comparisonReport({ brief_id: "brief-1", project_id: "proj-1" });
    const round = roundResponse({ round: 1, comparison_report: report });
    const gateCard = attentionCard({
      card_id: "card-gate-snap",
      brief_id: "brief-1",
      project_id: "proj-1",
      kind: "stage2_spec_gate",
    });

    await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": round },
      cards: [gateCard],
    });
    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await goToBrief(page, "brief-1");
    await expect(page.getByTestId("stage2-round-badge")).toHaveText("Round 1");
    await expect(page.getByTestId("stage2-step-wait_decision")).toHaveAttribute(
      "data-step-state",
      "waiting_human",
    );
    await expect(page).toHaveScreenshot("spec-stage2-dark-desktop.png");

    await selectTheme(page, "Light");
    await page.keyboard.press("Escape");
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "light");
    await expect(page).toHaveScreenshot("spec-stage2-light-desktop.png");
  });
});
