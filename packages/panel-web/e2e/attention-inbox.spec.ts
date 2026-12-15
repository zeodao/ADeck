import { expect, test } from "@playwright/test";

import {
  attentionCard,
  briefSummary,
  projectResponse,
  quickBatch,
  requirementBrief,
  ticketResponse,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";

test.describe("Attention Inbox", () => {
  test("renders empty inbox message when no cards are open", async ({ page }) => {
    await MockHub.install(page, { cards: [] });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await expect(
      page.getByText("Nothing is waiting on you — the Attention Inbox is empty."),
    ).toBeVisible();
  });

  test("ranks cards by priority_score, highlights recommended option, and removes card on SSE frame", async ({
    page,
  }) => {
    const lowCard = attentionCard({
      card_id: "card-low",
      title: "Low priority ask",
      priority_score: 12,
      priority: {
        business_priority: 1,
        downstream_blocked_count: 1,
        quick_win_speed: 1,
        stage_weight: 1,
        wait_age_ms: 0,
      },
      kind: "stage3_blocked_question",
      question: "Which cache strategy? agent recommends `In-memory`",
      options: [
        { option_id: "redis", label: "Redis", description: "external store" },
        { option_id: "mem", label: "In-memory", description: "fast local LRU" },
      ],
    });
    const highCard = attentionCard({
      card_id: "card-high",
      title: "Critical Tier 2 approval",
      tier: "tier_2",
      kind: "pre_flight_dirty_tree",
      priority_score: 95,
      priority: {
        business_priority: 3,
        downstream_blocked_count: 5,
        quick_win_speed: 1,
        stage_weight: 3,
        wait_age_ms: 0,
      },
      options: [
        { option_id: "tier2_approve", label: "Approve command", description: "allow once" },
        { option_id: "tier2_deny", label: "Deny", description: "block execution" },
      ],
    });

    const hub = await MockHub.install(page, { cards: [lowCard, highCard] });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Verify descending priority order.
    const items = page.getByTestId("inbox-cards").locator("> li");
    await expect(items).toHaveCount(2);
    await expect(items.nth(0)).toHaveAttribute("data-testid", "card-card-high");
    await expect(items.nth(1)).toHaveAttribute("data-testid", "card-card-low");

    // Verify tags and recommended highlight.
    const highItem = page.getByTestId("card-card-high");
    await expect(highItem).toContainText("Pre-flight · Dirty tree");
    await expect(highItem).toContainText("Unlocks 5 downstream tickets");

    const lowItem = page.getByTestId("card-card-low");
    await expect(lowItem).toContainText("Unlocks 1 downstream ticket");
    await expect(lowItem.locator('[data-option-id="mem"]')).toHaveAttribute(
      "data-recommended",
      "true",
    );

    // Resolve the high-priority card.
    await highItem.getByRole("button", { name: "Approve command" }).click();
    await expect(page.getByRole("status")).toContainText("Decided “Approve command”.");

    const resolveReqs = hub.recorded("POST", "/api/v1/attention-inbox/card-high/resolve");
    expect(resolveReqs).toHaveLength(1);
    expect(resolveReqs[0]?.csrfHeader).toBe("csrf-playwright-token");
    expect(resolveReqs[0]?.body).toEqual({ chosen_option_id: "tier2_approve" });

    // Card leaves the DOM when the Hub emits attention_card_resolved.
    await hub.emit("attention_card_resolved", {
      card_id: "card-high",
      card_kind: "pre_flight_dirty_tree",
      resolution: { chosen_option_id: "tier2_approve", decided_at_ms: Date.now() },
    });
    await expect(page.getByTestId("card-card-high")).toBeHidden();

    // Remaining card disappears on attention_card_superseded (Hub removes it before broadcasting).
    hub.cards = hub.cards.filter((card) => card.card_id !== "card-low");
    await hub.emit("attention_card_superseded", {
      card_id: "card-low",
      brief_id: "brief-1",
      proposal_round: 1,
      superseded_at_ms: Date.now(),
    });
    await expect(page.getByTestId("card-card-low")).toBeHidden();
    await expect(
      page.getByText("Nothing is waiting on you — the Attention Inbox is empty."),
    ).toBeVisible();
  });

  test("Quick Batch: unticking an exception sends exclude_card_ids and resolves the rest", async ({
    page,
  }) => {
    const card1 = attentionCard({
      card_id: "card-b1",
      kind: "stage3_blocked_question",
      title: "Approve helper A",
      priority_score: 50,
    });
    const card2 = attentionCard({
      card_id: "card-b2",
      kind: "stage3_blocked_question",
      title: "Approve helper B",
      priority_score: 40,
    });
    const card3 = attentionCard({
      card_id: "card-b3",
      kind: "stage3_blocked_question",
      title: "Approve helper C",
      priority_score: 30,
    });

    const batch = quickBatch({
      batch_group_id: "batch-tier1",
      card_ids: ["card-b1", "card-b2", "card-b3"],
    });

    const hub = await MockHub.install(page, {
      cards: [card1, card2, card3],
      batches: [batch],
    });

    await page.goto("/");
    const batchSection = page.getByTestId("quick-batch-batch-tier1");
    await expect(batchSection).toBeVisible();
    await expect(batchSection.getByRole("button", { name: "Approve Batch (3)" })).toBeVisible();

    // Untick card-b2 as an exception.
    await batchSection.getByLabel("Approve helper B").uncheck();
    await expect(batchSection.getByRole("button", { name: "Approve Batch (2)" })).toBeVisible();

    await batchSection.getByRole("button", { name: "Approve Batch (2)" }).click();
    await expect(page.getByRole("status")).toContainText("Approved 2 cards.");

    const batchReqs = hub.recorded("POST", "/api/v1/attention-inbox/batch-resolve");
    expect(batchReqs).toHaveLength(1);
    expect(batchReqs[0]?.body).toEqual({
      batch_group_id: "batch-tier1",
      chosen_option_id: "approve",
      exclude_card_ids: ["card-b2"],
    });
  });

  test("SSE disconnect enters reconnecting and heals missed cards on reconnect", async ({
    page,
  }) => {
    const card1 = attentionCard({ card_id: "card-1", title: "Initial card" });
    const card2 = attentionCard({ card_id: "card-2", title: "Healed card after reconnect" });
    const hub = await MockHub.install(page, { cards: [card1] });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await expect(page.getByTestId("card-card-1")).toBeVisible();

    // Mutate server state while disconnected, then drop the SSE stream.
    hub.cards = [card2];
    await hub.dropStream();

    await expect(page.getByTestId("connection")).toHaveText("reconnecting");
    // Store retries after 1s default backoff and reloads the snapshot.
    await expect(page.getByTestId("connection")).toHaveText("live", { timeout: 5_000 });
    await expect(page.getByTestId("card-card-1")).toBeHidden();
    await expect(page.getByTestId("card-card-2")).toBeVisible();
  });

  test("Quick Batch supports choosing a shared option & question summaries, and Inspect jumps to scoped detail pane", async ({
    page,
  }) => {
    const projectA = projectResponse({ project_id: "proj-a", name: "Alpha" });
    const projectB = projectResponse({ project_id: "proj-b", name: "Beta" });
    const briefB = briefSummary({
      brief_id: "brief-b",
      project_id: "proj-b",
      stage: "implement",
      requirement: requirementBrief({
        brief_id: "brief-b",
        project_id: "proj-b",
        title: "Beta Pipeline",
      }),
    });
    const card1 = attentionCard({
      card_id: "card-opt-1",
      project_id: "proj-b",
      brief_id: "brief-b",
      ticket_id: "T5",
      kind: "stage3_blocked_question",
      title: "Approve helper 1",
      question: "Use streaming parser for Beta?",
      priority_score: 60,
    });
    const card2 = attentionCard({
      card_id: "card-opt-2",
      project_id: "proj-b",
      brief_id: "brief-b",
      ticket_id: "T6",
      kind: "stage3_blocked_question",
      title: "Approve helper 2",
      question: "Enable strict UTF-8 mode for Beta?",
      priority_score: 55,
    });
    const batch = quickBatch({
      batch_group_id: "batch-choose",
      project_id: "proj-b",
      kind: "stage3_blocked_question",
      card_ids: ["card-opt-1", "card-opt-2"],
    });

    const hub = await MockHub.install(page, {
      projects: [projectA, projectB],
      briefs: [briefB],
      tickets: { "brief-b": [ticketResponse({ ticket_id: "T5" })] },
      cards: [card1, card2],
      batches: [batch],
    });

    await page.goto("/");
    const batchSection = page.getByTestId("quick-batch-batch-choose");
    await expect(batchSection.getByTestId("quick-batch-summary-card-opt-1")).toContainText(
      "Use streaming parser for Beta?",
    );
    await expect(batchSection.getByTestId("quick-batch-summary-card-opt-2")).toContainText(
      "Enable strict UTF-8 mode for Beta?",
    );

    // Choose non-default shared option ("reject") and resolve batch.
    await batchSection.getByLabel("Batch option").selectOption("reject");
    await batchSection.getByRole("button", { name: "Apply “Reject” (2)" }).click();
    await expect(page.getByRole("status")).toContainText("Applied “Reject” to 2 cards.");

    const batchReqs = hub.recorded("POST", "/api/v1/attention-inbox/batch-resolve");
    expect(batchReqs).toHaveLength(1);
    expect(batchReqs[0]?.body).toEqual({
      batch_group_id: "batch-choose",
      chosen_option_id: "reject",
      exclude_card_ids: [],
    });

    // Click Inspect on card-opt-1 to jump directly to Brief Workspace Implement tab scoped to proj-b / brief-b.
    await page.getByTestId("inspect-card-card-opt-1").click();
    await expect(page.getByTestId("pane-brief-workspace")).toBeVisible();
    await expect(page).toHaveURL(/#\/p\/proj-b\/b\/brief-b\/implement$/);
    await expect(page.getByTestId("topbar-breadcrumb")).toContainText("Beta");
    await expect(page.getByTestId("ticket-node-T5")).toBeVisible();
  });

  test("visual snapshots: inbox-dark-desktop, inbox-light-desktop, inbox-zh-desktop, and inbox-dark-mobile", async ({
    page,
  }) => {
    const fixedNow = Date.parse("2026-12-01T12:00:00.000Z");
    await page.clock.install({ time: fixedNow });
    await page.clock.pauseAt(fixedNow);

    const cardBatch1 = attentionCard({
      card_id: "card-b1",
      title: "Approve helper read-only query",
      question: "Allow `git_ro_query` on `crates/panel-protocol`?",
      created_at_ms: fixedNow - 120_000,
      priority_score: 72,
      priority: {
        business_priority: 2,
        downstream_blocked_count: 2,
        quick_win_speed: 2,
        stage_weight: 2,
        wait_age_ms: 120_000,
      },
    });
    const cardBatch2 = attentionCard({
      card_id: "card-b2",
      title: "Approve helper schema check",
      question: "Allow `schema_diff` verification?",
      created_at_ms: fixedNow - 90_000,
      priority_score: 64,
      priority: {
        business_priority: 2,
        downstream_blocked_count: 1,
        quick_win_speed: 2,
        stage_weight: 2,
        wait_age_ms: 90_000,
      },
    });
    const cardTier2 = attentionCard({
      card_id: "card-t2",
      title: "Tier 2 blocking gate: git push",
      tier: "tier_2",
      kind: "pre_flight_dirty_tree",
      created_at_ms: fixedNow - 300_000,
      priority_score: 98,
      priority: {
        business_priority: 3,
        downstream_blocked_count: 5,
        quick_win_speed: 1,
        stage_weight: 3,
        wait_age_ms: 300_000,
      },
      question: "Allow `git push origin panel/brief-1/integration`?",
      options: [
        { option_id: "tier2_approve", label: "Approve command", description: "Allow once" },
        { option_id: "tier2_deny", label: "Deny", description: "Block command" },
      ],
    });
    const batch = quickBatch({
      batch_group_id: "batch-1",
      card_ids: ["card-b1", "card-b2"],
    });

    await MockHub.install(page, {
      projects: [projectResponse({ project_id: "proj-1", name: "Panel" })],
      briefs: [briefSummary({ brief_id: "brief-1", project_id: "proj-1" })],
      cards: [cardTier2, cardBatch1, cardBatch2],
      batches: [batch],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await expect(page).toHaveScreenshot("inbox-dark-desktop.png");

    // Light mode desktop
    await page.getByTestId("workbench-sidebar").getByRole("button", { name: "Light" }).click();
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "light");
    await expect(page).toHaveScreenshot("inbox-light-desktop.png");

    // Back to Dark + Chinese zh-CN desktop
    await page.getByTestId("workbench-sidebar").getByRole("button", { name: "Dark" }).click();
    await page.getByTestId("workbench-sidebar").getByRole("button", { name: "中文" }).click();
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");
    await expect(page).toHaveScreenshot("inbox-zh-desktop.png");

    // Back to EN + Dark Mobile 390x844
    await page
      .getByTestId("workbench-sidebar")
      .getByRole("button", { name: "EN", exact: true })
      .click();
    await page.setViewportSize({ width: 390, height: 844 });
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth > window.innerWidth,
    );
    expect(overflow).toBe(false);
    await expect(page).toHaveScreenshot("inbox-dark-mobile.png");
  });
});
