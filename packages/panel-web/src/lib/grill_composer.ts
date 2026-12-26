import type { Stage2SubState } from "../api/client";
import type { Stage2ChatTurn } from "../api/hub_rest";

export interface GrillQuestionBlock {
  id: string;
  index: number;
  label: string;
  title: string;
  bodyMarkdown: string;
  recommendationMarkdown: string | null;
  recommendationPlainText: string | null;
}

export interface ParsedGrillTurn {
  introMarkdown: string;
  questions: GrillQuestionBlock[];
  outroMarkdown: string;
}

export interface GrillDraftState {
  answersByQuestionId: Record<string, string>;
  globalNote: string;
  freeformOverride: string | null;
}

export interface StoredGrillDraft {
  turnIndex: number;
  draft: GrillDraftState;
}

export function createEmptyGrillDraft(): GrillDraftState {
  return {
    answersByQuestionId: {},
    globalNote: "",
    freeformOverride: null,
  };
}

interface QuestionHeaderMatch {
  id: string;
  label: string;
  title: string;
  inlineBody: string;
}

/**
 * Matches explicit Grill question start lines while never matching ordinary lists (`1. foo`).
 * Supported forms:
 * - `❓ **Q1** - **标题**: ...` / `❓ **Q1**: ...` / `❓ Q1 - 标题`
 * - `### Q1 - 标题` / `## Q1: 标题` / `### 问题 1：标题`
 * - `**Q1** - 标题` / `**Q1.** 标题` / `**Q1:** 标题` / `**问题 1**: 标题`
 * - `❓ **问题 1** - 标题`
 */
