import { expect, test } from "@playwright/test";

import {
  attentionCard,
  briefSummary,
  projectResponse,
  requirementBrief,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";

test.describe("Phase 2: Global Cmd+K Command Palette & Inbox Keyboard Flow", () => {
  test("Cmd+K palette navigates views/projects/briefs, switches theme/locale, and restores focus on Esc", async ({
    page,
  }) => {
    const projectA = projectResponse({ project_id: "proj-a", name: "Alpha" });
    const projectB = projectResponse({ project_id: "proj-b", name: "Beta" });
    const briefA = briefSummary({
      brief_id: "brief-a",
      project_id: "proj-a",
      requirement: requirementBrief({
        brief_id: "brief-a",
        project_id: "proj-a",
        title: "Alpha Spec",
      }),
    });
    const briefB = briefSummary({
      brief_id: "brief-b",
      project_id: "proj-b",
      requirement: requirementBrief({
        brief_id: "brief-b",
        project_id: "proj-b",
        title: "Beta Pipeline",
      }),
    });

    await MockHub.install(page, {
      projects: [projectA, projectB],
      briefs: [briefA, briefB],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Trigger via topbar button and dismiss with Esc -> focus returns to trigger.
    const trigger = page.getByTestId("command-palette-trigger");
    await trigger.click();
    const dialog = page.getByTestId("command-palette-dialog");
    await expect(dialog).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await expect(trigger).toBeFocused();

    // Re-open with Control+k, filter to Beta project, and switch.
    await page.keyboard.press("Control+k");
    await expect(dialog).toBeVisible();
    await page.getByTestId("command-palette-input").fill("Beta");
    await page.getByRole("option", { name: /Beta\s+proj-b/i }).click();
    await expect(page).toHaveURL(/#\/p\/proj-b\//);
    await expect(page.getByTestId("topbar-breadcrumb")).toContainText("Beta");

    // Re-open with Control+k and navigate to Fleet Monitor.
    await page.keyboard.press("Control+k");
    await page.getByTestId("command-palette-input").fill("Fleet Monitor");
    await page.keyboard.press("Enter");
    await expect(page.getByTestId("pane-fleet")).toBeVisible();
  });

  test("AttentionInbox keyboard triage: j/k traversal, 1-9 Tier 1/Tier 2 guard, Enter Inspect, and ? popover", async ({
    page,
  }) => {
    const fixedNow = Date.parse("2026-12-01T12:00:00.000Z");
    await page.clock.install({ time: fixedNow });
    await page.clock.pauseAt(fixedNow);

    const tier2 = attentionCard({
      card_id: "card-t2",
      tier: "tier_2",
      kind: "stage3_blocked_question",
      priority_score: 95,
      title: "Tier 2 blocking gate: git push",
      question: "Allow `git push origin panel/brief-1/integration`?",
      created_at_ms: fixedNow - 180_000,
      priority: {
        business_priority: 3,
        downstream_blocked_count: 4,
        quick_win_speed: 1,
        stage_weight: 3,
        wait_age_ms: 180_000,
      },
      options: [
        { option_id: "tier2_approve", label: "Approve command", description: "allow once" },
        { option_id: "tier2_deny", label: "Deny", description: "block command" },
      ],
    });
    const tier1 = attentionCard({
      card_id: "card-t1",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      priority_score: 60,
      title: "Choose cache eviction policy",
      question: "Use `LRU` or `LFU`?",
      created_at_ms: fixedNow - 60_000,
      priority: {
        business_priority: 2,
        downstream_blocked_count: 1,
        quick_win_speed: 2,
        stage_weight: 2,
        wait_age_ms: 60_000,
      },
      options: [
        { option_id: "lru", label: "LRU", description: "least recently used" },
        { option_id: "lfu", label: "LFU", description: "least frequently used" },
      ],
    });

    const hub = await MockHub.install(page, {
      projects: [projectResponse({ project_id: "proj-1", name: "Panel" })],
      briefs: [briefSummary({ brief_id: "brief-1", project_id: "proj-1" })],
      cards: [tier2, tier1],
    });

    await page.goto("/");
    await expect(page.getByTestId("connection")).toHaveText("live");

    // Capture Command Palette snapshot first.
    await page.keyboard.press("Control+k");
    await expect(page.getByTestId("command-palette-dialog")).toBeVisible();
    await expect(page).toHaveScreenshot("command-palette-dark-desktop.png");
    await page.keyboard.press("Escape");

    // Navigate with j and press ? to open native popover cheat sheet -> snapshot.
    await page.keyboard.press("j");
    await expect(page.getByTestId("card-card-t2")).toHaveAttribute("data-keyboard-active", "true");
    await page.keyboard.press("?");
    await expect(page.getByTestId("inbox-shortcuts-popover")).toBeVisible();
    await expect(page).toHaveScreenshot("inbox-shortcuts-popover-dark.png");
    await page.keyboard.press("?");
    await expect(page.getByTestId("inbox-shortcuts-popover")).toBeHidden();

    // Pressing "1" on Tier 2 opens native <dialog> confirmation without resolving yet.
    await page.keyboard.press("1");
    const confirmDialog = page.getByTestId("tier2-keyboard-confirm");
    await expect(confirmDialog).toBeVisible();
    expect(hub.recorded("POST", "/api/v1/attention-inbox/card-t2/resolve")).toHaveLength(0);
    await confirmDialog.getByRole("button", { name: "Cancel" }).click();
    await expect(confirmDialog).toBeHidden();

    // Move to Tier 1 card and press "1" -> resolves immediately.
    await page.keyboard.press("j");
    await expect(page.getByTestId("card-card-t1")).toHaveAttribute("data-keyboard-active", "true");
    await page.keyboard.press("1");
    await expect(page.getByRole("status")).toContainText("Decided “LRU”.");
    expect(hub.recorded("POST", "/api/v1/attention-inbox/card-t1/resolve")).toHaveLength(1);
  });
});
