import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import type { ImplementFlowLedgerSnapshot } from "../src/api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_STAGE4_REJECT_AND_REWORK,
} from "../src/api/hub_rest";
import {
  AcceptanceGuideCard,
  ImplementFlowLedgerPanel,
  Stage4Review,
} from "../src/components/dag";
import { i18n } from "../src/i18n";
import { acceptanceBundle, attentionCard } from "./support/fixtures";

function makeLedger(
  overrides: Partial<ImplementFlowLedgerSnapshot> = {},
): ImplementFlowLedgerSnapshot {
  return {
    brief_id: "brief-1",
    updated_at_ms: 1_700_000_000_000,
    state: "complete",
    integration_branch: "panel/brief-1/integration",
    tickets: [],
    final_review_status: "ready",
    active_summary: "",
    notes_excerpt: "",
    acceptance_gate: null,
    acceptance_guide_excerpt: "",
    ...overrides,
  };
}

const SAMPLE_GUIDE = [
  "# Acceptance Guide",
  "## Module: Stage 4 Review",
  "- [ ] Open Accept tab and confirm guide card is expanded",
  "- [x] Verify pre-checked item honors initial markdown state",
  "```sh",
  "- [ ] should not count inside code fence",
  "```",
].join("\n");

beforeEach(async () => {
  localStorage.clear();
  await i18n.changeLanguage("en");
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  localStorage.clear();
});

