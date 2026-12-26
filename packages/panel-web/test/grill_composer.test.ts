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
  pairArgumentRoundQa,
  parseGrillAssistantMarkdown,
  partitionArgumentRounds,
  groupTurnsIntoArgumentRounds,
  saveGrillDraft,
} from "../src/lib/grill_composer";
import type { Stage2ChatTurn } from "../src/api/hub_rest";

function makeTurn(
  turn_index: number,
  role: Stage2ChatTurn["role"],
  content: string,
  extra?: Partial<Stage2ChatTurn>,
): Stage2ChatTurn {
  return {
    turn_index,
    role,
    content,
    created_at_ms: 1_700_000_000_000 + turn_index * 1_000,
    ...extra,
  };
}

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
        "### Q1",
        "保持纯前端",
        "",
        "### Q2",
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

  test("groupTurnsIntoArgumentRounds groups alternating, consecutive, and orphan turns without dropping any", () => {
    expect(groupTurnsIntoArgumentRounds([])).toEqual([]);

    const turns: Stage2ChatTurn[] = [
      makeTurn(0, "system", "初始化会话"),
      makeTurn(1, "assistant", "第 1 轮提问", { rolled_back_paths: ["src/a.rs", "src/b.rs"] }),
      makeTurn(2, "commander", "第 1 轮回答", { rolled_back_paths: ["src/b.rs"] }),
      makeTurn(3, "commander", "补充收尾附言"),
      makeTurn(4, "assistant", "异常重试前的第 2 轮"),
      makeTurn(5, "assistant", "第 3 轮提问"),
      makeTurn(6, "commander", "第 3 轮回答"),
    ];

    // Deliberately shuffle input to ensure sorting by turn_index
    const rounds = groupTurnsIntoArgumentRounds([turns[3]!, turns[0]!, turns[6]!, turns[2]!, turns[5]!, turns[1]!, turns[4]!]);
    expect(rounds).toHaveLength(4);

    // Round 1: leading orphan system turn
    expect(rounds[0]?.roundNumber).toBe(1);
    expect(rounds[0]?.assistantTurn).toBeNull();
    expect(rounds[0]?.followUpTurns.map((t) => t.turn_index)).toEqual([0]);
    expect(rounds[0]?.commanderTurns).toEqual([]);

    // Round 2: assistant + two consecutive commander turns + deduped rolledBackPaths
    expect(rounds[1]?.roundNumber).toBe(2);
    expect(rounds[1]?.assistantTurn?.turn_index).toBe(1);
    expect(rounds[1]?.commanderTurns.map((t) => t.turn_index)).toEqual([2, 3]);
    expect(rounds[1]?.rolledBackPaths).toEqual(["src/a.rs", "src/b.rs"]);

    // Round 3: consecutive assistant with no commander turn
    expect(rounds[2]?.roundNumber).toBe(3);
    expect(rounds[2]?.assistantTurn?.turn_index).toBe(4);
    expect(rounds[2]?.followUpTurns).toEqual([]);

    // Round 4: normal pair
    expect(rounds[3]?.roundNumber).toBe(4);
    expect(rounds[3]?.assistantTurn?.turn_index).toBe(5);
    expect(rounds[3]?.commanderTurns.map((t) => t.turn_index)).toEqual([6]);

    // Total turns conserved
    const totalOut = rounds.reduce((sum, r) => sum + r.allTurns.length, 0);
    expect(totalOut).toBe(turns.length);
  });

  test("partitionArgumentRounds handles empty, wait_grill_answer (K=1,2,5), and post-send running states", () => {
    // Empty
    expect(partitionArgumentRounds([], { substate: "worker_exploring" })).toEqual({
      historyRounds: [],
      previousRound: null,
      activeRound: null,
      inFlightRoundNumber: 1,
      currentDisplayRoundNumber: 1,
    });
    expect(partitionArgumentRounds([], { substate: "worker_exploring", readOnly: true })).toEqual({
      historyRounds: [],
      previousRound: null,
      activeRound: null,
      inFlightRoundNumber: null,
      currentDisplayRoundNumber: 1,
    });

    // K = 1
    const oneRound = groupTurnsIntoArgumentRounds([makeTurn(1, "assistant", "Q1")]);
    const p1 = partitionArgumentRounds(oneRound, { substate: "wait_grill_answer" });
    expect(p1.historyRounds).toHaveLength(0);
    expect(p1.previousRound).toBeNull();
    expect(p1.activeRound?.roundNumber).toBe(1);
    expect(p1.inFlightRoundNumber).toBeNull();
    expect(p1.currentDisplayRoundNumber).toBe(1);

    // K = 2
    const twoRounds = groupTurnsIntoArgumentRounds([
      makeTurn(1, "assistant", "R1"),
      makeTurn(2, "commander", "A1"),
      makeTurn(3, "assistant", "R2"),
    ]);
    const p2 = partitionArgumentRounds(twoRounds, { substate: "wait_grill_answer" });
    expect(p2.historyRounds).toHaveLength(0);
    expect(p2.previousRound?.roundNumber).toBe(1);
    expect(p2.activeRound?.roundNumber).toBe(2);
    expect(p2.inFlightRoundNumber).toBeNull();
    expect(p2.currentDisplayRoundNumber).toBe(2);

    // K = 5 waiting answer
    const fiveTurns: Stage2ChatTurn[] = [];
    let idx = 1;
    for (let r = 1; r <= 4; r++) {
      fiveTurns.push(makeTurn(idx++, "assistant", `R${r}`));
      fiveTurns.push(makeTurn(idx++, "commander", `A${r}`));
    }
    fiveTurns.push(makeTurn(idx++, "assistant", "R5"));
    const fiveRounds = groupTurnsIntoArgumentRounds(fiveTurns);
    const p5 = partitionArgumentRounds(fiveRounds, { substate: "wait_grill_answer" });
    expect(p5.historyRounds.map((r) => r.roundNumber)).toEqual([1, 2, 3]);
    expect(p5.previousRound?.roundNumber).toBe(4);
    expect(p5.activeRound?.roundNumber).toBe(5);
    expect(p5.inFlightRoundNumber).toBeNull();
    expect(p5.currentDisplayRoundNumber).toBe(5);

    // Post-send worker_exploring collapses just-submitted round into previousRound
    const submittedTurns = [...fiveTurns, makeTurn(idx++, "commander", "A5")];
    const submittedRounds = groupTurnsIntoArgumentRounds(submittedTurns);
    const pRunning = partitionArgumentRounds(submittedRounds, { substate: "worker_exploring" });
    expect(pRunning.historyRounds.map((r) => r.roundNumber)).toEqual([1, 2, 3, 4]);
    expect(pRunning.previousRound?.roundNumber).toBe(5);
    expect(pRunning.activeRound).toBeNull();
    expect(pRunning.inFlightRoundNumber).toBe(6);
    expect(pRunning.currentDisplayRoundNumber).toBe(6);

    // Post-send wrapping_up keeps inFlightRoundNumber null
    const pWrapping = partitionArgumentRounds(submittedRounds, { substate: "wrapping_up" });
    expect(pWrapping.previousRound?.roundNumber).toBe(5);
    expect(pWrapping.activeRound).toBeNull();
    expect(pWrapping.inFlightRoundNumber).toBeNull();
    expect(pWrapping.currentDisplayRoundNumber).toBe(5);
  });

  test("pairArgumentRoundQa pairs structured Q<N> replies with assistant questions and falls back for freeform", () => {
    const structuredRound = groupTurnsIntoArgumentRounds([
      makeTurn(
        1,
        "assistant",
        [
          "❓ **Q1** - **作用范围**: 是否连带精简顶部？",
          "> ➡️ **推荐**: 是的。",
          "",
          "❓ **Q2** - **折叠策略**: 历史轮次如何展示？",
        ].join("\n"),
      ),
      makeTurn(
        2,
        "commander",
        [
          "### Q1",
          "选 B，连带精简顶部。",
          "",
          "### Q2",
          "默认收纳为单行总桶。",
          "",
          "### 补充说明",
          "保持零协议改动。",
        ].join("\n"),
      ),
      makeTurn(3, "commander", "补充：退回修改请保留回滚徽标。"),
    ])[0]!;

    const paired = pairArgumentRoundQa(structuredRound, 40);
    expect(paired.pairs).toHaveLength(2);
    expect(paired.pairs[0]).toMatchObject({
      id: "Q1",
      label: "Q1",
      title: "作用范围",
      answerMarkdown: "选 B，连带精简顶部。",
      answerPlainSummary: "选 B，连带精简顶部。",
    });
    expect(paired.pairs[1]).toMatchObject({
      id: "Q2",
      label: "Q2",
      title: "折叠策略",
      answerMarkdown: "默认收纳为单行总桶。",
      answerPlainSummary: "默认收纳为单行总桶。",
    });
    expect(paired.extraNoteMarkdown).toContain("保持零协议改动。");
    expect(paired.extraNoteMarkdown).toContain("退回修改请保留回滚徽标。");

    // Freeform fallback when no Q headings match
    const freeformRound = groupTurnsIntoArgumentRounds([
      makeTurn(1, "assistant", "请确认整体方向是否满足要求？"),
      makeTurn(2, "commander", "整体方向可以，继续推进。"),
    ])[0]!;

    const fallback = pairArgumentRoundQa(freeformRound);
    expect(fallback.pairs).toEqual([]);
    expect(fallback.promptSummary).toBe("请确认整体方向是否满足要求？");
    expect(fallback.replySummary).toBe("整体方向可以，继续推进。");
  });
});