function matchQuestionHeader(line: string): QuestionHeaderMatch | null {
  const trimmed = line.trim();
  if (!trimmed) return null;

  // Reject plain ordered/unordered list items immediately
  if (/^(?:\d+[.)]|[-*+])\s+/.test(trimmed)) {
    return null;
  }

  // Pattern 1: Optional emoji `❓` and/or markdown heading `#{1,6}`, then `Q<num>` or `问题 <num>`
  // Examples:
  //   ❓ **Q1** - **领域边界**: 正文
  //   ### Q1: 标题
  //   **Q1.** 标题
  //   ❓ **问题 1** - 标题
  const pattern =
    /^(?:❓\s*)?(?:#{1,6}\s+)?(?:\*\*)?(?:(Q\d+)|问题\s*(\d+))(?:\*\*)?(?:([.:：])(?:\*\*)?)?(?:\s*[-—–:：]\s*(.+)|\s+(.+))?$/i;

  // Require at least one explicit marker: `❓`, `#`, `**`, or `Q\d+` / `问题\s*\d+` at start
  // Note: `Q1` / `问题 1` at line start is itself explicit (not a bare number list).
  const m = trimmed.match(pattern);
  if (!m) return null;

  const qToken = m[1];
  const zhNum = m[2];
  const trailingPunct = m[3] ?? "";
  const restAfterSep = m[4] ?? m[5] ?? "";

  // If `Q1` or `问题 1` was matched without `❓`, `#`, `**`, separator, or punctuation,
  // avoid false positives like `Q1 was great` in prose unless followed by `:`, `：`, `-`, `—`, `.`
  const hasExplicitPrefix = /^(?:❓|#{1,6}\s|\*\*)/.test(trimmed);
  const hasExplicitSep = Boolean(trailingPunct) || Boolean(m[4]);
  if (!hasExplicitPrefix && !hasExplicitSep) {
    return null;
  }

  const label = qToken ? qToken.toUpperCase() : `问题 ${zhNum}`;
  const id = qToken ? qToken.toUpperCase() : `Q${zhNum}`;

  // Clean up title & optional inline body if `: ` or `： ` splits title and inline body
  let rawRest = restAfterSep.trim();
  let title = "";
  let inlineBody = "";

  // Strip leading bold wrapper on title e.g. `**领域边界**: 正文` or `**领域边界**`
  const boldTitleWithBody = rawRest.match(/^\*\*([^*]+)\*\*\s*[:：]\s*(.+)$/);
  if (boldTitleWithBody?.[1] && boldTitleWithBody[2]) {
    title = boldTitleWithBody[1].trim();
    inlineBody = boldTitleWithBody[2].trim();
  } else if (/^\*\*[^*]+\*\*$/.test(rawRest)) {
    title = rawRest.slice(2, -2).trim();
  } else {
    // Check for `标题: 正文` or `标题：正文` when not a URL like `https://`
    const colonSplit = rawRest.match(/^([^:：]{1,80}?)(?<!https?|http)\s*[:：]\s+(.+)$/);
    if (colonSplit?.[1] && colonSplit[2]) {
      title = colonSplit[1].trim().replace(/^\*\*|\*\*$/g, "");
      inlineBody = colonSplit[2].trim();
    } else {
      title = rawRest.replace(/^\*\*|\*\*$/g, "").trim();
    }
  }

  return { id, label, title, inlineBody };
}

function stripMarkdownFormatting(text: string): string {
  return text
    .replace(
      /^\s*(?:>\s*)?(?:[-*+]\s*)?(?:\*\*)?➡️\s*(?:\*\*)?(?:(?:推荐(?:方案|选项)?|Recommendation)\s*(?:\*\*)?\s*[:：]\s*)?(?:\*\*)?/iu,
      "",
    )
    .replace(/^\*\*(.+?)\*\*$/g, "$1")
    .replace(/\*\*(.+?)\*\*/g, "$1")
    .replace(/`([^`]+)`/g, "$1")
    .trim();
}

function extractRecommendation(lines: string[]): {
  bodyMarkdown: string;
  recommendationMarkdown: string | null;
  recommendationPlainText: string | null;
} {
  const bodyLines: string[] = [];
  const recLines: string[] = [];
  let inFence = false;
  let fenceChar = "";
  let capturingRec = false;

  for (const line of lines) {
    const trimmed = line.trim();

    const fenceMatch = trimmed.match(/^(`{3,}|~{3,})/);
    if (fenceMatch?.[1]) {
      const char = fenceMatch[1][0] ?? "";
      if (!inFence) {
        inFence = true;
        fenceChar = char;
      } else if (char === fenceChar) {
        inFence = false;
        fenceChar = "";
      }
      if (capturingRec) {
        recLines.push(line);
      } else {
        bodyLines.push(line);
      }
      continue;
    }

    if (!inFence) {
      const isRecStart = /^(?:>\s*)?(?:[-*+]\s*)?(?:\*\*)?➡️\s*/u.test(trimmed);
      if (isRecStart) {
        capturingRec = true;
        recLines.push(line);
        continue;
      }

      if (capturingRec) {
        // Continue capturing blockquote continuation or indented continuation until blank line or divider
        if (trimmed === "" || /^---+$/.test(trimmed)) {
          capturingRec = false;
          if (/^---+$/.test(trimmed)) {
            bodyLines.push(line);
          }
          continue;
        }
        if (/^(?:>\s*|\s{2,})/.test(line)) {
          recLines.push(line);
          continue;
        }
        capturingRec = false;
      }
    }

    bodyLines.push(line);
  }

  // Trim trailing horizontal rules (`---`) and blank lines from body
  while (bodyLines.length > 0) {
    const last = bodyLines[bodyLines.length - 1] ?? "";
    if (last.trim() === "" || /^---+$/.test(last.trim())) {
      bodyLines.pop();
    } else {
      break;
    }
  }
  while (bodyLines.length > 0 && (bodyLines[0] ?? "").trim() === "") {
    bodyLines.shift();
  }

  if (recLines.length === 0) {
    return {
      bodyMarkdown: bodyLines.join("\n").trim(),
      recommendationMarkdown: null,
      recommendationPlainText: null,
    };
  }

  const cleanedRecMarkdown = recLines
    .map((l) => l.replace(/^\s*>\s?/, ""))
    .join("\n")
    .trim();

  const plainParts = recLines
    .map((l) => stripMarkdownFormatting(l))
    .filter(Boolean);

  return {
    bodyMarkdown: bodyLines.join("\n").trim(),
    recommendationMarkdown: cleanedRecMarkdown,
    recommendationPlainText: plainParts.join("\n").trim() || null,
  };
}

