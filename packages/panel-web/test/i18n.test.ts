import { act, cleanup, render, screen } from "@testing-library/react";
import { createElement } from "react";
import { useTranslation } from "react-i18next";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  LOCALE_STORAGE_KEY,
  detectInitialLocale,
  i18n,
  parseLocale,
  setLocale,
  useLocale,
} from "../src/i18n";
import { en } from "../src/i18n/locales/en";
import { zhCN } from "../src/i18n/locales/zh-CN";

function LocaleProbe() {
  const { t } = useTranslation();
  const { locale, setLocale: updateLocale } = useLocale();
  return createElement(
    "div",
    null,
    createElement("span", { "data-testid": "locale" }, locale),
    createElement("span", { "data-testid": "nav-inbox" }, t("shell.views.inbox")),
    createElement("span", { "data-testid": "fast-track" }, t("spec.stage1.fastTrackLabel")),
    createElement("button", { type: "button", onClick: () => updateLocale("zh-CN") }, "中文"),
    createElement("button", { type: "button", onClick: () => updateLocale("en") }, "EN"),
  );
}

describe("i18n localization", () => {
  beforeEach(() => {
    setLocale("en");
    localStorage.clear();
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    setLocale("en");
  });

  test("resolves zh* browser languages to zh-CN and falls back to en", () => {
    expect(parseLocale("zh-CN")).toBe("zh-CN");
    expect(parseLocale("zh-TW")).toBe("zh-CN");
    expect(parseLocale("zh")).toBe("zh-CN");
    expect(parseLocale("en-US")).toBe("en");
    expect(parseLocale("fr-FR")).toBeNull();

    vi.spyOn(navigator, "language", "get").mockReturnValue("zh-CN");
    expect(detectInitialLocale()).toBe("zh-CN");

    vi.spyOn(navigator, "language", "get").mockReturnValue("en-US");
    expect(detectInitialLocale()).toBe("en");

    localStorage.setItem(LOCALE_STORAGE_KEY, "zh-CN");
    expect(detectInitialLocale()).toBe("zh-CN");
  });

  test("switches locale, updates <html lang>, persists to localStorage, and keeps GLOSSARY terms", () => {
    render(createElement(LocaleProbe));
    expect(screen.getByTestId("locale")).toHaveTextContent("en");
    expect(screen.getByTestId("nav-inbox")).toHaveTextContent("Action Decks");
    expect(document.documentElement.lang).toBe("en");

    act(() => {
      screen.getByRole("button", { name: "中文" }).click();
    });

    expect(i18n.language).toBe("zh-CN");
    expect(screen.getByTestId("locale")).toHaveTextContent("zh-CN");
    expect(screen.getByTestId("nav-inbox")).toHaveTextContent("决策卡台");
    expect(screen.getByTestId("fast-track")).toHaveTextContent("Fast-Track");
    expect(document.documentElement.lang).toBe("zh-CN");
    expect(localStorage.getItem(LOCALE_STORAGE_KEY)).toBe("zh-CN");
  });

  test("zh-CN preserves canonical GLOSSARY.md domain terms", () => {
    expect(zhCN.spec.stage1.fastTrackLabel).toBe("Fast-Track");
    expect(zhCN.inbox.quickBatchBadge).toBe("Quick Batch");
    expect(zhCN.inbox.worktreeCleanup.retry).toBe("重试清理");
    expect(zhCN.inbox.worktreeCleanup.dismiss).toBe("忽略");
    expect(en.inbox.worktreeCleanup.retry).toBe("Retry Cleanup");
    expect(en.inbox.worktreeCleanup.dismiss).toBe("Dismiss");
    expect(zhCN.spec.stage1.healthCodes.worktree_hygiene).toBe("工作树与分支残留");
    expect(en.spec.stage1.healthCodes.worktree_hygiene).toBe("Worktree & Branch Hygiene");
    expect(zhCN.dag.mergeLockLabel).toBe("IntegrationMergeLock");
    expect(zhCN.dag.stage4.phaseA).toBe("Phase A");
    expect(zhCN.dag.stage4.phaseB).toBe("Phase B");
    expect(zhCN.inbox.tier1).toBe("Tier 1");
    expect(zhCN.inbox.tier2).toBe("Tier 2");
    expect(zhCN.fleet.colSessionId).toBe("PANEL_SESSION_ID");
    expect(zhCN.spec.stage2.rawProposals.workerTitle).toBe("WorkerProposal");
    expect(zhCN.spec.stage2.rawProposals.mcpTitle).toBe("McpProposal");
    expect(en.shell.views.inbox).toBe("Action Decks");
  });

  test("interpolates Argument Round and compaction strings in both en and zh-CN", () => {
    setLocale("en");
    expect(i18n.t("workspace.stage2Stepper.argumentRoundBadge", { round: 3 })).toBe(
      "Argument Round #3",
    );
    expect(i18n.t("spec.stage2.conversationalGrill.argumentRoundTitle", { round: 2 })).toBe(
      "Argument Round #2",
    );
    expect(
      i18n.t("spec.stage2.conversationalGrill.historyBucketSummary", { rounds: 4, turns: 8 }),
    ).toBe("4 earlier argument rounds collapsed (8 messages) · Click to expand");
    expect(i18n.t("spec.stage2.conversationalGrill.previousRoundHeading", { round: 3 })).toBe(
      "Previous Argument Round (#3)",
    );
    expect(i18n.t("spec.stage2.conversationalGrill.inFlightNextRoundTitle", { round: 5 })).toBe(
      "Generating Argument Round #5…",
    );
    expect(i18n.t("spec.stage2.conversationalGrill.collapseAnsweredQuestions", { count: 2 })).toBe(
      "Collapse answered (2)",
    );
    expect(i18n.t("spec.stage2.conversationalGrill.addGlobalNote")).toBe("+ Add note");

    setLocale("zh-CN");
    expect(i18n.t("workspace.stage2Stepper.argumentRoundBadge", { round: 3 })).toBe("第 3 轮对齐");
    expect(i18n.t("spec.stage2.conversationalGrill.argumentRoundTitle", { round: 2 })).toBe(
      "第 2 轮对齐",
    );
    expect(
      i18n.t("spec.stage2.conversationalGrill.historyBucketSummary", { rounds: 4, turns: 8 }),
    ).toBe("已收纳前 4 轮历史对齐（共 8 条消息）· 点击展开");
    expect(i18n.t("spec.stage2.conversationalGrill.previousRoundHeading", { round: 3 })).toBe(
      "上一轮对齐（第 3 轮）",
    );
    expect(i18n.t("spec.stage2.conversationalGrill.inFlightNextRoundTitle", { round: 5 })).toBe(
      "正在生成第 5 轮对齐…",
    );
    expect(i18n.t("spec.stage2.conversationalGrill.collapseAnsweredQuestions", { count: 2 })).toBe(
      "收起已答（2）",
    );
    expect(i18n.t("spec.stage2.conversationalGrill.addGlobalNote")).toBe("+ 补充说明");
  });
});
