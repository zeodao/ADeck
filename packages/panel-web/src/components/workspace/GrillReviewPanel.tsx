import {
  ArrowDown,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Eye,
  EyeOff,
  Loader2,
  Maximize2,
  Minimize2,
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
import { messageOf } from "../../lib/format";
import {
  assembleGrillReplyMarkdown,
  canEnableFreeformOverride,
  canSubmitGrillTurn,
  clearGrillDraft,
  createEmptyGrillDraft,
  fillUnansweredWithRecommendations,
  getUnansweredQuestions,
  loadGrillDraft,
  parseGrillAssistantMarkdown,
  saveGrillDraft,
  type GrillDraftState,
  type GrillQuestionBlock,
} from "../../lib/grill_composer";
import { AlertBanner, Badge, Button, Card, ConfirmDialog } from "../ui";
import { MarkdownContent } from "../markdown";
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
}: GrillReviewPanelProps): ReactElement {
  const { t } = useTranslation();
  const replyInputId = useId();
  const turns: Stage2ChatTurn[] = round?.chat_turns ?? [];
  const latestTurnIndex = turns.length > 0 ? (turns[turns.length - 1]?.turn_index ?? 0) : 0;

  const [draft, setDraft] = useState<GrillDraftState>(() =>
    loadGrillDraft(brief.brief_id, activeRound, latestTurnIndex),
  );
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [expandAllHistory, setExpandAllHistory] = useState(false);
  const [expandedTurnOverrides, setExpandedTurnOverrides] = useState<Record<number, boolean>>({});
  const [dockMinimized, setDockMinimized] = useState(false);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [wrapUpConfirmOpen, setWrapUpConfirmOpen] = useState(false);
  const [showNewReplyPill, setShowNewReplyPill] = useState(false);
  const [focusedQuestionId, setFocusedQuestionId] = useState<string | null>(null);
  const [isMobileViewport, setIsMobileViewport] = useState(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return false;
    return window.matchMedia("(max-width: 767px)").matches;
  });

  const turnRefs = useRef<Record<number, HTMLLIElement | null>>({});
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
    setExpandedTurnOverrides({});
    setShowNewReplyPill(false);
  }, [brief.brief_id, activeRound, latestTurnIndex]);

  // Persist draft to localStorage (or remove key when empty so clearGrillDraft stays clean)
  useEffect(() => {
    if (readOnly) return;
    const isEmpty =
      draft.globalNote === "" &&
      draft.freeformOverride === null &&
      Object.values(draft.answersByQuestionId).every((v) => v === "");
    if (isEmpty) {
      clearGrillDraft(brief.brief_id, activeRound);
    } else {
      saveGrillDraft(brief.brief_id, activeRound, latestTurnIndex, draft);
    }
  }, [brief.brief_id, activeRound, latestTurnIndex, draft, readOnly]);

  // Viewport protection when new assistant turn arrives
  useEffect(() => {
    const prevLen = prevTurnsLenRef.current;
    prevTurnsLenRef.current = turns.length;
    if (turns.length <= prevLen) return;

    const newest = turns[turns.length - 1];
    if (!newest || newest.role !== "assistant") return;

    const targetEl = turnRefs.current[newest.turn_index];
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
  const isRunning = substate === "worker_exploring" || substate === "wrapping_up";
  const canInteract = !readOnly && isWaitingAnswer && card !== null;
  const showDock = !readOnly && ((isWaitingAnswer && card !== null) || isRunning);

  // Determine the latest assistant turn for per-question interactive cards
  const latestTurn = turns.length > 0 ? turns[turns.length - 1] : undefined;
  const latestInteractiveTurnIndex =
    !readOnly && latestTurn?.role === "assistant" ? latestTurn.turn_index : null;

  const parsedLatestAssistant = useMemo(() => {
    if (latestInteractiveTurnIndex === null || !latestTurn) {
      return { introMarkdown: "", questions: [] as GrillQuestionBlock[], outroMarkdown: "" };
    }
    return parseGrillAssistantMarkdown(latestTurn.content);
  }, [latestInteractiveTurnIndex, latestTurn]);

  const activeQuestions = parsedLatestAssistant.questions;
  const unansweredQuestions = useMemo(
    () => getUnansweredQuestions(activeQuestions, draft),
    [activeQuestions, draft],
  );
  const answeredCount = activeQuestions.length - unansweredQuestions.length;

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

  // Default expanded set when turns.length > 2: latest turn + immediately preceding commander turn (if latest is assistant)
  const defaultExpandedIndices = useMemo(() => {
    const set = new Set<number>();
    if (turns.length <= 2) {
      for (const item of turns) set.add(item.turn_index);
      return set;
    }
    const last = turns[turns.length - 1];
    if (last) {
      set.add(last.turn_index);
      const prev = turns[turns.length - 2];
      if (last.role === "assistant" && prev?.role === "commander") {
        set.add(prev.turn_index);
      }
    }
    return set;
  }, [turns]);

  function isTurnExpanded(turnIndex: number): boolean {
    if (expandAllHistory) return true;
    const override = expandedTurnOverrides[turnIndex];
    if (override !== undefined) return override;
    return defaultExpandedIndices.has(turnIndex);
  }

  function jumpToQuestion(questionId: string): void {
    const cardEl = questionCardRefs.current[questionId];
    cardEl?.scrollIntoView?.({
      block: "center",
      behavior: prefersReducedMotion() ? "auto" : "smooth",
    });
    const inputEl = questionInputRefs.current[questionId];
    inputEl?.focus();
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

  return (
    <div
      className={`space-y-4 ${showDock ? "pb-64 md:pb-56" : ""}`}
      data-testid="grill-review-panel"
    >
      <Card className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-base font-semibold text-ink m-0">
            {t("spec.stage2.conversationalGrill.title", { round: activeRound })}
          </h3>
          <div className="flex flex-wrap items-center gap-2">
            {turns.length > 2 && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                data-testid="grill-toggle-all-turns"
                onClick={() => {
                  setExpandAllHistory((prev) => !prev);
                  setExpandedTurnOverrides({});
                }}
              >
                {expandAllHistory ? (
                  <>
                    <ChevronUp className="size-3.5" aria-hidden="true" />
                    <span>{t("spec.stage2.conversationalGrill.collapseHistoryTurns")}</span>
                  </>
                ) : (
                  <>
                    <ChevronDown className="size-3.5" aria-hidden="true" />
                    <span>
                      {t("spec.stage2.conversationalGrill.expandAllTurns", {
                        count: turns.length,
                      })}
                    </span>
                  </>
                )}
              </Button>
            )}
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
        </div>

        {turns.length === 0 ? (
          <p className="text-sm text-ink-muted m-0" data-testid="grill-empty-history">
            {t("spec.stage2.conversationalGrill.emptyHistory")}
          </p>
        ) : (
          <ol
            className="m-0 p-0 list-none space-y-3"
            data-testid="grill-chat-turns"
            aria-label={t("spec.stage2.conversationalGrill.title", { round: activeRound })}
          >
            {turns.map((turn) => {
              const isAssistant = turn.role === "assistant";
              const isCommander = turn.role === "commander";
              const roleLabel = isAssistant
                ? t("spec.stage2.conversationalGrill.roleAssistant")
                : isCommander
                  ? t("spec.stage2.conversationalGrill.roleCommander")
                  : t("spec.stage2.conversationalGrill.roleSystem");
              const rolledBack = turn.rolled_back_paths ?? [];
              const timeLabel = formatTurnTime(turn.created_at_ms);
              const expanded = isTurnExpanded(turn.turn_index);
              const isLatestInteractive =
                latestInteractiveTurnIndex === turn.turn_index && isAssistant;
              const parsed = isAssistant ? parseGrillAssistantMarkdown(turn.content) : null;

              return (
                <li
                  key={`${turn.turn_index}-${turn.role}`}
                  ref={(el) => {
                    turnRefs.current[turn.turn_index] = el;
                  }}
                  data-testid={`grill-turn-${turn.turn_index}`}
                  className={`rounded-lg border p-3 space-y-3 scroll-mt-20 ${
                    isCommander
                      ? "border-accent/40 bg-accent/5"
                      : isAssistant
                        ? "border-border-subtle bg-elevated/60"
                        : "border-border-subtle bg-subtle/50"
                  }`}
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <Badge tone={isCommander ? "accent" : isAssistant ? "info" : "neutral"}>
                        {roleLabel}
                      </Badge>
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
                    <div className="flex items-center gap-2">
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
                      {turns.length > 2 && (
                        <button
                          type="button"
                          aria-expanded={expanded}
                          data-testid={`grill-turn-toggle-${turn.turn_index}`}
                          onClick={() =>
                            setExpandedTurnOverrides((prev) => ({
                              ...prev,
                              [turn.turn_index]: !expanded,
                            }))
                          }
                          className="text-xs text-ink-secondary hover:text-ink border-0 bg-transparent cursor-pointer px-1.5 py-0.5 rounded"
                        >
                          {expanded ? (
                            <ChevronUp className="size-4" aria-hidden="true" />
                          ) : (
                            <ChevronDown className="size-4" aria-hidden="true" />
                          )}
                        </button>
                      )}
                    </div>
                  </div>

                  {!expanded ? (
                    <button
                      type="button"
                      onClick={() =>
                        setExpandedTurnOverrides((prev) => ({
                          ...prev,
                          [turn.turn_index]: true,
                        }))
                      }
                      className="w-full text-left border-0 bg-transparent p-0 text-xs text-ink-secondary hover:text-ink cursor-pointer truncate"
                    >
                      {summarizePlainText(turn.content)}
                    </button>
                  ) : parsed && parsed.questions.length > 0 ? (
                    <div className="space-y-4">
                      {parsed.introMarkdown && <MarkdownContent content={parsed.introMarkdown} />}

                      {isLatestInteractive && (
                        <nav
                          aria-label={t("spec.stage2.conversationalGrill.questionsJumpLabel")}
                          data-testid="grill-questions-jump"
                          className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-border-subtle bg-panel px-3 py-2"
                        >
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="text-xs font-medium text-ink-muted mr-1">
                              {t("spec.stage2.conversationalGrill.questionsJumpLabel")}:
                            </span>
                            {parsed.questions.map((q) => {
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
                          <span className="text-xs font-medium text-ink-secondary">
                            {t("spec.stage2.conversationalGrill.answeredProgress", {
                              answered: answeredCount,
                              total: parsed.questions.length,
                            })}
                          </span>
                        </nav>
                      )}

                      <div className="space-y-3">
                        {parsed.questions.map((q) => {
                          const answerValue = draft.answersByQuestionId[q.id] ?? "";
                          const isAnswered = answerValue.trim() !== "";
                          return (
                            <div
                              key={q.id}
                              ref={(el) => {
                                questionCardRefs.current[q.id] = el;
                              }}
                              data-testid={`grill-question-card-${q.id}`}
                              className={`rounded-lg border p-3.5 space-y-2.5 bg-panel ${
                                isLatestInteractive && isAnswered
                                  ? "border-success-border"
                                  : "border-border-subtle"
                              }`}
                            >
                              <div className="flex flex-wrap items-center gap-2">
                                <Badge tone={isLatestInteractive && isAnswered ? "success" : "info"}>
                                  {q.label}
                                </Badge>
                                {q.title && (
                                  <h4 className="text-sm font-semibold text-ink m-0">{q.title}</h4>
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

                              {isLatestInteractive && draft.freeformOverride === null && (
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
                                          {t("spec.stage2.conversationalGrill.adoptRecommendation")}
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
                            </div>
                          );
                        })}
                      </div>

                      {parsed.outroMarkdown && <MarkdownContent content={parsed.outroMarkdown} />}
                    </div>
                  ) : (
                    <MarkdownContent content={turn.content} />
                  )}
                </li>
              );
            })}
          </ol>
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
                    const newest = turns[turns.length - 1];
                    if (newest) {
                      turnRefs.current[newest.turn_index]?.scrollIntoView?.({
                        block: "start",
                        behavior: prefersReducedMotion() ? "auto" : "smooth",
                      });
                    }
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
              <Card className="space-y-3 border-border-strong shadow-[var(--shadow-elevated)]">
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
                            disabled={!canUseFreeform || busy !== null}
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
                            disabled={busy !== null}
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
                      id={replyInputId}
                      rows={4}
                      value={draft.freeformOverride}
                      disabled={busy !== null}
                      onChange={(e) =>
                        setDraft((prev) => ({ ...prev, freeformOverride: e.target.value }))
                      }
                      onKeyDown={onReplyKeyDown}
                      data-testid="grill-reply-input"
                      className={`${INPUT_CLASS} [field-sizing:content] min-h-[5rem] max-h-48`}
                    />
                  </div>
                ) : (
                  <textarea
                    id={replyInputId}
                    rows={activeQuestions.length > 0 ? 2 : 3}
                    value={draft.globalNote}
                    disabled={busy !== null}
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
                    className={`${INPUT_CLASS} [field-sizing:content] min-h-[3.25rem] max-h-36`}
                  />
                )}

                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    variant="primary"
                    disabled={!canSendReply}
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