export function parseGrillAssistantMarkdown(markdown: string): ParsedGrillTurn {
  if (!markdown || !markdown.trim()) {
    return { introMarkdown: "", questions: [], outroMarkdown: "" };
  }

  const lines = markdown.split(/\r?\n/);
  const introLines: string[] = [];
  const rawQuestions: Array<{ match: QuestionHeaderMatch; lines: string[] }> = [];

  let inFence = false;
  let fenceChar = "";
  let currentQuestion: { match: QuestionHeaderMatch; lines: string[] } | null = null;

  for (const line of lines) {
    const trimmed = line.trim();

    const fenceMatch = trimmed.match(/^(`{3,}|~{3,})/);
    if (fenceMatch?.[1]) {
      const char = fenceMatch[1][0] ?? "";
      if (!inFence) {
        inFence = true;
        fenceChar = char;
      } else if (char === fenceChar) {
        inFence = false;
        fenceChar = "";
      }
      if (currentQuestion) {
        currentQuestion.lines.push(line);
      } else {
        introLines.push(line);
      }
      continue;
    }

    if (!inFence) {
      const headerMatch = matchQuestionHeader(line);
      if (headerMatch) {
        currentQuestion = {
          match: headerMatch,
          lines: headerMatch.inlineBody ? [headerMatch.inlineBody] : [],
        };
        rawQuestions.push(currentQuestion);
        continue;
      }
    }

    if (currentQuestion) {
      currentQuestion.lines.push(line);
    } else {
      introLines.push(line);
    }
  }

  if (rawQuestions.length === 0) {
    return {
      introMarkdown: markdown.trim(),
      questions: [],
      outroMarkdown: "",
    };
  }

  // Check if the last question has a trailing `---` followed by outro prose
  let outroLines: string[] = [];
  const lastQ = rawQuestions[rawQuestions.length - 1];
  if (lastQ) {
    let lastDividerIdx = -1;
    let fence = false;
    let fChar = "";
    for (let i = 0; i < lastQ.lines.length; i++) {
      const t = (lastQ.lines[i] ?? "").trim();
      const fm = t.match(/^(`{3,}|~{3,})/);
      if (fm?.[1]) {
        const c = fm[1][0] ?? "";
        if (!fence) {
          fence = true;
          fChar = c;
        } else if (c === fChar) {
          fence = false;
          fChar = "";
        }
        continue;
      }
      if (!fence && /^---+$/.test(t)) {
        lastDividerIdx = i;
      }
    }

    if (lastDividerIdx !== -1) {
      const afterDivider = lastQ.lines.slice(lastDividerIdx + 1);
      if (afterDivider.some((l) => l.trim() !== "")) {
        outroLines = afterDivider;
        lastQ.lines = lastQ.lines.slice(0, lastDividerIdx);
      }
    }
  }

  // Trim trailing `---` from introLines
  while (introLines.length > 0) {
    const last = introLines[introLines.length - 1] ?? "";
    if (last.trim() === "" || /^---+$/.test(last.trim())) {
      introLines.pop();
    } else {
      break;
    }
  }

  const seenIds = new Map<string, number>();
  const questions: GrillQuestionBlock[] = rawQuestions.map((rq, idx) => {
    const baseId = rq.match.id;
    const count = (seenIds.get(baseId) ?? 0) + 1;
    seenIds.set(baseId, count);
    const uniqueId = count === 1 ? baseId : `${baseId}_${count}`;

    const extracted = extractRecommendation(rq.lines);

    return {
      id: uniqueId,
      index: idx + 1,
      label: rq.match.label,
      title: rq.match.title,
      bodyMarkdown: extracted.bodyMarkdown,
      recommendationMarkdown: extracted.recommendationMarkdown,
      recommendationPlainText: extracted.recommendationPlainText,
    };
  });

  return {
    introMarkdown: introLines.join("\n").trim(),
    questions,
    outroMarkdown: outroLines.join("\n").trim(),
  };
}