describe("AcceptanceGuideCard", () => {
  test("toggles GFM task-list checkboxes, updates progress badge, persists across remount, and resets on headKey change", async () => {
    const user = userEvent.setup();
    const { unmount } = render(
      <AcceptanceGuideCard
        content={SAMPLE_GUIDE}
        briefId="brief-1"
        headKey="sha-aaa"
        defaultOpen
        testId="guide-card"
      />,
    );

    const progress = screen.getByTestId("guide-card-progress");
    expect(progress).toHaveTextContent("Verified 1/2");

    const cb0 = screen.getByTestId("guide-card-checkbox-0") as HTMLInputElement;
    const cb1 = screen.getByTestId("guide-card-checkbox-1") as HTMLInputElement;
    expect(cb0.checked).toBe(false);
    expect(cb1.checked).toBe(true);

    // Code-fence item must not create a third checkbox
    expect(screen.queryByTestId("guide-card-checkbox-2")).toBeNull();

    // Check first, uncheck second -> still 1/2, then check second -> 2/2
    await user.click(cb0);
    expect(cb0.checked).toBe(true);
    expect(progress).toHaveTextContent("Verified 2/2");

    await user.click(cb1);
    expect(cb1.checked).toBe(false);
    expect(progress).toHaveTextContent("Verified 1/2");

    expect(localStorage.getItem("panel-acceptance-guide:brief-1:sha-aaa")).toBe("[0]");

    unmount();

    // Remount with same headKey restores persisted state
    const { rerender } = render(
      <AcceptanceGuideCard
        content={SAMPLE_GUIDE}
        briefId="brief-1"
        headKey="sha-aaa"
        defaultOpen
        testId="guide-card"
      />,
    );
    expect((screen.getByTestId("guide-card-checkbox-0") as HTMLInputElement).checked).toBe(true);
    expect((screen.getByTestId("guide-card-checkbox-1") as HTMLInputElement).checked).toBe(false);
    expect(screen.getByTestId("guide-card-progress")).toHaveTextContent("Verified 1/2");

    // Changing headKey (e.g. after Rework) reads a fresh checklist honoring markdown defaults
    rerender(
      <AcceptanceGuideCard
        content={SAMPLE_GUIDE}
        briefId="brief-1"
        headKey="sha-bbb"
        defaultOpen
        testId="guide-card"
      />,
    );
    expect((screen.getByTestId("guide-card-checkbox-0") as HTMLInputElement).checked).toBe(false);
    expect((screen.getByTestId("guide-card-checkbox-1") as HTMLInputElement).checked).toBe(true);
    expect(screen.getByTestId("guide-card-progress")).toHaveTextContent("Verified 1/2");
  });

  test("falls back to in-memory state when localStorage throws or contains corrupted JSON", async () => {
    localStorage.setItem("panel-acceptance-guide:brief-1:sha-bad", "{not-json");
    const setItemSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("QuotaExceededError");
    });

    const user = userEvent.setup();
    render(
      <AcceptanceGuideCard
        content={SAMPLE_GUIDE}
        briefId="brief-1"
        headKey="sha-bad"
        defaultOpen
        testId="guide-fallback"
      />,
    );

    expect(screen.getByTestId("guide-fallback-progress")).toHaveTextContent("Verified 1/2");
    await user.click(screen.getByTestId("guide-fallback-checkbox-0"));
    expect(screen.getByTestId("guide-fallback-progress")).toHaveTextContent("Verified 2/2");
    expect(setItemSpy).toHaveBeenCalled();
  });

  test("hides progress badge when there are no task items and wraps headings in downgrade class", () => {
    const { container } = render(
      <AcceptanceGuideCard
        content="# Top Title\n\nPlain verification paragraph with no checkboxes."
        briefId="brief-1"
        headKey="sha-none"
        defaultOpen
        testId="guide-no-tasks"
      />,
    );
    expect(screen.queryByTestId("guide-no-tasks-progress")).toBeNull();
    const mdRoot = container.querySelector(".panel-acceptance-guide");
    expect(mdRoot).not.toBeNull();
    expect(mdRoot?.querySelector("h1")).toHaveTextContent("Top Title");
  });

  test("renders Expand toggle for long content without nested overflow-y-auto container", () => {
    const longContent = Array.from(
      { length: 30 },
      (_, idx) => `- [ ] Step ${idx + 1}: run check #${idx + 1}`,
    ).join("\n");

    const { container } = render(
      <AcceptanceGuideCard
        content={longContent}
        briefId="brief-1"
        headKey="sha-long"
        defaultOpen
        testId="guide-long"
      />,
    );

    expect(screen.getByTestId("guide-long-markdown-toggle")).toBeVisible();
    expect(container.querySelector(".overflow-y-auto")).toBeNull();
  });

  test("acceptLink fires callback without toggling disclosure state", () => {
    const onOpenAccept = vi.fn();
    render(
      <AcceptanceGuideCard
        content={SAMPLE_GUIDE}
        briefId="brief-1"
        headKey="sha-link"
        defaultOpen={false}
        testId="guide-link"
        acceptLink={onOpenAccept}
      />,
    );

    const details = screen.getByTestId("guide-link") as HTMLDetailsElement;
    expect(details.open).toBe(false);
    fireEvent.click(screen.getByTestId("guide-link-open-accept"));
    expect(onOpenAccept).toHaveBeenCalledTimes(1);
    expect(details.open).toBe(false);
  });

  test("renders Chinese copy when language is zh-CN", async () => {
    await i18n.changeLanguage("zh-CN");
    render(
      <AcceptanceGuideCard
        content={SAMPLE_GUIDE}
        briefId="brief-1"
        headKey="sha-zh"
        defaultOpen
        testId="guide-zh"
        acceptLink={() => {}}
      />,
    );

    expect(screen.getByText("验收指南")).toBeVisible();
    expect(screen.getByTestId("guide-zh-progress")).toHaveTextContent("已验 1/2");
    expect(screen.getByTestId("guide-zh-open-accept")).toHaveTextContent("去验收页");
  });
});

