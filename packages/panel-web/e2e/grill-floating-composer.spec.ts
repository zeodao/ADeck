import { expect, test } from "@playwright/test";

import type { ResolveCardRequest } from "../src/api/hub_rest";

const CARD_OPTION_REPLY_GRILL = "reply_grill";
const CARD_OPTION_WRAP_UP_GRILL = "wrap_up_grill";
const CARD_OPTION_APPROVE_AND_FREEZE = "approve_and_freeze";
const CARD_OPTION_RETURN_TO_GRILL = "return_to_grill";
import {
  attentionCard,
  briefSummary,
  projectResponse,
  roundResponse,
} from "../test/support/fixtures";
import { MockHub } from "./support/mock_hub";

function makeMultiQuestionRound() {
  return roundResponse({
    round: 1,
    grill_round: 2,
    chat_turns: [
      {
        turn_index: 1,
        role: "assistant",
        content: "Initial repository scan completed.",
        created_at_ms: 1_700_000_000_000,
      },
      {
        turn_index: 2,
        role: "commander",
        content: "Please check `tokens.css` and propose options.",
        created_at_ms: 1_700_000_060_000,
      },
      {
        turn_index: 3,
        role: "assistant",
        content: [
          "### Repository Findings",
          "",
          "```ts",
          "const theme = 'tokens.css';",
          "```",
          "",
          "| Area | Status |",
          "| --- | --- |",
          "| CSS | Ready |",
          "",
          "❓ **Q1** - **Scope Boundary**: Keep changes strictly in `panel-web`?",
          "",
          "> ➡️ **Recommendation**: Yes, keep `panel-protocol` untouched.",
          "",
          "❓ **Q2** - **Mobile Layout**: Where should the floating dock sit?",
          "",
          "➡️ Position above the 4-tab mobile navigation bar.",
        ].join("\n"),
        created_at_ms: 1_700_000_120_000,
      },
    ],
  });
}