export function countGrillQuestions(markdown: string): number {
  return parseGrillAssistantMarkdown(markdown).questions.length;
}

export function getUnansweredQuestions(
  questions: GrillQuestionBlock[],
  draft: GrillDraftState,
): GrillQuestionBlock[] {
  return questions.filter((q) => (draft.answersByQuestionId[q.id] ?? "").trim() === "");
}

export function canEnableFreeformOverride(
  questions: GrillQuestionBlock[],
  draft: GrillDraftState,
): boolean {
  if (questions.length === 0) return true;
  return getUnansweredQuestions(questions, draft).length === 0;
}

export function canSubmitGrillTurn(
  questions: GrillQuestionBlock[],
  draft: GrillDraftState,
  mode: "reply" | "wrap_up",
): boolean {
  if (questions.length > 0) {
    if (draft.freeformOverride !== null) {
      return draft.freeformOverride.trim() !== "";
    }
    return getUnansweredQuestions(questions, draft).length === 0;
  }

  if (mode === "wrap_up") {
    return true;
  }

  const text = draft.freeformOverride ?? draft.globalNote;
  return text.trim() !== "";
}

export function fillUnansweredWithRecommendations(
  questions: GrillQuestionBlock[],
  draft: GrillDraftState,
): GrillDraftState {
  const nextAnswers = { ...draft.answersByQuestionId };
  let changed = false;

  for (const q of questions) {
    const existing = nextAnswers[q.id] ?? "";
    if (existing.trim() === "" && q.recommendationPlainText) {
      nextAnswers[q.id] = q.recommendationPlainText;
      changed = true;
    }
  }

  if (!changed) return draft;
  return {
    ...draft,
    answersByQuestionId: nextAnswers,
  };
}

export function assembleGrillReplyMarkdown(
  questions: GrillQuestionBlock[],
  draft: GrillDraftState,
  options?: { globalNoteHeading?: string },
): string {
  if (draft.freeformOverride !== null) {
    return draft.freeformOverride.trim();
  }

  if (questions.length === 0) {
    return draft.globalNote.trim();
  }

  const sections: string[] = [];
  for (const q of questions) {
    const answer = (draft.answersByQuestionId[q.id] ?? "").trim();
    if (!answer) continue;
    const heading = `### ${q.label}`;
    sections.push(`${heading}\n${answer}`);
  }

  const note = draft.globalNote.trim();
  if (note) {
    const heading = options?.globalNoteHeading ?? "补充说明";
    sections.push(`### ${heading}\n${note}`);
  }

  return sections.join("\n\n").trim();
}

export function getGrillDraftStorageKey(briefId: string, proposalRound: number): string {
  return `panel:grill-draft:${briefId}:r${proposalRound}`;
}

export function loadGrillDraft(
  briefId: string,
  proposalRound: number,
  currentTurnIndex: number,
): GrillDraftState {
  try {
    if (typeof localStorage === "undefined") {
      return createEmptyGrillDraft();
    }
    const raw = localStorage.getItem(getGrillDraftStorageKey(briefId, proposalRound));
    if (!raw) return createEmptyGrillDraft();

    const parsed = JSON.parse(raw) as Partial<StoredGrillDraft>;
    if (!parsed || typeof parsed !== "object" || !parsed.draft) {
      return createEmptyGrillDraft();
    }

    const globalNote = typeof parsed.draft.globalNote === "string" ? parsed.draft.globalNote : "";
    if (parsed.turnIndex !== currentTurnIndex) {
      // Turn advanced (e.g., from worker_exploring pre-write into new wait_grill_answer):
      // preserve pre-written globalNote, reset stale per-question slots & freeform override.
      return {
        answersByQuestionId: {},
        globalNote,
        freeformOverride: null,
      };
    }

    const answersByQuestionId: Record<string, string> = {};
    if (parsed.draft.answersByQuestionId && typeof parsed.draft.answersByQuestionId === "object") {
      for (const [k, v] of Object.entries(parsed.draft.answersByQuestionId)) {
        if (typeof v === "string") {
          answersByQuestionId[k] = v;
        }
      }
    }

    const freeformOverride =
      typeof parsed.draft.freeformOverride === "string" ? parsed.draft.freeformOverride : null;

    return {
      answersByQuestionId,
      globalNote,
      freeformOverride,
    };
  } catch {
    return createEmptyGrillDraft();
  }
}