describe("ImplementFlowLedgerPanel acceptance guide rules", () => {
  test("hides card when acceptance_guide_excerpt is empty or omitted", () => {
    const legacy = makeLedger();
    delete legacy.acceptance_guide_excerpt;
    render(
      <ImplementFlowLedgerPanel
        ledger={legacy}
        sessions={[]}
        client={undefined}
        stage="implement"
        briefId="brief-1"
      />,
    );
    expect(screen.queryByTestId("implement-flow-acceptance-guide")).toBeNull();
  });

  test("starts collapsed when implement + running", () => {
    render(
      <ImplementFlowLedgerPanel
        ledger={makeLedger({ state: "running", acceptance_guide_excerpt: SAMPLE_GUIDE })}
        sessions={[]}
        client={undefined}
        stage="implement"
        briefId="brief-1"
      />,
    );
    const details = screen.getByTestId("implement-flow-acceptance-guide") as HTMLDetailsElement;
    expect(details.open).toBe(false);
    expect(screen.queryByTestId("implement-flow-acceptance-guide-open-accept")).toBeNull();
  });

  test("starts open when implement + complete", () => {
    render(
      <ImplementFlowLedgerPanel
        ledger={makeLedger({ state: "complete", acceptance_guide_excerpt: SAMPLE_GUIDE })}
        sessions={[]}
        client={undefined}
        stage="implement"
        briefId="brief-1"
      />,
    );
    const details = screen.getByTestId("implement-flow-acceptance-guide") as HTMLDetailsElement;
    expect(details.open).toBe(true);
    expect(screen.queryByTestId("implement-flow-acceptance-guide-open-accept")).toBeNull();
  });

  test("starts collapsed with open-accept link when accept + complete", () => {
    const onOpenAccept = vi.fn();
    render(
      <ImplementFlowLedgerPanel
        ledger={makeLedger({ state: "complete", acceptance_guide_excerpt: SAMPLE_GUIDE })}
        sessions={[]}
        client={undefined}
        stage="accept"
        briefId="brief-1"
        onOpenAccept={onOpenAccept}
      />,
    );
    const details = screen.getByTestId("implement-flow-acceptance-guide") as HTMLDetailsElement;
    expect(details.open).toBe(false);
    fireEvent.click(screen.getByTestId("implement-flow-acceptance-guide-open-accept"));
    expect(onOpenAccept).toHaveBeenCalledTimes(1);
  });
});

describe("Stage4Review acceptance guide rules", () => {
  const openCard = attentionCard({
    card_id: "card-s4",
    brief_id: "brief-1",
    kind: "stage4_sign_off",
    options: [
      { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Sign-off & Merge", description: "merge" },
      { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Accept & Tag", description: "tag" },
      { option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK, label: "Reject & Rework", description: "rework" },
    ],
  });
  const bundle = acceptanceBundle({ brief_id: "brief-1" });

  test("renders non-empty acceptance guide open by default", () => {
    render(
      <Stage4Review
        card={openCard}
        bundle={bundle}
        client={undefined}
        ledger={makeLedger({ acceptance_guide_excerpt: SAMPLE_GUIDE })}
      />,
    );
    const details = screen.getByTestId("stage4-acceptance-guide") as HTMLDetailsElement;
    expect(details.open).toBe(true);
    expect(screen.queryByTestId("stage4-acceptance-guide-empty")).toBeNull();
  });

  test("does not show empty notice when ledger is missing, not complete, or readOnly", () => {
    const { rerender } = render(
      <Stage4Review card={openCard} bundle={bundle} client={undefined} ledger={null} />,
    );
    expect(screen.queryByTestId("stage4-acceptance-guide-empty")).toBeNull();

    rerender(
      <Stage4Review
        card={openCard}
        bundle={bundle}
        client={undefined}
        ledger={makeLedger({ state: "running", acceptance_guide_excerpt: "" })}
      />,
    );
    expect(screen.queryByTestId("stage4-acceptance-guide-empty")).toBeNull();

    rerender(
      <Stage4Review
        card={undefined}
        bundle={bundle}
        client={undefined}
        ledger={makeLedger({ state: "complete", acceptance_guide_excerpt: "" })}
      />,
    );
    expect(screen.queryByTestId("stage4-acceptance-guide-empty")).toBeNull();
  });

  test("shows non-blocking empty notice when ledger is complete, guide is empty, and card is open", () => {
    render(
      <Stage4Review
        card={openCard}
        bundle={bundle}
        client={{ resolveCard: vi.fn() } as never}
        ledger={makeLedger({ state: "complete", acceptance_guide_excerpt: "   " })}
      />,
    );
    expect(screen.getByTestId("stage4-acceptance-guide-empty")).toBeVisible();
    expect(screen.getByRole("button", { name: "Sign-off & Merge" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Accept & Tag" })).toBeEnabled();
    expect(screen.getByTestId("stage4-rework-button")).toBeDisabled(); // requires feedback text
  });
});
