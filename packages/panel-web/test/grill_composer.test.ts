import { describe, expect, test, vi } from "vitest";
import {
  assembleGrillReplyMarkdown,
  canEnableFreeformOverride,
  canSubmitGrillTurn,
  clearGrillDraft,
  countGrillQuestions,
  createEmptyGrillDraft,
  fillUnansweredWithRecommendations,
  getGrillDraftStorageKey,
  getUnansweredQuestions,
  loadGrillDraft,
  parseGrillAssistantMarkdown,
  saveGrillDraft,
} from "../src/lib/grill_composer";

describe("grill_composer", () => {
  test("parses standard /grill-with-docs multi-question markdown with intro, recommendations, and outro", () => {
    const md = [
      "### 仓库调研结论",
      "",
      "已检查 `packages/panel-web/src/styles/tokens.css` 与 `GrillReviewPanel.tsx`。",
      "",
      "---",
      "",
      "❓ **Q1** - **领域边界校准**: 当前是否需要修改 `panel-protocol`？",
      "",
      "> ➡️ **推荐**: 保持纯前端改造，不修改协议层。",
      "",
      "---",
      "",
      "❓ **Q2** - **移动端导航避让**: 底部悬浮坞在 `390x844` 下如何定位？",
      "",
      "➡️ 推荐定位在 4-Tab 导航栏上方 `56px` 处。",
      "",
      "---",
      "",
      "请逐题确认以上两个决策。",
    ].join("\n");

    const parsed = parseGrillAssistantMarkdown(md);
    expect(parsed.introMarkdown).toContain("仓库调研结论");
    expect(parsed.questions).toHaveLength(2);
    expect(countGrillQuestions(md)).toBe(2);

    expect(parsed.questions[0]).toMatchObject({
      id: "Q1",
      index: 1,
      label: "Q1",
      title: "领域边界校准",
      bodyMarkdown: "当前是否需要修改 `panel-protocol`？",
      recommendationPlainText: "保持纯前端改造，不修改协议层。",
    });

    expect(parsed.questions[1]).toMatchObject({
      id: "Q2",
      index: 2,
      label: "Q2",
      title: "移动端导航避让",
      bodyMarkdown: "底部悬浮坞在 `390x844` 下如何定位？",
      recommendationPlainText: "推荐定位在 4-Tab 导航栏上方 56px 处。",
    });

    expect(parsed.outroMarkdown).toBe("请逐题确认以上两个决策。");
  });

  test("parses ### Q1, **Q1.**, and 问题 1 variants", () => {
    const md = [
      "### Q1 - 渲染方案",
      "选择 `react-markdown`。",
      "",
      "**Q2.** 折叠阈值",
      "默认 `192px`。",
      "",
      "❓ **问题 3**：国际化键名",
      "统一预置在 `zh-CN.ts`。",
    ].join("\n");

    const parsed = parseGrillAssistantMarkdown(md);
    expect(parsed.questions.map((q) => q.id)).toEqual(["Q1", "Q2", "Q3"]);
    expect(parsed.questions.map((q) => q.title)).toEqual(["渲染方案", "折叠阈值", "国际化键名"]);
  });

  test("does NOT split inside fenced code blocks or on ordinary numbered lists", () => {
    const md = [
      "实现步骤如下：",
      "",
      "1. 第一步：安装依赖",
      "2. 第二步：编写组件",
      "3. 第三步：运行测试",
      "",
      "```markdown",
      "❓ **Q1** - **示例代码块中的问题**: 不应被拆分",
      "---",
      "### Q2 - 也不应被拆分",
      "```",
    ].join("\n");

    const parsed = parseGrillAssistantMarkdown(md);
    expect(parsed.questions).toHaveLength(0);
    expect(countGrillQuestions(md)).toBe(0);
    expect(parsed.introMarkdown).toContain("1. 第一步：安装依赖");
    expect(parsed.introMarkdown).toContain("示例代码块中的问题");
  });

  test("enforces mandatory all-questions-answered gate for reply, wrap_up, and freeform override", () => {
    const parsed = parseGrillAssistantMarkdown([
      "❓ **Q1** - **第一题**: 内容 1",
      "➡️ 推荐 A",
      "",
      "❓ **Q2** - **第二题**: 内容 2",
      "➡️ 推荐 B",
    ].join("\n"));

    let draft = createEmptyGrillDraft();
    expect(getUnansweredQuestions(parsed.questions, draft).map((q) => q.id)).toEqual(["Q1", "Q2"]);
    expect(canSubmitGrillTurn(parsed.questions, draft, "reply")).toBe(false);
    expect(canSubmitGrillTurn(parsed.questions, draft, "wrap_up")).toBe(false);
    expect(canEnableFreeformOverride(parsed.questions, draft)).toBe(false);

    // Only Q1 answered -> still blocked
    draft = { ...draft, answersByQuestionId: { Q1: "同意 A" } };
    expect(getUnansweredQuestions(parsed.questions, draft).map((q) => q.id)).toEqual(["Q2"]);
    expect(canSubmitGrillTurn(parsed.questions, draft, "reply")).toBe(false);
    expect(canSubmitGrillTurn(parsed.questions, draft, "wrap_up")).toBe(false);
    expect(canEnableFreeformOverride(parsed.questions, draft)).toBe(false);

    // Fill remaining with recommendations -> Q1 preserved, Q2 filled -> unlocked
    draft = fillUnansweredWithRecommendations(parsed.questions, draft);
    expect(draft.answersByQuestionId).toEqual({
      Q1: "同意 A",
      Q2: "推荐 B",
    });
    expect(canSubmitGrillTurn(parsed.questions, draft, "reply")).toBe(true);
    expect(canSubmitGrillTurn(parsed.questions, draft, "wrap_up")).toBe(true);
    expect(canEnableFreeformOverride(parsed.questions, draft)).toBe(true);
  });

  test("fallback mode (0 questions) requires non-empty text for reply but allows empty wrap_up", () => {
    const emptyDraft = createEmptyGrillDraft();
    expect(canSubmitGrillTurn([], emptyDraft, "reply")).toBe(false);
    expect(canSubmitGrillTurn([], emptyDraft, "wrap_up")).toBe(true);

    const noteDraft = { ...emptyDraft, globalNote: "继续完善边界条件" };
    expect(canSubmitGrillTurn([], noteDraft, "reply")).toBe(true);
    expect(assembleGrillReplyMarkdown([], noteDraft)).toBe("继续完善边界条件");
  });

  test("assembles deterministic markdown from structured slots and freeform override", () => {
    const parsed = parseGrillAssistantMarkdown([
      "❓ **Q1** - **边界**: 说明",
      "❓ **Q2** - **样式**: 说明",
    ].join("\n"));

    const draft = {
      answersByQuestionId: {
        Q1: "保持纯前端",
        Q2: "使用 tokens.css 变量",
      },
      globalNote: "请补充单测",
      freeformOverride: null,
    };

    expect(assembleGrillReplyMarkdown(parsed.questions, draft)).toBe(
      [
        "### Q1 - 边界",
        "保持纯前端",
        "",
        "### Q2 - 样式",
        "使用 tokens.css 变量",
        "",
        "### 补充说明",
        "请补充单测",
      ].join("\n"),
    );

    const overrideDraft = {
      ...draft,
      freeformOverride: "自定义全文回复",
    };
    expect(assembleGrillReplyMarkdown(parsed.questions, overrideDraft)).toBe("自定义全文回复");
  });

  test("persists draft in localStorage, preserves globalNote across turnIndex advance, and handles storage errors", () => {
    localStorage.clear();
    const key = getGrillDraftStorageKey("brief-1", 2);
    expect(key).toBe("panel:grill-draft:brief-1:r2");

    saveGrillDraft("brief-1", 2, 1, {
      answersByQuestionId: { Q1: "答案1" },
      globalNote: "预写补充说明",
      freeformOverride: null,
    });

    // Same turnIndex restores full draft
    expect(loadGrillDraft("brief-1", 2, 1)).toEqual({
      answersByQuestionId: { Q1: "答案1" },
      globalNote: "预写补充说明",
      freeformOverride: null,
    });

    // Advancing turnIndex resets stale per-question slots but preserves pre-written globalNote
    expect(loadGrillDraft("brief-1", 2, 2)).toEqual({
      answersByQuestionId: {},
      globalNote: "预写补充说明",
      freeformOverride: null,
    });

    clearGrillDraft("brief-1", 2);
    expect(loadGrillDraft("brief-1", 2, 2)).toEqual(createEmptyGrillDraft());

    // Gracefully handles localStorage throwing
    const getItemSpy = vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("SecurityError");
    });
    const setItemSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("QuotaExceededError");
    });

    expect(() => saveGrillDraft("brief-1", 2, 1, createEmptyGrillDraft())).not.toThrow();
    expect(loadGrillDraft("brief-1", 2, 1)).toEqual(createEmptyGrillDraft());

    getItemSpy.mockRestore();
    setItemSpy.mockRestore();
  });
});