export function saveGrillDraft(
  briefId: string,
  proposalRound: number,
  currentTurnIndex: number,
  draft: GrillDraftState,
): void {
  try {
    if (typeof localStorage === "undefined") return;
    const payload: StoredGrillDraft = {
      turnIndex: currentTurnIndex,
      draft,
    };
    localStorage.setItem(getGrillDraftStorageKey(briefId, proposalRound), JSON.stringify(payload));
  } catch {
    // Ignore storage quota or private mode errors
  }
}

export function clearGrillDraft(briefId: string, proposalRound: number): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.removeItem(getGrillDraftStorageKey(briefId, proposalRound));
  } catch {
    // Ignore storage errors
  }
}

export interface ArgumentRound {
  roundNumber: number;
  assistantTurn: Stage2ChatTurn | null;
  followUpTurns: Stage2ChatTurn[];
  commanderTurns: Stage2ChatTurn[];
  allTurns: Stage2ChatTurn[];
  rolledBackPaths: string[];
}

export interface PartitionedArgumentRounds {
  historyRounds: ArgumentRound[];
  previousRound: ArgumentRound | null;
  activeRound: ArgumentRound | null;
  inFlightRoundNumber: number | null;
  currentDisplayRoundNumber: number;
}

export interface PairedQuestionAnswer {
  id: string;
  label: string;
  title: string;
  questionBodyMarkdown: string;
  recommendationMarkdown: string | null;
  answerMarkdown: string;
  answerPlainSummary: string;
}

export interface PairedArgumentRoundSummary {
  pairs: PairedQuestionAnswer[];
  extraNoteMarkdown: string | null;
  promptSummary: string;
  replySummary: string;
}

/**
 * Groups linear `Stage2ChatTurn[]` into 1-based `ArgumentRound` buckets.
 * Every `assistant` turn opens a new round; subsequent `commander`/`system` turns
 * attach to that round until the next `assistant` turn. Any leading orphan
 * `commander`/`system` turns are placed in an initial round with `assistantTurn: null`
 * so no turn is ever dropped.
 */
export function groupTurnsIntoArgumentRounds(turns: Stage2ChatTurn[]): ArgumentRound[] {
  if (turns.length === 0) return [];

  const sorted = [...turns].sort((a, b) => a.turn_index - b.turn_index);
  const rounds: ArgumentRound[] = [];
  let current: ArgumentRound | null = null;
  const seenRolledBack = new Map<number, Set<string>>();

  function ensureRound(assistantTurn: Stage2ChatTurn | null): ArgumentRound {
    const roundNumber = rounds.length + 1;
    const round: ArgumentRound = {
      roundNumber,
      assistantTurn,
      followUpTurns: [],
      commanderTurns: [],
      allTurns: assistantTurn ? [assistantTurn] : [],
      rolledBackPaths: [],
    };
    rounds.push(round);
    seenRolledBack.set(roundNumber, new Set());
    if (assistantTurn) {
      recordRolledBack(round, assistantTurn.rolled_back_paths);
    }
    return round;
  }

  function recordRolledBack(round: ArgumentRound, paths: string[] | undefined): void {
    if (!paths || paths.length === 0) return;
    const seen = seenRolledBack.get(round.roundNumber);
    if (!seen) return;
    for (const p of paths) {
      if (!seen.has(p)) {
        seen.add(p);
        round.rolledBackPaths.push(p);
      }
    }
  }

  for (const turn of sorted) {
    if (turn.role === "assistant") {
      current = ensureRound(turn);
      continue;
    }

    if (!current) {
      current = ensureRound(null);
    }
    current.followUpTurns.push(turn);
    if (turn.role === "commander") {
      current.commanderTurns.push(turn);
    }
    current.allTurns.push(turn);
    recordRolledBack(current, turn.rolled_back_paths);
  }

  return rounds;
}

