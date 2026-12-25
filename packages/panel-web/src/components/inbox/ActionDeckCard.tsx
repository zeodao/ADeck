/**
 * Minimal 4-element tactile Action Deck card with Pointer Events gestures:
 * - Row 1: project pill + relative age + subtle icon actions (skip/drawer/inspect/delete)
 * - Row 2: bold title (15px-16px)
 * - Row 3: natural summary (13px, max 2 lines)
 * - Row 4: type-specific control area & primary CTA
 *
 * Strictly obeys:
 * - `stage2_grill`: swipe disabled; clicking card opens BriefWorkspace Stage 2
 * - `grant` (`tier_2`): right-swipe / 0.6s hold / button ONLY triggers Step 1 (dialog)
 * - `reply`: header-only drag; right-swipe blocked when input is empty
 *
 * @see docs/specs/panel-web-action-decks.md §1, §2, §4.1
 */
import {
  ArrowUpRight,
  CornerDownRight,
  Info,
  Send,
  ShieldAlert,
  Trash2,
} from "lucide-react";
import { useState } from "react";
import type { CSSProperties, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AttentionCard, AttentionOption } from "../../api/client";
import {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
  CARD_OPTION_REPLY_UNMANAGED_PI,
  CARD_OPTION_RETRY_WORKTREE_CLEANUP,
} from "../../api/hub_rest";
import { canSwipeCard, type ActionDeckId } from "../../lib/deck_buckets";
import { countGrillQuestions } from "../../lib/grill_composer";
import { useCardGestures } from "../../lib/use_card_gestures";

export interface ActionDeckCardProps {
  card: AttentionCard;
  deck: ActionDeckId;
  accentColor: string;
  projectName: string;
  isBriefArchived?: boolean;
  waitAge: string;
  isTop: boolean;
  isFocusedDeck: boolean;
  shockwave: boolean;
  busy: boolean;
  recommendedOption: AttentionOption | null;
  onSkipToBack: (card: AttentionCard) => void;
  onOpenDrawer: (card: AttentionCard) => void;
  onInspect: (card: AttentionCard) => void;
  onDelete: (card: AttentionCard) => void;
  onTriggerOption: (card: AttentionCard, option: AttentionOption, textReply?: string) => void;
}

