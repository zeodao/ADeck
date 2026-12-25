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
import { selectTheme, toggleLocale } from "./support/nav";

test.describe("Action Decks (Attention Inbox)", () => {
  test("renders empty decks when no cards are open", async ({ page }) => {
    await MockHub.install(page, { cards: [] });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await expect(page.getByTestId("action-decks-view")).toBeVisible();
    await expect(page.getByTestId("deck-count-grant")).toHaveText("0");
    await expect(page.getByTestId("deck-count-spec")).toHaveText("0");
    await expect(page.getByTestId("deck-count-reply")).toHaveText("0");
    await expect(page.getByTestId("deck-count-batch")).toHaveText("0");
  });

  test("buckets cards into decks, enforces two-step tier_2 confirmation, and removes cards on SSE frames", async ({
    page,
  }) => {
    const lowCard = attentionCard({
      card_id: "card-low",
      title: "Low priority ask",
      priority_score: 12,
      kind: "stage3_blocked_question",
      question: "Which cache strategy?",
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
      options: [
        { option_id: "tier2_approve", label: "Approve command", description: "allow once" },
        { option_id: "tier2_deny", label: "Deny", description: "block execution" },
      ],
    });

    const hub = await MockHub.install(page, { cards: [lowCard, highCard] });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    await expect(page.getByTestId("deck-count-grant")).toHaveText("1");
    await expect(page.getByTestId("deck-count-batch")).toHaveText("1");
    await expect(page.getByTestId("deck-card-card-high")).toBeVisible();
    await expect(page.getByTestId("deck-card-card-low")).toBeVisible();

    // Tier 2 action opens native <dialog> without resolving first.
    await page.getByTestId("primary-action-card-high").click();
    expect(hub.recorded("POST", "/api/v1/attention-inbox/card-high/resolve")).toHaveLength(0);

    const dialog = page.getByTestId("tier2-confirm-dialog");
    await expect(dialog).toBeVisible();
    await dialog.getByRole("button", { name: /^Authorize$/ }).click();

    await expect
      .poll(() => hub.recorded("POST", "/api/v1/attention-inbox/card-high/resolve").length)
      .toBe(1);
    const [req] = hub.recorded("POST", "/api/v1/attention-inbox/card-high/resolve");
    expect(req?.csrfHeader).toBe("csrf-playwright-token");
    expect(req?.body).toEqual({ chosen_option_id: "tier2_approve" });

    // Card leaves DOM on attention_card_resolved SSE frame.
    await hub.emit("attention_card_resolved", {
      card_id: "card-high",
      card_kind: "pre_flight_dirty_tree",
      resolution: { chosen_option_id: "tier2_approve", decided_at_ms: Date.now() },
    });
    await expect(page.getByTestId("deck-card-card-high")).toBeHidden();

    // Remaining card leaves DOM on attention_card_superseded SSE frame.
    hub.cards = hub.cards.filter((card) => card.card_id !== "card-low");
    await hub.emit("attention_card_superseded", {
      card_id: "card-low",
      brief_id: "brief-1",
      proposal_round: 1,
      superseded_at_ms: Date.now(),
    });
    await expect(page.getByTestId("deck-card-card-low")).toBeHidden();
    await expect(page.getByTestId("deck-count-grant")).toHaveText("0");
    await expect(page.getByTestId("deck-count-batch")).toHaveText("0");
  });

  test("Quick Batch: resolves homogeneous tier_1 group sharing batch_group_id", async ({
    page,
  }) => {
    const card1 = attentionCard({
      card_id: "card-b1",
      kind: "stage3_blocked_question",
      batch_group_id: "batch-tier1",
      priority_score: 50,
    });
    const card2 = attentionCard({
      card_id: "card-b2",
      kind: "stage3_blocked_question",
      batch_group_id: "batch-tier1",
      priority_score: 40,
    });
    const card3 = attentionCard({
      card_id: "card-b3",
      kind: "stage3_blocked_question",
      batch_group_id: "batch-tier1",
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
    const batchButton = page.getByTestId("quick-batch-batch-tier1");
    await expect(batchButton).toBeVisible();
    await batchButton.click();

    await expect
      .poll(() => hub.recorded("POST", "/api/v1/attention-inbox/batch-resolve").length)
      .toBe(1);
    const [batchReq] = hub.recorded("POST", "/api/v1/attention-inbox/batch-resolve");
    expect(batchReq?.body).toEqual({
      batch_group_id: "batch-tier1",
      chosen_option_id: "approve",
    });
  });

  test("SSE disconnect enters reconnecting and heals missed cards on reconnect", async ({
    page,
  }) => {
    const card1 = attentionCard({
      card_id: "card-1",
      kind: "stage3_blocked_question",
      question: "Initial card",
    });
    const card2 = attentionCard({
      card_id: "card-2",
      kind: "stage3_blocked_question",
      question: "Healed card after reconnect",
    });
    const hub = await MockHub.install(page, { cards: [card1] });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await expect(page.getByTestId("deck-card-card-1")).toBeVisible();

    hub.cards = [card2];
    await hub.dropStream();

    await expect(page.getByTestId("connection")).toHaveText("reconnecting");
    await expect(page.getByTestId("connection")).toHaveText("live", { timeout: 5_000 });
    await expect(page.getByTestId("deck-card-card-1")).toBeHidden();
    await expect(page.getByTestId("deck-card-card-2")).toBeVisible();
  });

  test("Inspect jumps directly to Brief Workspace Implement tab for scoped card", async ({
    page,
  }) => {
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
      question: "Use streaming parser for Beta?",
      priority_score: 60,
    });

    await MockHub.install(page, {
      projects: [projectB],
      briefs: [briefB],
      tickets: { "brief-b": [ticketResponse({ ticket_id: "T5" })] },
      cards: [card1],
    });

    await page.goto("/");
    await page.getByTestId("inspect-card-card-opt-1").click();
    await expect(page.getByTestId("pane-brief-workspace")).toBeVisible();
    await expect(page).toHaveURL(/#\/p\/proj-b\/b\/brief-b\/implement$/);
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
      kind: "stage3_blocked_question",
      batch_group_id: "batch-1",
      question: "Allow `git_ro_query` on `crates/panel-protocol`?",
      created_at_ms: fixedNow - 120_000,
      priority_score: 72,
    });
    const cardBatch2 = attentionCard({
      card_id: "card-b2",
      kind: "stage3_blocked_question",
      batch_group_id: "batch-1",
      question: "Allow `schema_diff` verification?",
      created_at_ms: fixedNow - 90_000,
      priority_score: 64,
    });
    const cardTier2 = attentionCard({
      card_id: "card-t2",
      tier: "tier_2",
      kind: "pre_flight_dirty_tree",
      created_at_ms: fixedNow - 300_000,
      priority_score: 98,
      question: "Allow `git push origin panel/brief-1/integration`?",
      options: [
        { option_id: "tier2_approve", label: "Approve command", description: "Allow once" },
        { option_id: "tier2_deny", label: "Deny", description: "Block command" },
      ],
    });

    await MockHub.install(page, {
      projects: [projectResponse({ project_id: "proj-1", name: "Panel" })],
      briefs: [briefSummary({ brief_id: "brief-1", project_id: "proj-1" })],
      cards: [cardTier2, cardBatch1, cardBatch2],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");
    await expect(page).toHaveScreenshot("inbox-dark-desktop.png");

    await selectTheme(page, "Light");
    await page.keyboard.press("Escape");
    await expect(page.locator('meta[name="color-scheme"]')).toHaveAttribute("content", "light");
    await expect(page).toHaveScreenshot("inbox-light-desktop.png");

    await selectTheme(page, "Dark");
    await toggleLocale(page);
    await page.keyboard.press("Escape");
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");
    await expect(page).toHaveScreenshot("inbox-zh-desktop.png");

    await toggleLocale(page);
    await page.keyboard.press("Escape");
    await page.setViewportSize({ width: 390, height: 844 });
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth > window.innerWidth,
    );
    expect(overflow).toBe(false);
    await expect(page).toHaveScreenshot("inbox-dark-mobile.png");
  });
});