/**
 * Partitions `ArgumentRound[]` into the three-tier vertical layout:
 * - `historyRounds`: collapsed into a single O(1) bucket
 * - `previousRound`: compact paired Q&A summary card
 * - `activeRound`: current editable / active turn (or `null` when waiting for the next turn)
 */
export function partitionArgumentRounds(
  rounds: ArgumentRound[],
  options: { substate: Stage2SubState; readOnly?: boolean },
): PartitionedArgumentRounds {
  const { substate, readOnly = false } = options;
  const count = rounds.length;

  if (count === 0) {
    return {
      historyRounds: [],
      previousRound: null,
      activeRound: null,
      inFlightRoundNumber: !readOnly && substate === "worker_exploring" ? 1 : null,
      currentDisplayRoundNumber: 1,
    };
  }

  const lastRound = rounds[count - 1] ?? null;
  const isPostSendRunning =
    !readOnly &&
    (substate === "worker_exploring" || substate === "wrapping_up") &&
    lastRound !== null &&
    lastRound.commanderTurns.length > 0;

  if (isPostSendRunning) {
    return {
      historyRounds: rounds.slice(0, Math.max(0, count - 1)),
      previousRound: lastRound,
      activeRound: null,
      inFlightRoundNumber: substate === "worker_exploring" ? count + 1 : null,
      currentDisplayRoundNumber: substate === "worker_exploring" ? count + 1 : count,
    };
  }

  return {
    historyRounds: count >= 3 ? rounds.slice(0, count - 2) : [],
    previousRound: count >= 2 ? (rounds[count - 2] ?? null) : null,
    activeRound: lastRound,
    inFlightRoundNumber: null,
    currentDisplayRoundNumber: count,
  };
}

function summarizeSingleLine(markdown: string, maxLen: number): string {
  const plain = markdown
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/^#{1,6}\s+/gm, "")
    .replace(/^>\s?/gm, "")
    .replace(/\*\*([^*]+)\*\*/g, "$1")
    .replace(/\*([^*]+)\*/g, "$1")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
  if (plain.length <= maxLen) return plain;
  return `${plain.slice(0, maxLen).trimEnd()}…`;
}