function cardTitleAndSummary(question: string): { title: string; summary: string } {
  const cleaned = question
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/[#*_>`]/g, "")
    .trim();
  const lines = cleaned
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  const first = lines[0] ?? "Decision required";
  if (first.length <= 68) {
    return {
      title: first,
      summary: lines.slice(1).join(" ").trim(),
    };
  }
  return {
    title: `${first.slice(0, 64).trim()}…`,
    summary: lines.join(" "),
  };
}

export function ActionDeckCard({
  card,
  deck,
  accentColor,
  projectName,
  isBriefArchived = false,
  waitAge,
  isTop,
  isFocusedDeck,
  shockwave,
  busy,
  recommendedOption,
  onSkipToBack,
  onOpenDrawer,
  onInspect,
  onDelete,
  onTriggerOption,
}: ActionDeckCardProps): ReactElement {
  const { t } = useTranslation();
  const [replyDraft, setReplyDraft] = useState("");
  const [emptyReplyNotice, setEmptyReplyNotice] = useState(false);

  const isGrill = card.kind === "stage2_grill";
  const isSpecGate = card.kind === "stage2_spec_gate";
  const isWorktreeCleanup = card.kind === "worktree_cleanup_failed";
  const isTier2 = card.tier === "tier_2";
  const isReply = deck === "reply";
  const hasReplyOption = card.options.some(
    (opt) => opt.option_id === CARD_OPTION_REPLY_UNMANAGED_PI,
  );
  const isReplyComposer = isReply && hasReplyOption;
  const swipeEligibility = canSwipeCard(card, deck);

  const retryCleanupOption = isWorktreeCleanup
    ? (card.options.find((opt) => opt.option_id === CARD_OPTION_RETRY_WORKTREE_CLEANUP) ?? null)
    : null;
  const dismissCleanupOption = isWorktreeCleanup
    ? (card.options.find((opt) => opt.option_id === CARD_OPTION_DISMISS_WORKTREE_CLEANUP) ?? null)
    : null;

  const replyOption =
    card.options.find((opt) => opt.option_id === CARD_OPTION_REPLY_UNMANAGED_PI) ??
    null;
  const freezeOption =
    card.options.find((opt) => opt.option_id === CARD_OPTION_APPROVE_AND_FREEZE) ??
    recommendedOption;

  const triggerPrimary = (): void => {
    if (busy) return;
    if (isGrill) {
      onInspect(card);
      return;
    }
    if (isReplyComposer) {
      const trimmed = replyDraft.trim();
      if (trimmed === "") {
        setEmptyReplyNotice(true);
        return;
      }
      setEmptyReplyNotice(false);
      if (replyOption !== null) {
        onTriggerOption(card, replyOption, trimmed);
        setReplyDraft("");
      }
      return;
    }
    if (isSpecGate && freezeOption !== null) {
      onTriggerOption(card, freezeOption);
      return;
    }
    if (isWorktreeCleanup && retryCleanupOption !== null) {
      onTriggerOption(card, retryCleanupOption);
      return;
    }
    if (recommendedOption !== null) {
      onTriggerOption(card, recommendedOption);
    }
  };

  const gestures = useCardGestures({
    enabled: isTop && !busy && !isGrill,
    swipeLeft: swipeEligibility.swipeLeft,
    swipeRight: swipeEligibility.swipeRight,
    dragHandleOnly: isReplyComposer,
    holdEnabled: isTier2 && isTop,
    holdDurationMs: 600,
    onSwipeLeft: () => onSkipToBack(card),
    onSwipeRight: () => {
      if (isReplyComposer && replyDraft.trim() === "") {
        setEmptyReplyNotice(true);
        return;
      }
      triggerPrimary();
    },
    onHoldComplete: () => {
      if (isTier2 && recommendedOption !== null) {
        // Step 1 only: opens native <dialog> confirmation without resolving or leaving deck.
        onTriggerOption(card, recommendedOption);
      }
    },
  });

  const { title, summary } = cardTitleAndSummary(card.question);
  const pendingGrillCount = isGrill ? countGrillQuestions(card.question) : 0;

  const cardStyle: CSSProperties = {
    ...(gestures.style as CSSProperties),
    "--deck-accent": accentColor,
    touchAction: isGrill ? "auto" : "pan-y",
  } as CSSProperties;

  return (
    <article
      data-testid={`deck-card-${card.card_id}`}
      data-deck={deck}
      data-tier={card.tier}
      data-kind={card.kind}
      {...(isTop ? gestures.bindings : {})}
      style={cardStyle}
      onClick={
        isGrill
          ? (event) => {
              const target = event.target as HTMLElement;
              if (target.closest("button") !== null) return;
              onInspect(card);
            }
          : undefined
      }
      className={`deck-card-glare relative flex flex-col gap-3 rounded-2xl border bg-panel/92 p-4 shadow-card backdrop-blur-xl select-none ${
        isTop && isFocusedDeck ? "deck-beam-border border-border-strong" : "border-border-subtle"
      } ${isGrill ? "cursor-pointer" : isTop && !isReply ? "cursor-grab active:cursor-grabbing" : ""}`}
    >
      {shockwave && <span className="shockwave-ring" aria-hidden="true" />}

      {/* Charge bar for tier_2 0.6s press-and-hold */}
      {isTier2 && gestures.state.holding && (
        <div
          className="pointer-events-none absolute inset-x-0 top-0 h-1 overflow-hidden rounded-t-2xl bg-well"
          aria-hidden="true"
        >
          <div
            className="h-full origin-left bg-[var(--c-grant)]"
            style={{ transform: `scaleX(${gestures.state.holdProgress})` }}
          />
        </div>
      )}

      {/* Subtle swipe direction stamps */}
      {gestures.state.swipeDirection === "left" && (
        <span className="pointer-events-none absolute top-3 right-3 rounded-md border border-border-strong bg-elevated px-2 py-0.5 text-[11px] font-semibold text-ink-secondary">
          {t("inbox.decks.swipeSkip")}
        </span>
      )}
      {gestures.state.swipeDirection === "right" && (
        <span
          className="pointer-events-none absolute top-3 left-3 rounded-md border px-2 py-0.5 text-[11px] font-semibold"
          style={{
            borderColor: accentColor,
            color: accentColor,
            backgroundColor: "var(--surface-elevated)",
          }}
        >
          {t("inbox.decks.swipeAct")}
        </span>
      )}

      {/* Element 1: Top metadata row (project pill + age + subtle icon controls) */}
      <div
        data-drag-handle="true"
        className="flex items-center justify-between gap-2 min-w-0"
      >
        <div className="flex min-w-0 items-center gap-2">
          <span
            className="inline-flex max-w-[140px] items-center gap-1.5 truncate rounded-full border border-border-subtle bg-elevated/80 px-2.5 py-0.5 text-[11px] font-medium text-ink-secondary"
            title={projectName}
          >
            <span
              className="size-1.5 shrink-0 rounded-full"
              style={{ backgroundColor: accentColor }}
              aria-hidden="true"
            />
            <span className="truncate">{projectName}</span>
          </span>
          {isWorktreeCleanup && card.brief_id && (
            <code
              data-testid={`card-brief-chip-${card.card_id}`}
              className="shrink-0 max-w-[120px] truncate rounded border border-border-subtle bg-well px-1.5 py-0.5 font-mono-tabular text-[10px] text-ink-secondary"
              title={
                isBriefArchived
                  ? `${card.brief_id} (${t("inbox.worktreeCleanup.archivedBriefBadge")})`
                  : card.brief_id
              }
            >
              {card.brief_id}
            </code>
          )}
          <span className="shrink-0 font-mono-tabular text-[11px] text-ink-muted">{waitAge}</span>
        </div>

        <div className="flex shrink-0 items-center gap-0.5">
          {!isGrill && (
            <button
              type="button"
              data-testid={`skip-card-${card.card_id}`}
              onClick={() => onSkipToBack(card)}
              title={t("inbox.decks.skipToBack")}
              aria-label={t("inbox.decks.skipToBack")}
              className="inline-flex size-8 min-h-[32px] min-w-[32px] items-center justify-center rounded-lg text-ink-muted hover:bg-elevated hover:text-ink cursor-pointer"
            >
              <CornerDownRight className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            </button>
          )}
          <button
            type="button"
            data-testid={`drawer-card-${card.card_id}`}
            onClick={() => onOpenDrawer(card)}
            title={t("inbox.decks.openDrawer")}
            aria-label={t("inbox.decks.openDrawer")}
            className="inline-flex size-8 min-h-[32px] min-w-[32px] items-center justify-center rounded-lg text-ink-muted hover:bg-elevated hover:text-ink cursor-pointer"
          >
            <Info className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          </button>
          {(card.brief_id || card.session_id) && (
            <button
              type="button"
              data-testid={`inspect-card-${card.card_id}`}
              onClick={() => onInspect(card)}
              title={t("inbox.decks.inspect")}
              aria-label={t("inbox.decks.inspect")}
              className="inline-flex size-8 min-h-[32px] min-w-[32px] items-center justify-center rounded-lg text-ink-muted hover:bg-elevated hover:text-ink cursor-pointer"
            >
              <ArrowUpRight className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            </button>
          )}
          <button
            type="button"
            data-testid={`delete-card-${card.card_id}`}
            onClick={() => onDelete(card)}
            title={t("inbox.decks.deleteCard")}
            aria-label={t("inbox.decks.deleteCard")}
            className="inline-flex size-8 min-h-[32px] min-w-[32px] items-center justify-center rounded-lg text-ink-muted hover:bg-danger-bg hover:text-danger cursor-pointer"
          >
            <Trash2 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          </button>
        </div>
      </div>

      {/* Element 2: Bold title (15px-16px) */}
      <h3 className="m-0 text-[15px] leading-snug font-semibold text-ink md:text-base line-clamp-2">
        {title}
      </h3>

      {/* Element 3: Readable summary (13px, max 2 lines; full detail for cleanup alerts) */}
      {isWorktreeCleanup ? (
        summary !== "" && (
          <div
            data-testid={`worktree-cleanup-detail-${card.card_id}`}
            className="max-h-36 overflow-y-auto whitespace-pre-wrap break-words rounded-xl border border-border-subtle bg-well/70 p-2.5 font-mono-tabular text-[11px] leading-relaxed text-ink-secondary"
          >
            {card.question.split(/\r?\n/).slice(1).join("\n").trim() || summary}
          </div>
        )
      ) : (
        summary !== "" && (
          <p className="m-0 text-[13px] leading-relaxed text-ink-secondary line-clamp-2">
            {summary}
          </p>
        )
      )}

      {/* Element 4: Type-specific control area & primary CTA */}
      <div className="pt-1 space-y-2">
        {isGrill && (
          <div className="flex items-center justify-between gap-2">
            {pendingGrillCount > 0 ? (
              <span className="inline-flex items-center rounded-full border border-[var(--c-spec)]/40 bg-[var(--c-spec)]/10 px-2.5 py-0.5 text-xs font-medium text-[var(--c-spec)]">
                {t("inbox.decks.pendingQuestions", { count: pendingGrillCount })}
              </span>
            ) : (
              <span />
            )}
            <button
              type="button"
              onClick={() => onInspect(card)}
              className="inline-flex min-h-[44px] md:min-h-[36px] items-center gap-1.5 rounded-xl bg-[var(--c-spec)]/15 px-3.5 py-2 text-xs font-semibold text-[var(--c-spec)] border border-[var(--c-spec)]/35 hover:bg-[var(--c-spec)]/25 cursor-pointer"
            >
              <span>{t("inbox.decks.inspect")}</span>
              <ArrowUpRight className="size-3.5" strokeWidth={2} aria-hidden="true" />
            </button>
          </div>
        )}

        {isReplyComposer && (
          <div className="space-y-2">
            <div className="flex flex-wrap gap-1.5">
              {(["continue", "status", "pause"] as const).map((key) => {
                const phrase = t(`inbox.decks.quickReplies.${key}`);
                return (
                  <button
                    key={key}
                    type="button"
                    onClick={() => {
                      setReplyDraft(phrase);
                      setEmptyReplyNotice(false);
                    }}
                    className="rounded-full border border-border-subtle bg-elevated px-2.5 py-1 text-[11px] font-medium text-ink-secondary hover:border-[var(--c-reply)]/50 hover:text-ink cursor-pointer"
                  >
                    {phrase}
                  </button>
                );
              })}
            </div>
            <div className="flex items-center gap-2">
              <input
                type="text"
                data-testid={`reply-input-${card.card_id}`}
                value={replyDraft}
                onChange={(event) => {
                  setReplyDraft(event.target.value);
                  if (emptyReplyNotice) setEmptyReplyNotice(false);
                }}
                onKeyDown={(event) => {
                  if (event.key === "Enter" && !event.nativeEvent.isComposing) {
                    event.preventDefault();
                    triggerPrimary();
                  }
                }}
                placeholder={t("inbox.decks.replyPlaceholder")}
                className="h-10 md:h-9 min-w-0 flex-1 rounded-xl border border-border-subtle bg-well/80 px-3 text-xs text-ink placeholder:text-ink-muted focus:border-[var(--c-reply)] focus:outline-none"
              />
              <button
                type="button"
                data-testid={`reply-send-${card.card_id}`}
                disabled={busy}
                onClick={triggerPrimary}
                className="inline-flex min-h-[44px] md:min-h-[36px] shrink-0 items-center gap-1.5 rounded-xl border border-[var(--c-reply)]/40 bg-[var(--c-reply)]/18 px-3 text-xs font-semibold text-[var(--c-reply)] hover:bg-[var(--c-reply)]/28 disabled:opacity-50 cursor-pointer"
              >
                <Send className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("inbox.decks.replySend")}</span>
              </button>
            </div>
            {emptyReplyNotice && (
              <p className="m-0 text-[11px] text-[var(--c-grant)]">
                {t("inbox.decks.replyEmptyHint")}
              </p>
            )}
          </div>
        )}

        {!isGrill && !isReplyComposer && isWorktreeCleanup && (
          <div className="flex flex-wrap items-center justify-end gap-2">
            {dismissCleanupOption !== null && (
              <button
                type="button"
                data-testid={`dismiss-cleanup-${card.card_id}`}
                disabled={busy}
                onClick={() => onTriggerOption(card, dismissCleanupOption)}
                className="inline-flex min-h-[44px] md:min-h-[36px] items-center gap-1.5 rounded-xl border border-border-subtle bg-elevated px-3.5 py-2 text-xs font-medium text-ink-secondary transition-colors hover:border-border-strong hover:text-ink disabled:opacity-45 cursor-pointer"
              >
                <span>{t("inbox.worktreeCleanup.dismiss")}</span>
              </button>
            )}
            {retryCleanupOption !== null && (
              <button
                type="button"
                data-testid={`retry-cleanup-${card.card_id}`}
                disabled={busy}
                onClick={() => onTriggerOption(card, retryCleanupOption)}
                style={{
                  borderColor: `color-mix(in oklab, ${accentColor} 45%, transparent)`,
                  backgroundColor: `color-mix(in oklab, ${accentColor} 16%, transparent)`,
                  color: accentColor,
                }}
                className="inline-flex min-h-[44px] md:min-h-[36px] items-center gap-1.5 rounded-xl border px-3.5 py-2 text-xs font-semibold transition-colors hover:brightness-110 disabled:opacity-45 cursor-pointer"
              >
                <span>{t("inbox.worktreeCleanup.retry")}</span>
              </button>
            )}
          </div>
        )}

        {!isGrill && !isReplyComposer && !isWorktreeCleanup && (
          <div className="flex items-center justify-between gap-2">
            {isTier2 ? (
              <span className="inline-flex items-center gap-1 text-[11px] font-medium text-[var(--c-grant)]">
                <ShieldAlert className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("inbox.decks.holdToConfirm")}</span>
              </span>
            ) : (
              <span />
            )}
            <button
              type="button"
              data-testid={`primary-action-${card.card_id}`}
              disabled={busy || recommendedOption === null}
              onClick={triggerPrimary}
              style={{
                borderColor: `color-mix(in oklab, ${accentColor} 45%, transparent)`,
                backgroundColor: `color-mix(in oklab, ${accentColor} 16%, transparent)`,
                color: accentColor,
              }}
              className="inline-flex min-h-[44px] md:min-h-[36px] items-center gap-1.5 rounded-xl border px-3.5 py-2 text-xs font-semibold transition-colors hover:brightness-110 disabled:opacity-45 cursor-pointer"
            >
              <span>
                {isSpecGate
                  ? t("inbox.decks.approveFreeze")
                  : recommendedOption?.label ?? t("common.confirm")}
              </span>
            </button>
          </div>
        )}
      </div>
    </article>
  );
}
