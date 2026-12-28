import {
  ArrowDown,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  ChevronUp,
  Eye,
  EyeOff,
  Loader2,
  Maximize2,
  Minimize2,
  Plus,
  Send,
  ShieldAlert,
  Sparkles,
} from "lucide-react";
import { useEffect, useId, useMemo, useRef, useState } from "react";
import type { KeyboardEvent, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AttentionCard, PanelClient, Stage2SubState } from "../../api/client";
import {
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_WRAP_UP_GRILL,
  type BriefSummary,
  type RoundResponse,
  type Stage2ChatTurn,
} from "../../api/hub_rest";
import { isBriefArchived } from "../../lib/brief_archive";
import { messageOf } from "../../lib/format";
import {
  assembleGrillReplyMarkdown,
  canEnableFreeformOverride,
  canSubmitGrillTurn,
  clearGrillDraft,
  createEmptyGrillDraft,
  fillUnansweredWithRecommendations,
  getUnansweredQuestions,
  groupTurnsIntoArgumentRounds,
  loadGrillDraft,
  pairArgumentRoundQa,
  parseGrillAssistantMarkdown,
  partitionArgumentRounds,
  saveGrillDraft,
  type ArgumentRound,
  type GrillDraftState,
  type GrillQuestionBlock,
} from "../../lib/grill_composer";
import { AlertBanner, Badge, Button, Card, ConfirmDialog } from "../ui";
import { ExpandableMarkdown, MarkdownContent } from "../markdown";
import type { StageTwoTransition } from "./ReportPanel";

const INPUT_CLASS =
  "w-full rounded-lg border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

export interface GrillReviewPanelProps {
  client: PanelClient;
  brief: BriefSummary;
  round: RoundResponse | null;
  activeRound: number;
  substate: Stage2SubState;
  card: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
  readOnly?: boolean;
  /** When the brief is archived, keep the action dock rendered as disabled and dimmed. */
  archived?: boolean;
}

