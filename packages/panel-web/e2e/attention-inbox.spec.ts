import { expect, test } from "@playwright/test";

import {
  attentionCard,
  briefSummary,
  projectResponse,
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
    await expect(page.getByTestId("deck-count-spec")).toHaveText("0");
    await expect(page.getByTestId("deck-count-reply")).toHaveText("0");
    await expect(page.getByTestId("deck-count-accept")).toHaveText("0");
    await expect(page.getByTestId("deck-count-notice")).toHaveText("0");
  });

  test("buckets cards into spec/reply/accept/notice decks, opens drawer for multi-option cards, supports custom_decision, and removes cards on SSE frames", async ({
    page,
  }) => {
    const specGateCard = attentionCard({
      card_id: "card-spec",
      title: "Stage 2 spec gate",
      tier: "tier_2",
      kind: "stage2_spec_gate",
      priority_score: 90,
      options: [
        { option_id: "approve_and_freeze", label: "Approve & Freeze", description: "freeze spec" },
        { option_id: "return_to_grill", label: "Return to Grill", description: "revise" },
      ],
    });
    const questionCard = attentionCard({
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
    const signOffCard = attentionCard({
      card_id: "card-high",
      title: "Stage 4 acceptance",
      tier: "tier_2",
      kind: "stage4_sign_off",
      priority_score: 95,
      options: [
        { option_id: "accept_and_merge", label: "Accept & Merge", description: "merge branch" },
        { option_id: "stage4_reject_and_rework", label: "Rework", description: "send back" },
      ],
    });

    const hub = await MockHub.install(page, { cards: [specGateCard, questionCard, signOffCard] });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    await expect(page.getByTestId("deck-count-spec")).toHaveText("1");
    await expect(page.getByTestId("deck-count-accept")).toHaveText("1");
    await expect(page.getByTestId("deck-count-reply")).toHaveText("1");
    await expect(page.getByTestId("deck-card-card-spec")).toBeVisible();
    await expect(page.getByTestId("deck-card-card-high")).toBeVisible();
    await expect(page.getByTestId("deck-card-card-low")).toBeVisible();

    // Stage 2 spec gate opens DeckContextDrawer without blind-firing options[0].
    await page.getByTestId("primary-action-card-spec").click();
    await expect(page.getByTestId("deck-context-drawer")).toBeVisible();
    await page.getByTestId("drawer-close-btn").click();
    await expect(page.getByTestId("deck-context-drawer")).toBeHidden();
    expect(hub.recorded("POST", "/api/v1/attention-inbox/card-spec/resolve")).toHaveLength(0);

    // Multi-option Stage 4 card opens DeckContextDrawer; merge triggers destructive <dialog>.
    await page.getByTestId("primary-action-card-high").click();
    await expect(page.getByTestId("deck-context-drawer")).toBeVisible();
    await page.getByTestId("drawer-option-accept_and_merge").click();
    expect(hub.recorded("POST", "/api/v1/attention-inbox/card-high/resolve")).toHaveLength(0);

    const dialog = page.getByTestId("destructive-action-dialog");
    await expect(dialog).toBeVisible();
    await dialog.getByRole("button", { name: /^Confirm Merge$/ }).click();

    await expect
      .poll(() => hub.recorded("POST", "/api/v1/attention-inbox/card-high/resolve").length)
      .toBe(1);
    const [req] = hub.recorded("POST", "/api/v1/attention-inbox/card-high/resolve");
    expect(req?.csrfHeader).toBe("csrf-playwright-token");
    expect(req?.body).toEqual({ chosen_option_id: "accept_and_merge" });

    // Card leaves DOM on attention_card_resolved SSE frame.
    await hub.emit("attention_card_resolved", {
      card_id: "card-high",
      card_kind: "stage4_sign_off",
      resolution: { chosen_option_id: "accept_and_merge", decided_at_ms: Date.now() },
    });
    await expect(page.getByTestId("deck-card-card-high")).toBeHidden();

    // Multi-option question card opens drawer and supports mutually exclusive custom_decision.
    await page.getByTestId("primary-action-card-low").click();
    await expect(page.getByTestId("deck-context-drawer")).toBeVisible();
    await page
      .getByTestId("drawer-custom-decision-input")
      .fill("Use embedded SQLite WAL cache instead.");
    await page.getByTestId("drawer-custom-decision-submit").click();
    await expect
      .poll(() => hub.recorded("POST", "/api/v1/attention-inbox/card-low/resolve").length)
      .toBe(1);
    expect(hub.recorded("POST", "/api/v1/attention-inbox/card-low/resolve")[0]?.body).toEqual({
      chosen_option_id: "custom_decision",
      note: "Use embedded SQLite WAL cache instead.",
    });

    // Remaining card leaves DOM on attention_card_superseded SSE frame.
    hub.cards = hub.cards.filter((card) => card.card_id !== "card-low");
    await hub.emit("attention_card_superseded", {
      card_id: "card-low",
      brief_id: "brief-1",
      proposal_round: 1,
      superseded_at_ms: Date.now(),
    });
    await expect(page.getByTestId("deck-card-card-low")).toBeHidden();
    await expect(page.getByTestId("deck-count-accept")).toHaveText("0");
    await expect(page.getByTestId("deck-count-reply")).toHaveText("0");
  });

  test("Notice deck bulk clear sends dismiss-notices while keeping alerts visible", async ({
    page,
  }) => {
    const noticeCard = attentionCard({
      card_id: "card-n1",
      kind: "unmanaged_notification",
      priority_score: 20,
      options: [{ option_id: "dismiss_notice", label: "Dismiss", description: "" }],
    });
    const alertCard = attentionCard({
      card_id: "card-alert",
      kind: "worker_offline",
      priority_score: 80,
      options: [{ option_id: "ack_worker_offline", label: "Acknowledge", description: "" }],
    });
    const longToolCard = attentionCard({
      card_id: "card-long-tool",
      kind: "unmanaged_long_tool",
      priority_score: 70,
      options: [{ option_id: "snooze_long_tool", label: "Snooze", description: "" }],
    });
    const cleanupCard = attentionCard({
      card_id: "card-cleanup",
      kind: "worktree_cleanup_failed",
      priority_score: 60,
      options: [
        { option_id: "retry_worktree_cleanup", label: "Retry", description: "" },
        { option_id: "dismiss_worktree_cleanup", label: "Dismiss", description: "" },
      ],
    });

    const hub = await MockHub.install(page, {
      cards: [noticeCard, alertCard, longToolCard, cleanupCard],
    });
    const dismissRequests: Array<{ csrf: string | undefined; body: unknown }> = [];
    await page.route("**/api/v1/attention-inbox/dismiss-notices", async (route) => {
      const req = route.request();
      dismissRequests.push({
        csrf: req.headers()["x-csrf-token"],
        body: req.postDataJSON(),
      });
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ resolved_card_ids: ["card-n1"] }),
      });
      await hub.emit("attention_card_resolved", {
        card_id: "card-n1",
        card_kind: "unmanaged_notification",
        resolution: { chosen_option_id: "dismiss_notice", decided_at_ms: Date.now() },
      });
    });

    await page.goto("/");
    await expect(page.getByTestId("deck-count-notice")).toHaveText("4");
    const clearButton = page.getByTestId("dismiss-all-notices-btn");
    await expect(clearButton).toBeVisible();
    await clearButton.click();

    await expect(page.getByTestId("deck-count-notice")).toHaveText("3");
    await expect(page.getByTestId("deck-card-card-alert")).toBeVisible();
    await expect(page.getByTestId("deck-card-card-n1")).toBeHidden();
    expect(dismissRequests).toHaveLength(1);
    expect(dismissRequests[0]?.csrf).toBe("csrf-playwright-token");
    expect(dismissRequests[0]?.body).toEqual({});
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