test.describe("Grill reading, per-question reply, and floating dock", () => {
  test("desktop: multi-question gate, adopt/rediscuss, preview, reload persistence, and wrap-up confirm", async ({
    page,
  }) => {
    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage: "specify",
      stage2_substate: "wait_grill_answer",
      active_round: 1,
    });
    const round = makeMultiQuestionRound();
    const grillCard = attentionCard({
      card_id: "card-grill-1",
      project_id: "proj-1",
      brief_id: "brief-1",
      kind: "stage2_grill",
      question: round.chat_turns?.[2]?.content ?? "",
      options: [
        { option_id: CARD_OPTION_REPLY_GRILL, label: "Send Reply", description: "Continue" },
        { option_id: CARD_OPTION_WRAP_UP_GRILL, label: "Wrap Up", description: "Finalize" },
      ],
    });

    const hub = await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": round },
      cards: [grillCard],
    });

    await page.goto("/#/p/proj-1/b/brief-1");

    // 1. Brief peek & history auto-collapse & code copy button
    const briefPeek = page.getByTestId("specify-brief-peek");
    await expect(briefPeek).toBeVisible();
    await briefPeek.locator("summary").click();
    await expect(briefPeek).toContainText(brief.requirement.goal);

    await expect(page.getByTestId("grill-turn-toggle-1")).toHaveAttribute("aria-expanded", "false");
    await page.getByTestId("grill-toggle-all-turns").click();
    await expect(page.getByTestId("grill-turn-toggle-1")).toHaveAttribute("aria-expanded", "true");

    await expect(page.getByRole("button", { name: "Copy code" })).toBeVisible();

    // 2. Mandatory all-questions gate: Q1 filled, Q2 empty -> buttons disabled
    const sendBtn = page.getByTestId("grill-send-reply-btn");
    const wrapBtn = page.getByTestId("grill-wrap-up-btn");
    await expect(sendBtn).toBeDisabled();
    await expect(wrapBtn).toBeDisabled();

    await page.getByTestId("grill-adopt-rec-Q1").click();
    const q1Input = page.getByTestId("grill-question-input-Q1");
    await q1Input.press("End");
    await q1Input.type(" Confirmed.");

    await expect(sendBtn).toBeDisabled();
    await expect(wrapBtn).toBeDisabled();

    // 3. Fill Q2 via Needs rediscussion + reason -> gate unlocks
    await page.getByTestId("grill-rediscuss-Q2").click();
    const q2Input = page.getByTestId("grill-question-input-Q2");
    await q2Input.press("End");
    await q2Input.type(" Need 390px verification.");

    await expect(sendBtn).toBeEnabled();
    await expect(wrapBtn).toBeEnabled();

    // 4. Preview assembled markdown
    await page.getByTestId("grill-preview-toggle-btn").click();
    const preview = page.getByTestId("grill-assembled-preview");
    await expect(preview).toContainText("Q1");
    await expect(preview).toContainText("Confirmed.");
    await expect(preview).toContainText("Q2");
    await expect(preview).toContainText("Need 390px verification.");
    await expect(preview).not.toContainText("Scope Boundary");
    await expect(preview).not.toContainText("Mobile Layout");

    // 5. Reload page and verify localStorage draft persists
    await page.reload();
    await expect(page.getByTestId("grill-question-input-Q1")).toHaveValue(/Confirmed\./);
    await expect(page.getByTestId("grill-question-input-Q2")).toHaveValue(/Need 390px verification\./);

    // 6. Wrap up opens ConfirmDialog and submits assembled note, clearing draft
    await page.getByTestId("grill-wrap-up-btn").click();
    await expect(page.getByTestId("grill-wrap-up-confirm")).toBeVisible();
    await page.getByRole("button", { name: "Confirm Wrap Up" }).click();

    await expect
      .poll(() => hub.recorded("POST", "/api/v1/attention-inbox/card-grill-1/resolve").length)
      .toBe(1);
    const req = hub.recorded("POST", "/api/v1/attention-inbox/card-grill-1/resolve")[0]
      ?.body as ResolveCardRequest;
    expect(req.chosen_option_id).toBe(CARD_OPTION_WRAP_UP_GRILL);
    expect(req.note).toContain("### Q1");
    expect(req.note).toContain("### Q2");
    expect(req.note).not.toContain("Scope Boundary");
    expect(req.note).not.toContain("Mobile Layout");

    await expect
      .poll(() =>
        page.evaluate(() => localStorage.getItem("panel:grill-draft:brief-1:r1")),
      )
      .toBeNull();
  });

  test("mobile 390x844: zero horizontal overflow, dock clears bottom nav, and compacts on question focus", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 844 });

    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage: "specify",
      stage2_substate: "wait_grill_answer",
      active_round: 1,
    });
    const round = makeMultiQuestionRound();
    const grillCard = attentionCard({
      card_id: "card-grill-1",
      project_id: "proj-1",
      brief_id: "brief-1",
      kind: "stage2_grill",
      question: round.chat_turns?.[2]?.content ?? "",
      options: [
        { option_id: CARD_OPTION_REPLY_GRILL, label: "Send Reply", description: "Continue" },
        { option_id: CARD_OPTION_WRAP_UP_GRILL, label: "Wrap Up", description: "Finalize" },
      ],
    });

    await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": round },
      cards: [grillCard],
    });

    await page.goto("/#/p/proj-1/b/brief-1");

    // No horizontal overflow
    const scrollWidth = await page.evaluate(() => document.documentElement.scrollWidth);
    expect(scrollWidth).toBeLessThanOrEqual(390);

    // Dock sits above bottom nav without overlapping
    const dock = page.getByTestId("grill-composer");
    await expect(dock).toBeVisible();
    const nav = page.locator("nav[aria-label]").last();
    const dockBox = await dock.boundingBox();
    const navBox = await nav.boundingBox();
    expect(dockBox).not.toBeNull();
    expect(navBox).not.toBeNull();
    if (dockBox && navBox) {
      expect(dockBox.y + dockBox.height).toBeLessThanOrEqual(navBox.y + 2);
    }

    // Focusing Q1 input compacts dock to single-line status bar on mobile
    await page.getByTestId("grill-question-input-Q1").focus();
    await expect(page.getByTestId("grill-mobile-compact-bar")).toBeVisible();

    // Last question input is visible & clickable when scrolled into view
    const q2Input = page.getByTestId("grill-question-input-Q2");
    await q2Input.scrollIntoViewIfNeeded();
    await expect(q2Input).toBeVisible();
  });

  test("SpecSnapshotGatePanel jump nav + diff + floating dock, and AttentionInbox multi-question routing", async ({
    page,
  }) => {
    const project = projectResponse({ project_id: "proj-1", name: "Panel" });
    const brief = briefSummary({
      brief_id: "brief-1",
      project_id: "proj-1",
      stage: "specify",
      stage2_substate: "wait_decision",
      active_round: 1,
    });
    const round = roundResponse({
      round: 1,
      spec_snapshot: {
        brief_id: "brief-1",
        proposal_round: 1,
        head_commit_sha: "abc1234",
        integration_branch: "panel/brief-1",
        spec_path: ".scratch/feat/spec.md",
        spec_markdown: "# Spec Title\n\n- Requirement 1",
        domain_doc_commit_sha: "def56789",
        domain_doc_diff: [
          "diff --git a/GLOSSARY.md b/GLOSSARY.md",
          "--- a/GLOSSARY.md",
          "+++ b/GLOSSARY.md",
          "@@ -1,1 +1,2 @@",
          " # Glossary",
          "+- Term: Meaning",
        ].join("\n"),
        tickets: [
          {
            number: "01",
            slug: "core",
            path: ".scratch/feat/issues/01-core.md",
            title: "Core",
            status: "ready-for-agent",
            blocked_by: [],
            markdown: "## Core ticket",
          },
        ],
      },
    });
    const gateCard = attentionCard({
      card_id: "card-gate-1",
      project_id: "proj-1",
      brief_id: "brief-1",
      kind: "stage2_spec_gate",
      options: [
        { option_id: CARD_OPTION_APPROVE_AND_FREEZE, label: "Approve", description: "" },
        { option_id: CARD_OPTION_RETURN_TO_GRILL, label: "Return", description: "" },
      ],
    });
    const multiQGrillCard = attentionCard({
      card_id: "card-grill-multi",
      project_id: "proj-1",
      brief_id: "brief-1",
      kind: "stage2_grill",
      question: "❓ **Q1** - **A**: foo\n❓ **Q2** - **B**: bar",
      options: [
        { option_id: CARD_OPTION_REPLY_GRILL, label: "Reply", description: "" },
      ],
    });

    await MockHub.install(page, {
      projects: [project],
      briefs: [brief],
      rounds: { "brief-1": round },
      cards: [multiQGrillCard, gateCard],
    });

    // Check Action Decks `spec` deck multi-question routing (expand spec deck if multiple cards)
    await page.goto("/");
    await page.getByTestId("deck-expand-spec").click();
    await expect(page.getByTestId("deck-card-card-grill-multi")).toBeVisible();
    await expect(page.getByTestId("reply-input-card-grill-multi")).toHaveCount(0);
    await page.getByTestId("inspect-card-card-grill-multi").click();

    // Check SpecSnapshotGatePanel jump nav, unified diff, and floating decision bar
    await expect(page.getByTestId("snapshot-jump-nav")).toBeVisible();
    await expect(page.getByTestId("snapshot-unified-diff")).toContainText("+1 additions");
    await expect(page.getByTestId("snapshot-decision-bar")).toBeVisible();
  });
});