function formatTurnTime(createdAtMs: number): string {
  if (!Number.isFinite(createdAtMs) || createdAtMs <= 0) return "";
  try {
    return new Date(createdAtMs).toLocaleTimeString([], {
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return "";
  }
}

function summarizePlainText(content: string, maxLen = 80): string {
  const flat = content.replace(/\s+/g, " ").trim();
  if (flat.length <= maxLen) return flat;
  return `${flat.slice(0, maxLen)}…`;
}

function prefersReducedMotion(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
    return false;
  }
  return window.matchMedia("(prefers-reduced-motion: reduce)").matches;
}

/** Persistent single-session conversational `/grill-with-docs` panel (`ADR-0020`). */
export function GrillReviewPanel({
  client,
  brief,
  round,
  activeRound,
  substate,
  card,
  onDecided,
  readOnly = false,
  archived = false,
}: GrillReviewPanelProps): ReactElement {
  const isArchived = archived || isBriefArchived(brief);
  const isReadOnly = readOnly || isArchived;
  const { t } = useTranslation();
  const replyInputId = useId();
  const turns: Stage2ChatTurn[] = round?.chat_turns ?? [];
  const latestTurnIndex = turns.length > 0 ? (turns[turns.length - 1]?.turn_index ?? 0) : 0;

  const [draft, setDraft] = useState<GrillDraftState>(() =>
    loadGrillDraft(brief.brief_id, activeRound, latestTurnIndex),
  );
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [historyExpanded, setHistoryExpanded] = useState(false);
  const [previousRoundExpanded, setPreviousRoundExpanded] = useState(false);
  const [collapsedQuestionIds, setCollapsedQuestionIds] = useState<Record<string, boolean>>({});
  const [globalNoteOpen, setGlobalNoteOpen] = useState(false);
  const [dockMinimized, setDockMinimized] = useState(false);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [wrapUpConfirmOpen, setWrapUpConfirmOpen] = useState(false);
  const [showNewReplyPill, setShowNewReplyPill] = useState(false);
  const [focusedQuestionId, setFocusedQuestionId] = useState<string | null>(null);
  const [isMobileViewport, setIsMobileViewport] = useState(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return false;
    return window.matchMedia("(max-width: 767px)").matches;
  });

  const activeRoundRef = useRef<HTMLDivElement | null>(null);
  const globalNoteRef = useRef<HTMLTextAreaElement | null>(null);
  const questionCardRefs = useRef<Record<string, HTMLDivElement | null>>({});
  const questionInputRefs = useRef<Record<string, HTMLTextAreaElement | null>>({});
  const prevTurnsLenRef = useRef<number>(turns.length);

  // Sync mobile media query
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mq = window.matchMedia("(max-width: 767px)");
    const update = () => setIsMobileViewport(mq.matches);
    update();
    mq.addEventListener("change", update);
    return () => mq.removeEventListener("change", update);
  }, []);

  // Reload draft when brief / round / turn advances
  useEffect(() => {
    setDraft(loadGrillDraft(brief.brief_id, activeRound, latestTurnIndex));
    setCollapsedQuestionIds({});
    setGlobalNoteOpen(false);
    setShowNewReplyPill(false);
  }, [brief.brief_id, activeRound, latestTurnIndex]);

  // Persist draft to localStorage (or remove key when empty so clearGrillDraft stays clean)
  useEffect(() => {
    if (isReadOnly) return;
    const isEmpty =
      draft.globalNote === "" &&
      draft.freeformOverride === null &&
      Object.values(draft.answersByQuestionId).every((v) => v === "");
    if (isEmpty) {
      clearGrillDraft(brief.brief_id, activeRound);
    } else {
      saveGrillDraft(brief.brief_id, activeRound, latestTurnIndex, draft);
    }
  }, [brief.brief_id, activeRound, latestTurnIndex, draft, isReadOnly]);

  // Viewport protection when new assistant turn arrives
  useEffect(() => {
    const prevLen = prevTurnsLenRef.current;
    prevTurnsLenRef.current = turns.length;
    if (turns.length <= prevLen) return;

    const newest = turns[turns.length - 1];
    if (!newest || newest.role !== "assistant") return;

    const targetEl = activeRoundRef.current;
    if (!targetEl) return;

    const doc = document.documentElement;
    const nearBottom =
      doc.scrollHeight <= window.innerHeight ||
      window.innerHeight + window.scrollY >= doc.scrollHeight - 280;

    if (nearBottom) {
      targetEl.scrollIntoView?.({
        block: "start",
        behavior: prefersReducedMotion() ? "auto" : "smooth",
      });
      setShowNewReplyPill(false);
    } else {
      setShowNewReplyPill(true);
    }
  }, [turns]);

  const isWaitingAnswer = substate === "wait_grill_answer";
  const isRunning = !isArchived && (substate === "worker_exploring" || substate === "wrapping_up");
  const canInteract = !isReadOnly && isWaitingAnswer && card !== null;
  const showDock =
    isArchived || (!isReadOnly && ((isWaitingAnswer && card !== null) || isRunning));

  const argumentRounds = useMemo(() => groupTurnsIntoArgumentRounds(turns), [turns]);
  const partitioned = useMemo(
    () => partitionArgumentRounds(argumentRounds, { substate, readOnly: isReadOnly }),
    [argumentRounds, substate, isReadOnly],
  );
  const { historyRounds, previousRound, activeRound: activeArgRound, inFlightRoundNumber } =
    partitioned;
  const totalHistoryTurns = useMemo(
    () => historyRounds.reduce((sum, r) => sum + r.allTurns.length, 0),
    [historyRounds],
  );

  const previousPaired = useMemo(
    () => (previousRound ? pairArgumentRoundQa(previousRound, 72) : null),
    [previousRound],
  );

  // Determine the active assistant turn for per-question interactive cards
  const activeAssistantTurn = activeArgRound?.assistantTurn ?? null;
  const isActiveRoundInteractive =
    !isReadOnly &&
    activeAssistantTurn !== null &&
    activeArgRound !== null &&
    activeArgRound.commanderTurns.length === 0;

  const parsedActiveAssistant = useMemo(() => {
    if (!activeAssistantTurn) {
      return { introMarkdown: "", questions: [] as GrillQuestionBlock[], outroMarkdown: "" };
    }
    return parseGrillAssistantMarkdown(activeAssistantTurn.content);
  }, [activeAssistantTurn]);

  const activeQuestions = isActiveRoundInteractive ? parsedActiveAssistant.questions : [];
  const unansweredQuestions = useMemo(
    () => getUnansweredQuestions(activeQuestions, draft),
    [activeQuestions, draft],
  );
  const answeredQuestions = useMemo(
    () => activeQuestions.filter((q) => (draft.answersByQuestionId[q.id] ?? "").trim() !== ""),
    [activeQuestions, draft],
  );
  const answeredCount = answeredQuestions.length;

  const allAnsweredCollapsed =
    answeredQuestions.length > 0 &&
    answeredQuestions.every(
      (q) => collapsedQuestionIds[q.id] === true || focusedQuestionId === q.id,
    ) &&
    answeredQuestions.some((q) => collapsedQuestionIds[q.id] === true);

  const assembledReply = useMemo(
    () =>
      assembleGrillReplyMarkdown(activeQuestions, draft, {
        globalNoteHeading: t("spec.stage2.conversationalGrill.globalNoteLabel"),
      }),
    [activeQuestions, draft, t],
  );

  const canSendReply =
    canInteract && busy === null && canSubmitGrillTurn(activeQuestions, draft, "reply");
  const canWrapUp =
    canInteract && busy === null && canSubmitGrillTurn(activeQuestions, draft, "wrap_up");
  const canUseFreeform = canEnableFreeformOverride(activeQuestions, draft);
  const hasFillableRecommendations = unansweredQuestions.some(
    (q) => q.recommendationPlainText !== null,
  );

  const isStructuredWaitingMode =
    activeQuestions.length > 0 && draft.freeformOverride === null && !isRunning;
  const showGlobalNoteTextarea =
    !isStructuredWaitingMode || globalNoteOpen || draft.globalNote.trim() !== "";
  const isCompactDock = showDock && isStructuredWaitingMode && !showGlobalNoteTextarea && !previewOpen;

  function jumpToQuestion(questionId: string): void {
    const wasCollapsed = collapsedQuestionIds[questionId] === true;
    if (wasCollapsed) {
      setCollapsedQuestionIds((prev) => ({ ...prev, [questionId]: false }));
    }
    const focusAndScroll = () => {
      const cardEl = questionCardRefs.current[questionId];
      cardEl?.scrollIntoView?.({
        block: "center",
        behavior: prefersReducedMotion() ? "auto" : "smooth",
      });
      const inputEl = questionInputRefs.current[questionId];
      inputEl?.focus();
    };
    if (wasCollapsed) {
      requestAnimationFrame(focusAndScroll);
    } else {
      focusAndScroll();
    }
  }

  function handleCollapseOrExpandAnswered(): void {
    if (allAnsweredCollapsed) {
      setCollapsedQuestionIds({});
      return;
    }
    const next: Record<string, boolean> = { ...collapsedQuestionIds };
    for (const q of answeredQuestions) {
      if (focusedQuestionId !== q.id) {
        next[q.id] = true;
      }
    }
    setCollapsedQuestionIds(next);
  }

  function toggleGlobalNote(): void {
    setGlobalNoteOpen((prev) => {
      const next = !prev;
      if (next) {
        requestAnimationFrame(() => globalNoteRef.current?.focus());
      }
      return next;
    });
  }

  function updateQuestionAnswer(questionId: string, value: string): void {
    setDraft((prev) => ({
      ...prev,
      answersByQuestionId: {
        ...prev.answersByQuestionId,
        [questionId]: value,
      },
    }));
  }

  function handleAdoptRecommendation(q: GrillQuestionBlock): void {
    if (!q.recommendationPlainText) return;
    updateQuestionAnswer(q.id, q.recommendationPlainText);
    requestAnimationFrame(() => {
      const el = questionInputRefs.current[q.id];
      if (el) {
        el.focus();
        el.setSelectionRange(el.value.length, el.value.length);
      }
    });
  }

  function handleNeedsRediscussion(q: GrillQuestionBlock): void {
    const template = t("spec.stage2.conversationalGrill.needsRediscussionTemplate");
    updateQuestionAnswer(q.id, `${template} `);
    requestAnimationFrame(() => {
      const el = questionInputRefs.current[q.id];
      if (el) {
        el.focus();
        el.setSelectionRange(el.value.length, el.value.length);
      }
    });
  }

  async function submitReply(): Promise<void> {
    if (!canInteract || card === null || !canSendReply) return;
    const note = assembledReply;
    if (!note) return;

    setBusy(CARD_OPTION_REPLY_GRILL);
    setError(null);
    try {
      await client.resolveCard(card.card_id, {
        chosen_option_id: CARD_OPTION_REPLY_GRILL,
        note,
      });
      clearGrillDraft(brief.brief_id, activeRound);
      setDraft(createEmptyGrillDraft());
      setPreviewOpen(false);
      onDecided({ round: activeRound, substate: "worker_exploring" });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  async function submitWrapUp(): Promise<void> {
    if (!canInteract || card === null || !canWrapUp) return;
    const note = assembledReply;
    setBusy(CARD_OPTION_WRAP_UP_GRILL);
    setError(null);
    try {
      await client.resolveCard(card.card_id, {
        chosen_option_id: CARD_OPTION_WRAP_UP_GRILL,
        ...(note === "" ? {} : { note }),
      });
      clearGrillDraft(brief.brief_id, activeRound);
      setDraft(createEmptyGrillDraft());
      setPreviewOpen(false);
      setWrapUpConfirmOpen(false);
      onDecided({ round: activeRound, substate: "wrapping_up" });
    } catch (failure) {
      setError(messageOf(failure));
      setWrapUpConfirmOpen(false);
    } finally {
      setBusy(null);
    }
  }

  function onReplyKeyDown(event: KeyboardEvent<HTMLTextAreaElement>): void {
    if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
      event.preventDefault();
      if (event.nativeEvent.isComposing || event.keyCode === 229) {
        return;
      }
      if (canSendReply) {
        void submitReply();
      }
    }
  }

  const isMobileKeyboardCompact =
    isMobileViewport && focusedQuestionId !== null && activeQuestions.length > 0 && !dockMinimized;

  function renderTurnRoleBadge(role: Stage2ChatTurn["role"]): ReactElement {
    const isAssistant = role === "assistant";
    const isCommander = role === "commander";
    const roleLabel = isAssistant
      ? t("spec.stage2.conversationalGrill.roleAssistant")
      : isCommander
        ? t("spec.stage2.conversationalGrill.roleCommander")
        : t("spec.stage2.conversationalGrill.roleSystem");
    return (
      <Badge tone={isCommander ? "accent" : isAssistant ? "info" : "neutral"}>{roleLabel}</Badge>
    );
  }

  function renderTurnMeta(turn: Stage2ChatTurn): ReactElement {
    const rolledBack = turn.rolled_back_paths ?? [];
    const timeLabel = formatTurnTime(turn.created_at_ms);
    return (
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          {renderTurnRoleBadge(turn.role)}
          <span className="text-xs font-mono text-ink-muted">#{turn.turn_index}</span>
          {timeLabel && (
            <span
              className="text-xs text-ink-muted"
              data-testid={`grill-turn-time-${turn.turn_index}`}
            >
              {timeLabel}
            </span>
          )}
        </div>
        {rolledBack.length > 0 && (
          <Badge
            tone="warning"
            data-testid={`grill-turn-rollback-${turn.turn_index}`}
            title={rolledBack.join(", ")}
          >
            <ShieldAlert className="size-3 mr-1" aria-hidden="true" />
            {t("spec.stage2.conversationalGrill.rolledBackBadge", {
              count: rolledBack.length,
            })}
          </Badge>
        )}
      </div>
    );
  }

  function renderTurnCard(turn: Stage2ChatTurn): ReactElement {
    return (
      <div
        key={`${turn.turn_index}-${turn.role}`}
        data-testid={`grill-turn-${turn.turn_index}`}
        className={`rounded-md border p-2.5 space-y-1.5 ${
          turn.role === "commander"
            ? "border-accent/40 bg-accent/5"
            : "border-border-subtle bg-panel"
        }`}
      >
        {renderTurnMeta(turn)}
        <MarkdownContent compact content={turn.content} />
      </div>
    );
  }

  function renderHistoryRound(argRound: ArgumentRound): ReactElement {
    return (
      <div
        key={`history-round-${argRound.roundNumber}`}
        data-testid={`grill-history-round-${argRound.roundNumber}`}
        className="rounded-lg border border-border-subtle bg-elevated/40 p-3 space-y-2.5"
      >
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle pb-1.5">
          <span className="text-xs font-semibold text-ink-secondary">
            {t("spec.stage2.conversationalGrill.argumentRoundTitle", {
              round: argRound.roundNumber,
            })}
          </span>
          {argRound.rolledBackPaths.length > 0 && (
            <span className="text-xs text-status-warning font-mono">
              {t("spec.stage2.conversationalGrill.rolledBackBadge", {
                count: argRound.rolledBackPaths.length,
              })}
            </span>
          )}
        </div>
        <div className="space-y-2.5">
          {argRound.allTurns.map((turn) => renderTurnCard(turn))}
        </div>
      </div>
    );
  }

  const previousRoundTimestampTurn = previousRound
    ? (previousRound.assistantTurn ?? previousRound.allTurns[0] ?? null)
    : null;
  const previousRoundTimestamp = previousRoundTimestampTurn
    ? formatTurnTime(previousRoundTimestampTurn.created_at_ms)
    : "";
  const previousSystemFollowUps = previousRound
    ? previousRound.followUpTurns.filter((turn) => turn.role === "system")
    : [];

  return (
    <div
      className={`space-y-4 ${
        showDock ? (isCompactDock ? "pb-40 md:pb-32" : "pb-60 md:pb-52") : ""
      }`}
      data-testid="grill-review-panel"
    >
      <Card className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-base font-semibold text-ink m-0">
            {t("spec.stage2.conversationalGrill.title", { round: activeRound })}
          </h3>
          {isRunning && (
            <span className="inline-flex items-center gap-1.5 text-xs font-medium text-info">
              <Loader2 className="size-3.5 motion-safe:animate-spin" aria-hidden="true" />
              <span>
                {substate === "wrapping_up"
                  ? t("spec.stage2.conversationalGrill.wrappingUpBanner")
                  : t("spec.stage2.conversationalGrill.runningBanner")}
              </span>
            </span>
          )}
        </div>

        {turns.length === 0 ? (
          <p className="text-sm text-ink-muted m-0" data-testid="grill-empty-history">
            {t("spec.stage2.conversationalGrill.emptyHistory")}
          </p>
        ) : (
          <div className="space-y-3" data-testid="grill-chat-turns">
            {/* Tier 1: O(1) collapsed history bucket for earlier argument rounds */}
            {historyRounds.length > 0 && (
              <div data-testid="grill-history-bucket" className="space-y-2">
                {!historyExpanded ? (
                  <button
                    type="button"
                    aria-expanded={false}
                    data-testid="grill-history-bucket-toggle"
                    onClick={() => setHistoryExpanded(true)}
                    className="w-full flex items-center gap-2 rounded-lg border border-border-subtle bg-elevated/60 px-3 py-2 text-left text-xs font-medium text-ink-secondary hover:text-ink hover:border-border-strong cursor-pointer transition-colors"
                  >
                    <ChevronRight className="size-3.5 shrink-0" aria-hidden="true" />
                    <span className="truncate">
                      {t("spec.stage2.conversationalGrill.historyBucketSummary", {
                        rounds: historyRounds.length,
                        turns: totalHistoryTurns,
                      })}
                    </span>
                  </button>
                ) : (
                  <div className="rounded-lg border border-border-subtle bg-subtle/30 p-3 space-y-3">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <span className="text-xs font-medium text-ink-secondary">
                        {t("spec.stage2.conversationalGrill.historyBucketSummary", {
                          rounds: historyRounds.length,
                          turns: totalHistoryTurns,
                        })}
                      </span>
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        aria-expanded={true}
                        data-testid="grill-history-collapse-top"
                        onClick={() => setHistoryExpanded(false)}
                      >
                        <ChevronUp className="size-3.5" aria-hidden="true" />
                        <span>{t("spec.stage2.conversationalGrill.collapseHistoryBucket")}</span>
                      </Button>
                    </div>
                    <div className="space-y-2.5">
                      {historyRounds.map((hr) => renderHistoryRound(hr))}
                    </div>
                    <div className="flex justify-center pt-1">
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        data-testid="grill-history-collapse-bottom"
                        onClick={() => setHistoryExpanded(false)}
                      >
                        <ChevronUp className="size-3.5" aria-hidden="true" />
                        <span>{t("spec.stage2.conversationalGrill.collapseHistoryBucket")}</span>
                      </Button>
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* Tier 2: Compact paired summary card for the immediately preceding argument round */}
            {previousRound !== null && previousPaired !== null && (
              <section
                data-testid="grill-previous-round"
                aria-label={t("spec.stage2.conversationalGrill.previousRoundHeading", {
                  round: previousRound.roundNumber,
                })}
                className="rounded-lg border border-border-subtle bg-elevated/50 p-3 space-y-2"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      aria-expanded={previousRoundExpanded}
                      data-testid="grill-previous-round-toggle"
                      onClick={() => setPreviousRoundExpanded((prev) => !prev)}
                      className="inline-flex items-center gap-1.5 border-0 bg-transparent p-0 text-xs font-semibold text-ink hover:text-accent cursor-pointer"
                    >
                      {previousRoundExpanded ? (
                        <ChevronDown className="size-3.5 shrink-0" aria-hidden="true" />
                      ) : (
                        <ChevronRight className="size-3.5 shrink-0" aria-hidden="true" />
                      )}
                      <span>
                        {t("spec.stage2.conversationalGrill.previousRoundHeading", {
                          round: previousRound.roundNumber,
                        })}
                      </span>
                    </button>
                    {previousRoundTimestamp && previousRoundTimestampTurn && (
                      <span
                        className="text-xs text-ink-muted"
                        data-testid={`grill-turn-time-${previousRoundTimestampTurn.turn_index}`}
                      >
                        {previousRoundTimestamp}
                      </span>
                    )}
                    {previousRound.allTurns.map((turn) =>
                      (turn.rolled_back_paths?.length ?? 0) > 0 ? (
                        <Badge
                          key={`prev-rb-${turn.turn_index}`}
                          tone="warning"
                          data-testid={`grill-turn-rollback-${turn.turn_index}`}
                          title={turn.rolled_back_paths?.join(", ")}
                        >
                          <ShieldAlert className="size-3 mr-1" aria-hidden="true" />
                          {t("spec.stage2.conversationalGrill.rolledBackBadge", {
                            count: turn.rolled_back_paths?.length ?? 0,
                          })}
                        </Badge>
                      ) : null,
                    )}
                  </div>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    aria-expanded={previousRoundExpanded}
                    onClick={() => setPreviousRoundExpanded((prev) => !prev)}
                  >
                    <span>
                      {previousRoundExpanded
                        ? t("spec.stage2.conversationalGrill.collapsePreviousRound")
                        : t("spec.stage2.conversationalGrill.expandPreviousRound")}
                    </span>
                  </Button>
                </div>

                {!previousRoundExpanded ? (
                  previousPaired.pairs.length > 0 ? (
                    <ul className="m-0 p-0 list-none space-y-1 text-xs text-ink-secondary">
                      {previousPaired.pairs.map((pair) => (
                        <li key={pair.id} className="truncate">
                          <span className="font-mono font-semibold text-ink">{pair.label}</span>
                          {pair.title ? <span className="text-ink"> {pair.title}</span> : null}
                          <span className="mx-1.5 text-ink-muted" aria-hidden="true">
                            ➔
                          </span>
                          <span>
                            {pair.answerPlainSummary ||
                              t("spec.stage2.conversationalGrill.questionUnansweredSummary")}
                          </span>
                        </li>
                      ))}
                    </ul>
                  ) : (
                    <div className="space-y-1 text-xs text-ink-secondary">
                      {previousPaired.promptSummary && (
                        <p className="m-0 truncate">
                          <span className="font-semibold text-ink mr-1.5">
                            {t("spec.stage2.conversationalGrill.roleAssistant")}:
                          </span>
                          {previousPaired.promptSummary}
                        </p>
                      )}
                      {previousPaired.replySummary && (
                        <p className="m-0 truncate">
                          <span className="font-semibold text-ink mr-1.5">
                            {t("spec.stage2.conversationalGrill.roleCommander")}:
                          </span>
                          {previousPaired.replySummary}
                        </p>
                      )}
                    </div>
                  )
                ) : (
                  <div className="space-y-2.5 pt-1 border-t border-border-subtle">
                    {previousPaired.pairs.length > 0 ? (
                      <>
                        {previousPaired.pairs.map((pair) => (
                          <div
                            key={pair.id}
                            className="rounded-md border border-border-subtle bg-panel p-2.5 space-y-1.5"
                          >
                            <div className="flex flex-wrap items-center gap-2">
                              <Badge tone="info">{pair.label}</Badge>
                              {pair.title && (
                                <span className="text-xs font-semibold text-ink">{pair.title}</span>
                              )}
                            </div>
                            {pair.questionBodyMarkdown && (
                              <MarkdownContent compact content={pair.questionBodyMarkdown} />
                            )}
                            {pair.answerMarkdown && (
                              <div className="rounded border border-accent/30 bg-accent/5 px-2.5 py-1.5">
                                <MarkdownContent compact content={pair.answerMarkdown} />
                              </div>
                            )}
                          </div>
                        ))}
                        {previousPaired.extraNoteMarkdown && (
                          <div className="rounded-md border border-accent/30 bg-accent/5 p-2.5">
                            <MarkdownContent compact content={previousPaired.extraNoteMarkdown} />
                          </div>
                        )}
                        {previousSystemFollowUps.map((turn) => renderTurnCard(turn))}
                      </>
                    ) : (
                      previousRound.allTurns.map((turn) => renderTurnCard(turn))
                    )}
                  </div>
                )}
              </section>
            )}

            {/* Tier 3: Active argument round or in-flight generation card */}
            {activeArgRound !== null ? (
              <div
                ref={activeRoundRef}
                data-testid="grill-active-round"
                className="rounded-lg border border-border-subtle bg-elevated/60 p-3 space-y-3 scroll-mt-20"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge tone="info">
                      {t("spec.stage2.conversationalGrill.argumentRoundTitle", {
                        round: activeArgRound.roundNumber,
                      })}
                    </Badge>
                    {activeAssistantTurn && (
                      <>
                        <span className="text-xs font-mono text-ink-muted">
                          #{activeAssistantTurn.turn_index}
                        </span>
                        {formatTurnTime(activeAssistantTurn.created_at_ms) && (
                          <span
                            className="text-xs text-ink-muted"
                            data-testid={`grill-turn-time-${activeAssistantTurn.turn_index}`}
                          >
                            {formatTurnTime(activeAssistantTurn.created_at_ms)}
                          </span>
                        )}
                      </>
                    )}
                  </div>
                  {activeAssistantTurn && (activeAssistantTurn.rolled_back_paths?.length ?? 0) > 0 && (
                    <Badge
                      tone="warning"
                      data-testid={`grill-turn-rollback-${activeAssistantTurn.turn_index}`}
                      title={activeAssistantTurn.rolled_back_paths?.join(", ")}
                    >
                      <ShieldAlert className="size-3 mr-1" aria-hidden="true" />
                      {t("spec.stage2.conversationalGrill.rolledBackBadge", {
                        count: activeAssistantTurn.rolled_back_paths?.length ?? 0,
                      })}
                    </Badge>
                  )}
                </div>

                {activeAssistantTurn && parsedActiveAssistant.questions.length > 0 ? (
                  <div className="space-y-4">
                    {parsedActiveAssistant.introMarkdown && (
                      <ExpandableMarkdown
                        content={parsedActiveAssistant.introMarkdown}
                        maxCollapsedHeightPx={160}
                        testId="grill-active-intro"
                      />
                    )}

                    {isActiveRoundInteractive && (
                      <nav
                        aria-label={t("spec.stage2.conversationalGrill.questionsJumpLabel")}
                        data-testid="grill-questions-jump"
                        className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-border-subtle bg-panel px-3 py-2"
                      >
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="text-xs font-medium text-ink-muted mr-1">
                            {t("spec.stage2.conversationalGrill.questionsJumpLabel")}:
                          </span>
                          {parsedActiveAssistant.questions.map((q) => {
                            const answered =
                              (draft.answersByQuestionId[q.id] ?? "").trim() !== "";
                            return (
                              <button
                                key={q.id}
                                type="button"
                                onClick={() => jumpToQuestion(q.id)}
                                className={`inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-xs font-mono border cursor-pointer ${
                                  answered
                                    ? "border-success-border bg-success-bg text-status-success"
                                    : "border-border-subtle bg-subtle text-ink-secondary hover:border-accent"
                                }`}
                              >
                                <span>{answered ? "✓" : "○"}</span>
                                <span>{q.label}</span>
                              </button>
                            );
                          })}
                        </div>
                        <div className="flex items-center gap-2">
                          <span className="text-xs font-medium text-ink-secondary">
                            {t("spec.stage2.conversationalGrill.answeredProgress", {
                              answered: answeredCount,
                              total: parsedActiveAssistant.questions.length,
                            })}
                          </span>
                          {(answeredCount > 0 ||
                            Object.values(collapsedQuestionIds).some(Boolean)) && (
                            <Button
                              type="button"
                              variant="ghost"
                              size="sm"
                              data-testid="grill-collapse-answered-btn"
                              onClick={handleCollapseOrExpandAnswered}
                            >
                              <span>
                                {allAnsweredCollapsed ||
                                (answeredCount === 0 &&
                                  Object.values(collapsedQuestionIds).some(Boolean))
                                  ? t("spec.stage2.conversationalGrill.expandAllQuestions")
                                  : t("spec.stage2.conversationalGrill.collapseAnsweredQuestions", {
                                      count: answeredCount,
                                    })}
                              </span>
                            </Button>
                          )}
                        </div>
                      </nav>
                    )}

                    <div className="space-y-3">
                      {parsedActiveAssistant.questions.map((q) => {
                        const answerValue = draft.answersByQuestionId[q.id] ?? "";
                        const isAnswered = answerValue.trim() !== "";
                        const isCollapsed =
                          isActiveRoundInteractive && collapsedQuestionIds[q.id] === true;

                        return (
                          <div
                            key={q.id}
                            ref={(el) => {
                              questionCardRefs.current[q.id] = el;
                            }}
                            data-testid={`grill-question-card-${q.id}`}
                            className={`rounded-lg border bg-panel ${
                              isCollapsed ? "px-3.5 py-2" : "p-3.5 space-y-2.5"
                            } ${
                              isActiveRoundInteractive && isAnswered
                                ? "border-success-border"
                                : "border-border-subtle"
                            }`}
                          >
                            {isCollapsed ? (
                              <div className="flex items-center justify-between gap-2">
                                <button
                                  type="button"
                                  aria-expanded={false}
                                  data-testid={`grill-question-collapse-${q.id}`}
                                  onClick={() =>
                                    setCollapsedQuestionIds((prev) => ({
                                      ...prev,
                                      [q.id]: false,
                                    }))
                                  }
                                  className="min-w-0 flex-1 flex items-center gap-2 border-0 bg-transparent p-0 text-left text-xs cursor-pointer"
                                >
                                  <span
                                    className={`font-mono font-semibold shrink-0 ${
                                      isAnswered ? "text-status-success" : "text-ink-muted"
                                    }`}
                                  >
                                    {isAnswered ? "✓" : "○"} {q.label}
                                  </span>
                                  {q.title && (
                                    <span className="font-semibold text-ink shrink-0">
                                      {q.title}
                                    </span>
                                  )}
                                  <span className="text-ink-secondary truncate">
                                    {isAnswered
                                      ? summarizePlainText(answerValue, 64)
                                      : t(
                                          "spec.stage2.conversationalGrill.questionUnansweredSummary",
                                        )}
                                  </span>
                                </button>
                                <Button
                                  type="button"
                                  variant="ghost"
                                  size="sm"
                                  onClick={() => jumpToQuestion(q.id)}
                                >
                                  <span>
                                    {t("spec.stage2.conversationalGrill.expandQuestionCard")}
                                  </span>
                                </Button>
                              </div>
                            ) : (
                              <>
                                <div className="flex items-center justify-between gap-2">
                                  <div className="flex flex-wrap items-center gap-2">
                                    <Badge
                                      tone={
                                        isActiveRoundInteractive && isAnswered ? "success" : "info"
                                      }
                                    >
                                      {q.label}
                                    </Badge>
                                    {q.title && (
                                      <h4 className="text-sm font-semibold text-ink m-0">
                                        {q.title}
                                      </h4>
                                    )}
                                  </div>
                                  {isActiveRoundInteractive && (
                                    <button
                                      type="button"
                                      aria-expanded={true}
                                      data-testid={`grill-question-collapse-${q.id}`}
                                      aria-label={t(
                                        "spec.stage2.conversationalGrill.collapseQuestionCard",
                                      )}
                                      onClick={() =>
                                        setCollapsedQuestionIds((prev) => ({
                                          ...prev,
                                          [q.id]: true,
                                        }))
                                      }
                                      className="inline-flex items-center gap-1 border-0 bg-transparent px-1.5 py-0.5 text-xs text-ink-muted hover:text-ink cursor-pointer rounded shrink-0"
                                    >
                                      <ChevronUp className="size-3.5" aria-hidden="true" />
                                      <span className="hidden sm:inline">
                                        {t("spec.stage2.conversationalGrill.collapseQuestionCard")}
                                      </span>
                                    </button>
                                  )}
                                </div>

                                {q.bodyMarkdown && <MarkdownContent content={q.bodyMarkdown} />}

                                {q.recommendationMarkdown && (
                                  <div className="rounded-md border border-info-border bg-info-bg/50 px-3 py-2 space-y-1">
                                    <div className="text-xs font-semibold text-status-info">
                                      {t("spec.stage2.conversationalGrill.recommendationTitle")}
                                    </div>
                                    <MarkdownContent compact content={q.recommendationMarkdown} />
                                  </div>
                                )}

                                {isActiveRoundInteractive && draft.freeformOverride === null && (
                                  <div className="pt-1 space-y-2 border-t border-border-subtle">
                                    <div className="flex flex-wrap items-center gap-1.5">
                                      {q.recommendationPlainText && (
                                        <Button
                                          type="button"
                                          variant="secondary"
                                          size="sm"
                                          data-testid={`grill-adopt-rec-${q.id}`}
                                          disabled={!canInteract || busy !== null}
                                          onClick={() => handleAdoptRecommendation(q)}
                                        >
                                          <Sparkles className="size-3" aria-hidden="true" />
                                          <span>
                                            {t(
                                              "spec.stage2.conversationalGrill.adoptRecommendation",
                                            )}
                                          </span>
                                        </Button>
                                      )}
                                      <Button
                                        type="button"
                                        variant="ghost"
                                        size="sm"
                                        data-testid={`grill-rediscuss-${q.id}`}
                                        disabled={!canInteract || busy !== null}
                                        onClick={() => handleNeedsRediscussion(q)}
                                      >
                                        <span>
                                          {t("spec.stage2.conversationalGrill.needsRediscussion")}
                                        </span>
                                      </Button>
                                    </div>

                                    <textarea
                                      ref={(el) => {
                                        questionInputRefs.current[q.id] = el;
                                      }}
                                      rows={2}
                                      value={answerValue}
                                      disabled={!canInteract || busy !== null}
                                      onFocus={() => setFocusedQuestionId(q.id)}
                                      onBlur={() =>
                                        setFocusedQuestionId((cur) => (cur === q.id ? null : cur))
                                      }
                                      onChange={(e) => updateQuestionAnswer(q.id, e.target.value)}
                                      placeholder={t(
                                        "spec.stage2.conversationalGrill.perQuestionPlaceholder",
                                        { label: q.label },
                                      )}
                                      data-testid={`grill-question-input-${q.id}`}
                                      className={`${INPUT_CLASS} [field-sizing:content] min-h-[3.5rem] max-h-60`}
                                    />
                                  </div>
                                )}
                              </>
                            )}
                          </div>
                        );
                      })}
                    </div>

                    {parsedActiveAssistant.outroMarkdown && (
                      <MarkdownContent content={parsedActiveAssistant.outroMarkdown} />
                    )}
                  </div>
                ) : activeAssistantTurn ? (
                  <MarkdownContent content={activeAssistantTurn.content} />
                ) : null}

                {activeArgRound.followUpTurns.length > 0 && (
                  <div className="space-y-2 pt-2 border-t border-border-subtle">
                    {activeArgRound.followUpTurns.map((turn) => renderTurnCard(turn))}
                  </div>
                )}
              </div>
            ) : isRunning ? (
              <div
                data-testid="grill-in-flight-round"
                className="flex items-center gap-2 rounded-lg border border-info-border bg-info-bg/50 px-3 py-2.5 text-sm font-medium text-status-info"
              >
                <Loader2 className="size-4 motion-safe:animate-spin shrink-0" aria-hidden="true" />
                <span>
                  {substate === "wrapping_up"
                    ? t("spec.stage2.conversationalGrill.wrappingUpBanner")
                    : t("spec.stage2.conversationalGrill.inFlightNextRoundTitle", {
                        round: inFlightRoundNumber ?? argumentRounds.length + 1,
                      })}
                </span>
              </div>
            ) : null}
          </div>
        )}
      </Card>

      {showDock && (
        <div
          className="fixed inset-x-0 bottom-[calc(56px+env(safe-area-inset-bottom))] md:bottom-4 z-30 pointer-events-none px-3 sm:px-6"
          data-testid="grill-composer"
        >
          <div className="mx-auto max-w-4xl space-y-2 pointer-events-auto">
            {showNewReplyPill && (
              <div className="flex justify-center">
                <Button
                  type="button"
                  variant="primary"
                  size="sm"
                  data-testid="grill-new-reply-pill"
                  onClick={() => {
                    activeRoundRef.current?.scrollIntoView?.({
                      block: "start",
                      behavior: prefersReducedMotion() ? "auto" : "smooth",
                    });
                    setShowNewReplyPill(false);
                  }}
                >
                  <ArrowDown className="size-3.5" aria-hidden="true" />
                  <span>{t("spec.stage2.conversationalGrill.newReplyArrived")}</span>
                </Button>
              </div>
            )}

            {dockMinimized ? (
              <div className="flex items-center justify-between gap-2 rounded-full border border-border-strong bg-panel px-4 py-2 shadow-[var(--shadow-elevated)]">
                <span className="text-xs font-medium text-ink-secondary">
                  {activeQuestions.length > 0
                    ? t("spec.stage2.conversationalGrill.answeredProgress", {
                        answered: answeredCount,
                        total: activeQuestions.length,
                      })
                    : t("spec.stage2.conversationalGrill.replyLabel")}
                </span>
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  data-testid="grill-dock-toggle"
                  onClick={() => setDockMinimized(false)}
                >
                  <Maximize2 className="size-3.5" aria-hidden="true" />
                  <span>{t("spec.stage2.conversationalGrill.expandDock")}</span>
                </Button>
              </div>
            ) : isMobileKeyboardCompact ? (
              <button
                type="button"
                data-testid="grill-mobile-compact-bar"
                onClick={() => setFocusedQuestionId(null)}
                className="w-full flex items-center justify-between gap-2 rounded-full border border-border-strong bg-panel px-4 py-2 text-xs font-medium text-ink shadow-[var(--shadow-elevated)] cursor-pointer"
              >
                <span>
                  {t("spec.stage2.conversationalGrill.mobileCompactStatus", {
                    answered: answeredCount,
                    total: activeQuestions.length,
                  })}
                </span>
                <Maximize2 className="size-3.5 text-ink-muted" aria-hidden="true" />
              </button>
            ) : (
              <Card
                aria-disabled={isArchived || undefined}
                className={`space-y-3 border-border-strong shadow-[var(--shadow-elevated)]${
                  isArchived ? " opacity-50 cursor-not-allowed" : ""
                }`}
              >
                {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}

                {isRunning && (
                  <AlertBanner tone="info" liveRole="status">
                    <div className="flex items-center gap-2 text-xs">
                      <Loader2 className="size-3.5 motion-safe:animate-spin shrink-0" aria-hidden="true" />
                      <span>{t("spec.stage2.conversationalGrill.prewriteWhileRunningHint")}</span>
                    </div>
                  </AlertBanner>
                )}

                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5">
                    {activeQuestions.length > 0 ? (
                      <>
                        {activeQuestions.map((q) => {
                          const answered = (draft.answersByQuestionId[q.id] ?? "").trim() !== "";
                          return (
                            <button
                              key={q.id}
                              type="button"
                              onClick={() => jumpToQuestion(q.id)}
                              className={`inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-xs font-mono border cursor-pointer ${
                                answered
                                  ? "border-success-border bg-success-bg text-status-success"
                                  : "border-warning-border bg-warning-bg text-status-warning"
                              }`}
                            >
                              {answered ? (
                                <Check className="size-3" aria-hidden="true" />
                              ) : (
                                <span>○</span>
                              )}
                              <span>{q.label}</span>
                            </button>
                          );
                        })}
                        {hasFillableRecommendations && draft.freeformOverride === null && (
                          <Button
                            type="button"
                            variant="secondary"
                            size="sm"
                            data-testid="grill-fill-recommendations-btn"
                            disabled={!canInteract || busy !== null}
                            onClick={() =>
                              setDraft((prev) =>
                                fillUnansweredWithRecommendations(activeQuestions, prev),
                              )
                            }
                          >
                            <Sparkles className="size-3" aria-hidden="true" />
                            <span>
                              {t("spec.stage2.conversationalGrill.fillRemainingRecommendations")}
                            </span>
                          </Button>
                        )}
                      </>
                    ) : (
                      <label htmlFor={replyInputId} className="text-sm font-medium text-ink">
                        {t("spec.stage2.conversationalGrill.replyLabel")}
                      </label>
                    )}
                  </div>

                  <div className="flex items-center gap-1.5">
                    {activeQuestions.length > 0 && (
                      <>
                        {isStructuredWaitingMode && (
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            aria-expanded={showGlobalNoteTextarea}
                            data-testid="grill-toggle-global-note-btn"
                            onClick={toggleGlobalNote}
                          >
                            {!showGlobalNoteTextarea && <Plus className="size-3.5" aria-hidden="true" />}
                            <span>
                              {showGlobalNoteTextarea
                                ? t("spec.stage2.conversationalGrill.hideGlobalNote")
                                : t("spec.stage2.conversationalGrill.addGlobalNote")}
                            </span>
                          </Button>
                        )}
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          data-testid="grill-preview-toggle-btn"
                          onClick={() => setPreviewOpen((p) => !p)}
                        >
                          {previewOpen ? (
                            <EyeOff className="size-3.5" aria-hidden="true" />
                          ) : (
                            <Eye className="size-3.5" aria-hidden="true" />
                          )}
                          <span>
                            {previewOpen
                              ? t("spec.stage2.conversationalGrill.hideAssembledPreview")
                              : t("spec.stage2.conversationalGrill.previewAssembledToggle")}
                          </span>
                        </Button>

                        {draft.freeformOverride === null ? (
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            data-testid="grill-toggle-freeform-btn"
                            disabled={!canUseFreeform || isArchived || busy !== null}
                            aria-disabled={!canUseFreeform || isArchived || busy !== null || undefined}
                            className={isArchived ? "opacity-50 cursor-not-allowed" : undefined}
                            onClick={() =>
                              setDraft((prev) => ({
                                ...prev,
                                freeformOverride: assembledReply,
                              }))
                            }
                          >
                            <span>{t("spec.stage2.conversationalGrill.switchToFreeform")}</span>
                          </Button>
                        ) : (
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            data-testid="grill-toggle-freeform-btn"
                            disabled={isArchived || busy !== null}
                            aria-disabled={isArchived || busy !== null || undefined}
                            className={isArchived ? "opacity-50 cursor-not-allowed" : undefined}
                            onClick={() =>
                              setDraft((prev) => ({
                                ...prev,
                                freeformOverride: null,
                              }))
                            }
                          >
                            <span>{t("spec.stage2.conversationalGrill.switchToStructured")}</span>
                          </Button>
                        )}
                      </>
                    )}

                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      aria-label={t("spec.stage2.conversationalGrill.minimizeDock")}
                      data-testid="grill-dock-toggle"
                      onClick={() => setDockMinimized(true)}
                    >
                      <Minimize2 className="size-3.5" aria-hidden="true" />
                    </Button>
                  </div>
                </div>

                {activeQuestions.length > 0 &&
                  draft.freeformOverride === null &&
                  unansweredQuestions.length > 0 && (
                    <p
                      className="text-xs text-status-warning m-0"
                      data-testid="grill-unanswered-hint"
                    >
                      {t("spec.stage2.conversationalGrill.unansweredGateHint", {
                        questions: unansweredQuestions.map((q) => q.label).join(", "),
                      })}
                    </p>
                  )}

                {previewOpen && (
                  <div
                    data-testid="grill-assembled-preview"
                    className="max-h-44 overflow-y-auto rounded-md border border-border-subtle bg-subtle/60 p-3"
                  >
                    {assembledReply ? (
                      <MarkdownContent compact content={assembledReply} />
                    ) : (
                      <p className="text-xs text-ink-muted m-0">
                        {t("spec.stage2.conversationalGrill.assembledPreviewEmpty")}
                      </p>
                    )}
                  </div>
                )}

                {draft.freeformOverride !== null ? (
                  <div className="space-y-1">
                    <label htmlFor={replyInputId} className="block text-xs font-medium text-ink-secondary">
                      {t("spec.stage2.conversationalGrill.freeformLabel")}
                    </label>
                    <textarea
                      ref={globalNoteRef}
                      id={replyInputId}
                      rows={4}
                      value={draft.freeformOverride}
                      disabled={isArchived || busy !== null}
                      aria-disabled={isArchived || busy !== null || undefined}
                      onChange={(e) =>
                        setDraft((prev) => ({ ...prev, freeformOverride: e.target.value }))
                      }
                      onKeyDown={onReplyKeyDown}
                      data-testid="grill-reply-input"
                      className={`${INPUT_CLASS} [field-sizing:content] min-h-[5rem] max-h-48 disabled:opacity-50 disabled:cursor-not-allowed`}
                    />
                  </div>
                ) : showGlobalNoteTextarea ? (
                  <textarea
                    ref={globalNoteRef}
                    id={replyInputId}
                    rows={activeQuestions.length > 0 ? 2 : 3}
                    value={draft.globalNote}
                    disabled={isArchived || busy !== null}
                    aria-disabled={isArchived || busy !== null || undefined}
                    onChange={(e) =>
                      setDraft((prev) => ({ ...prev, globalNote: e.target.value }))
                    }
                    onKeyDown={onReplyKeyDown}
                    placeholder={
                      activeQuestions.length > 0
                        ? t("spec.stage2.conversationalGrill.globalNotePlaceholder")
                        : t("spec.stage2.conversationalGrill.replyPlaceholder")
                    }
                    data-testid="grill-reply-input"
                    className={`${INPUT_CLASS} [field-sizing:content] min-h-[3.25rem] max-h-36 disabled:opacity-50 disabled:cursor-not-allowed`}
                  />
                ) : null}

                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    variant="primary"
                    disabled={!canSendReply}
                    aria-disabled={!canSendReply || undefined}
                    aria-busy={busy === CARD_OPTION_REPLY_GRILL}
                    data-testid="grill-send-reply-btn"
                    onClick={() => void submitReply()}
                  >
                    <Send className="size-3.5" aria-hidden="true" />
                    <span>
                      {busy === CARD_OPTION_REPLY_GRILL
                        ? t("spec.stage2.conversationalGrill.sendingReply")
                        : t("spec.stage2.conversationalGrill.sendReply")}
                    </span>
                  </Button>

                  <Button
                    type="button"
                    variant="secondary"
                    disabled={!canWrapUp}
                    aria-disabled={!canWrapUp || undefined}
                    aria-busy={busy === CARD_OPTION_WRAP_UP_GRILL}
                    data-testid="grill-wrap-up-btn"
                    onClick={() => setWrapUpConfirmOpen(true)}
                  >
                    <CheckCircle2 className="size-3.5" aria-hidden="true" />
                    <span>
                      {busy === CARD_OPTION_WRAP_UP_GRILL
                        ? t("spec.stage2.conversationalGrill.wrappingUpButton")
                        : t("spec.stage2.conversationalGrill.wrapUp")}
                    </span>
                  </Button>
                </div>
              </Card>
            )}
          </div>
        </div>
      )}

      <ConfirmDialog
        open={wrapUpConfirmOpen}
        title={t("spec.stage2.conversationalGrill.wrapUpConfirmTitle")}
        description={
          assembledReply
            ? t("spec.stage2.conversationalGrill.wrapUpConfirmWithNoteBody")
            : t("spec.stage2.conversationalGrill.wrapUpConfirmBody")
        }
        confirmLabel={t("spec.stage2.conversationalGrill.wrapUpConfirmAction")}
        cancelLabel={t("common.cancel")}
        destructive={false}
        busy={busy === CARD_OPTION_WRAP_UP_GRILL}
        testId="grill-wrap-up-confirm"
        onConfirm={() => void submitWrapUp()}
        onCancel={() => setWrapUpConfirmOpen(false)}
      />
    </div>
  );
}