function parseCommanderReplySections(markdown: string): {
  byQuestionId: Map<string, string>;
  extraSections: string[];
} {
  const byQuestionId = new Map<string, string>();
  const extraSections: string[] = [];
  if (!markdown.trim()) {
    return { byQuestionId, extraSections };
  }

  const lines = markdown.split(/\r?\n/);
  let inFence = false;
  let fenceChar = "";
  let currentKey: string | null = null;
  let currentHeading: string | null = null;
  let currentLines: string[] = [];

  function flush(): void {
    const body = currentLines.join("\n").trim();
    if (currentKey !== null) {
      if (body) {
        const existing = byQuestionId.get(currentKey);
        byQuestionId.set(currentKey, existing ? `${existing}\n\n${body}` : body);
      }
    } else if (body) {
      extraSections.push(currentHeading ? `### ${currentHeading}\n${body}` : body);
    }
    currentKey = null;
    currentHeading = null;
    currentLines = [];
  }

  for (const line of lines) {
    const trimmed = line.trim();
    const fenceMatch = trimmed.match(/^(`{3,}|~{3,})/);
    if (fenceMatch?.[1]) {
      const char = fenceMatch[1][0] ?? "";
      if (!inFence) {
        inFence = true;
        fenceChar = char;
      } else if (char === fenceChar) {
        inFence = false;
        fenceChar = "";
      }
      currentLines.push(line);
      continue;
    }

    if (!inFence) {
      const headingMatch = trimmed.match(/^#{1,6}\s+(.+?)\s*$/);
      if (headingMatch?.[1]) {
        flush();
        const headingText = headingMatch[1].trim();
        const qMatch = headingText.match(/^(?:Q(\d+)|问题\s*(\d+))(?:\s*[-—–:：.].*)?$/i);
        if (qMatch) {
          const num = qMatch[1] ?? qMatch[2];
          currentKey = `Q${num}`;
        } else {
          currentHeading = headingText;
        }
        continue;
      }
    }

    currentLines.push(line);
  }

  flush();
  return { byQuestionId, extraSections };
}

/**
 * Extracts structured per-question Q&A pairs for an `ArgumentRound` when both the
 * assistant prompt and the first commander reply share `Q<N>` / `问题 <N>` headings.
 * Falls back cleanly to single-line prompt/reply summaries for freeform turns.
 */
export function pairArgumentRoundQa(
  round: ArgumentRound,
  maxSummaryLen = 80,
): PairedArgumentRoundSummary {
  const assistantContent = round.assistantTurn?.content ?? "";
  const firstCommanderContent = round.commanderTurns[0]?.content ?? "";
  const laterCommanderContents = round.commanderTurns
    .slice(1)
    .map((turn) => turn.content.trim())
    .filter(Boolean);

  const parsedAssistant = parseGrillAssistantMarkdown(assistantContent);
  const parsedCommander = parseCommanderReplySections(firstCommanderContent);

  const matchedCount = parsedAssistant.questions.filter((q) => {
    const baseId = q.id.replace(/_\d+$/, "");
    return parsedCommander.byQuestionId.has(q.id) || parsedCommander.byQuestionId.has(baseId);
  }).length;

  const extraParts: string[] = [];
  if (parsedCommander.extraSections.length > 0) {
    extraParts.push(...parsedCommander.extraSections);
  }
  if (laterCommanderContents.length > 0) {
    extraParts.push(...laterCommanderContents);
  }
  const extraNoteMarkdown = extraParts.length > 0 ? extraParts.join("\n\n") : null;

  const fallbackPromptText =
    parsedAssistant.questions.length > 0
      ? parsedAssistant.questions
          .map((q) => (q.title ? `${q.label} ${q.title}` : q.label))
          .join(" · ")
      : assistantContent;
  const fallbackReplyText = round.commanderTurns.map((t) => t.content).join("\n\n");

  const promptSummary = summarizeSingleLine(fallbackPromptText, maxSummaryLen);
  const replySummary = summarizeSingleLine(fallbackReplyText, maxSummaryLen);

  if (parsedAssistant.questions.length === 0 || matchedCount === 0) {
    return {
      pairs: [],
      extraNoteMarkdown: laterCommanderContents.length > 0 ? laterCommanderContents.join("\n\n") : null,
      promptSummary,
      replySummary,
    };
  }

  const pairs: PairedQuestionAnswer[] = parsedAssistant.questions.map((q) => {
    const baseId = q.id.replace(/_\d+$/, "");
    const answerMarkdown =
      parsedCommander.byQuestionId.get(q.id) ?? parsedCommander.byQuestionId.get(baseId) ?? "";
    return {
      id: q.id,
      label: q.label,
      title: q.title,
      questionBodyMarkdown: q.bodyMarkdown,
      recommendationMarkdown: q.recommendationMarkdown,
      answerMarkdown,
      answerPlainSummary: summarizeSingleLine(answerMarkdown, maxSummaryLen),
    };
  });

  return {
    pairs,
    extraNoteMarkdown,
    promptSummary,
    replySummary,
  };
}
