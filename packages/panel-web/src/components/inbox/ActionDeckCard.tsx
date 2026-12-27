/**
 * Minimal 4-element tactile Action Deck card with unified Pointer Events gestures:
 * - Row 1: project pill + relative age + subtle icon actions (skip/drawer/inspect/delete)
 * - Row 2: bold title (15px-16px)
 * - Row 3: natural summary (13px, max 2 lines; scrollable detail for cleanup alerts)
 * - Row 4: type-specific control area & primary CTA
 *
 * Strictly obeys D-AD3:
 * - ALL 4 decks' top cards support whole-card horizontal drag (non-interactive regions)
 * - Left-swipe / `E` / Skip icon = Skip to Back (zero network, zero modal)
 * - Right-swipe / primary CTA / `Enter` = `resolvePrimaryCardIntent(card, replyDraft)`
 * - Multi-option & review-gated cards NEVER blind-fire `options[0]` on the card face;
 *   they open `DeckContextDrawer` instead.
 * - `pi` reply cards include a lightweight `已读` button (`CARD_OPTION_DISMISS_NOTICE`);
 *   empty-draft right-swipe opens `DeckContextDrawer` instead of showing an error hint.
 *
 * @see docs/specs/panel-web-action-decks.md
 */
import {
  ArrowUpRight,
  CornerDownRight,
  Info,
  Send,
  Trash2,
} from "lucide-react";
import { useState } from "react";
import type { CSSProperties, ReactElement, ReactNode } from "react";
import { useTranslation } from "react-i18next";

import type { AttentionCard, AttentionOption } from "../../api/client";
import {
  CARD_OPTION_DISMISS_NOTICE,
  CARD_OPTION_REPLY_UNMANAGED_PI,
} from "../../api/hub_rest";
import {
  canSwipeCard,
  isPiReplyCard,
  resolvePrimaryCardIntent,
  supportsCustomDecision,
  type ActionDeckId,
} from "../../lib/deck_buckets";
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
  onSkipToBack: (card: AttentionCard) => void;
  onOpenDrawer: (card: AttentionCard) => void;
  onInspect: (card: AttentionCard) => void;
  onDelete: (card: AttentionCard) => void;
  onTriggerOption: (card: AttentionCard, option: AttentionOption, textReply?: string) => void;
}

function cardTitleAndSummary(question: string): { title: string; summary: string } {
  // Keep inline `code` spans intact (identifiers like `git_ro_query` must not lose underscores);
  // only strip markdown emphasis / heading / quote markers that live outside code spans.
  const cleaned = question
    .replace(/```[\s\S]*?```/g, " ")
    .split(/(`[^`\n]+`)/g)
    .map((part) =>
      part.startsWith("`") && part.endsWith("`") && part.length > 1
        ? part
        : part.replace(/(\*\*|__|\*)(\S[\s\S]*?\S|\S)\1/g, "$2").replace(/^\s*[#>]+\s*/gm, ""),
    )
    .join("")
    .trim();
  const lines = cleaned
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  const first = lines[0] ?? "Decision required";
  const plain = (text: string): string => text.replace(/`/g, "");
  if (plain(first).length <= 68) {
    return {
      title: first,
      summary: plain(lines.slice(1).join(" ").trim()),
    };
  }
  return {
    title: `${plain(first).slice(0, 64).trim()}…`,
    summary: plain(lines.join(" ")),
  };
}

/** Render a single-line title, turning balanced `code` spans into monospace chips. */
function renderInlineCode(text: string): ReactNode {
  const parts = text.split(/`([^`]+)`/g);
  if (parts.length === 1) return text;
  return parts.map((part, index) =>
    index % 2 === 1 ? (
      <code key={index} className="inline-code-chip">
        {part}
      </code>
    ) : (
      part.replace(/`/g, "")
    ),
  );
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
  const isWorktreeCleanup = card.kind === "worktree_cleanup_failed";
  const isReplyComposer = isPiReplyCard(card);
  const isCustomQuestion = supportsCustomDecision(card);
  const swipeEligibility = canSwipeCard(card, deck);

  const replyOption =
    card.options.find((opt) => opt.option_id === CARD_OPTION_REPLY_UNMANAGED_PI) ?? null;
  const dismissNoticeOption =
    card.options.find((opt) => opt.option_id === CARD_OPTION_DISMISS_NOTICE) ?? null;

  const primaryIntent = resolvePrimaryCardIntent(card, replyDraft);
  const primaryVerbLabel =
    primaryIntent.verbKey === "inbox.decks.verbs.viewOptions"
      ? t(primaryIntent.verbKey, { count: card.options.length })
      : t(primaryIntent.verbKey);

  const executePrimaryIntent = (): void => {
    if (busy) return;
    switch (primaryIntent.kind) {
      case "inspect":
        onInspect(card);
        return;
      case "send_reply":
        setEmptyReplyNotice(false);
        onTriggerOption(card, primaryIntent.option, primaryIntent.text);
        setReplyDraft("");
        return;
      case "trigger_option":
        onTriggerOption(card, primaryIntent.option);
        return;
      case "open_drawer":
        onOpenDrawer(card);
        return;
    }
  };

  const handleSendButtonClick = (): void => {
    if (busy || !isReplyComposer || replyOption === null) return;
    const trimmed = replyDraft.trim();
    if (trimmed === "") {
      setEmptyReplyNotice(true);
      return;
    }
    setEmptyReplyNotice(false);
    onTriggerOption(card, replyOption, trimmed);
    setReplyDraft("");
  };

  const gestures = useCardGestures({
    enabled: isTop && !busy,
    swipeLeft: swipeEligibility.swipeLeft,
    swipeRight: swipeEligibility.swipeRight,
    onSwipeLeft: () => onSkipToBack(card),
    onSwipeRight: executePrimaryIntent,
  });

  const { title, summary } = cardTitleAndSummary(card.question);
  const pendingGrillCount = isGrill ? countGrillQuestions(card.question) : 0;

  const cardStyle: CSSProperties = {
    ...(gestures.style as CSSProperties),
    "--deck-accent": accentColor,
    touchAction: "pan-y",
  } as CSSProperties;

  return (
    <article
      data-testid={`deck-card-${card.card_id}`}
      data-deck={deck}
      data-tier={card.tier}
      data-kind={card.kind}
      {...(isTop ? gestures.bindings : {})}
      style={cardStyle}
      className={`deck-card-glare relative flex flex-col gap-3 rounded-2xl border bg-panel p-4 shadow-card select-none ${
        isTop && isFocusedDeck ? "deck-beam-border border-border-strong" : "border-border-subtle"
      } ${isTop ? "cursor-grab active:cursor-grabbing" : ""}`}
    >
      {shockwave && <span className="shockwave-ring" aria-hidden="true" />}

      {/* Explicit action-verb swipe direction stamps */}
      {gestures.state.swipeDirection === "left" && (
        <span
          data-testid={`swipe-stamp-left-${card.card_id}`}
          className="pointer-events-none absolute top-3 right-3 rounded-md border border-border-strong bg-elevated px-2 py-0.5 text-[11px] font-semibold text-ink-secondary"
        >
          {t("inbox.decks.swipeSkip")}
        </span>
      )}
      {gestures.state.swipeDirection === "right" && (
        <span
          data-testid={`swipe-stamp-right-${card.card_id}`}
          className="pointer-events-none absolute top-3 left-3 rounded-md border px-2 py-0.5 text-[11px] font-semibold"
          style={{
            borderColor: accentColor,
            color: accentColor,
            backgroundColor: "var(--surface-elevated)",
          }}
        >
          {primaryVerbLabel}
        </span>
      )}

      {/* Element 1: Top metadata row (project pill + age + subtle icon controls) */}
      <div className="flex items-center justify-between gap-2 min-w-0">
        <div className="flex min-w-0 items-center gap-2">
          <span
            className="inline-flex max-w-[120px] shrink-0 items-center gap-1.5 truncate rounded-full border border-border-subtle bg-elevated/80 px-2.5 py-0.5 text-[11px] font-medium text-ink-secondary"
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
          <span className="min-w-0 truncate font-mono-tabular text-[11px] text-ink-muted">{waitAge}</span>
        </div>

        <div className="flex shrink-0 items-center gap-0.5">
          <button
            type="button"
            data-testid={`skip-card-${card.card_id}`}
            onClick={() => onSkipToBack(card)}
            title={t("inbox.decks.skipToBack")}
            aria-label={t("inbox.decks.skipToBack")}
            className="inline-flex size-8 md:size-7 items-center justify-center rounded-lg text-ink-muted hover:bg-elevated hover:text-ink cursor-pointer"
          >
            <CornerDownRight className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          </button>
          <button
            type="button"
            data-testid={`drawer-card-${card.card_id}`}
            onClick={() => onOpenDrawer(card)}
            title={t("inbox.decks.openDrawer")}
            aria-label={t("inbox.decks.openDrawer")}
            className="inline-flex size-8 md:size-7 items-center justify-center rounded-lg text-ink-muted hover:bg-elevated hover:text-ink cursor-pointer"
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
              className="inline-flex size-8 md:size-7 items-center justify-center rounded-lg text-ink-muted hover:bg-elevated hover:text-ink cursor-pointer"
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
            className="inline-flex size-8 md:size-7 items-center justify-center rounded-lg text-ink-muted hover:bg-danger-bg hover:text-danger cursor-pointer"
          >
            <Trash2 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          </button>
        </div>
      </div>

      {/* Element 2: Bold title (15px-16px) */}
      <h3 className="m-0 text-[15px] leading-snug font-semibold text-ink md:text-base line-clamp-2">
        {renderInlineCode(title)}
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
        {primaryIntent.kind === "inspect" && (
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
              data-testid={`primary-action-${card.card_id}`}
              onClick={executePrimaryIntent}
              className="deck-cta inline-flex min-h-[44px] md:min-h-[36px] items-center gap-1.5 rounded-xl border px-3.5 py-2 text-xs font-semibold cursor-pointer"
            >
              <span>{primaryVerbLabel}</span>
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
                    handleSendButtonClick();
                  }
                }}
                placeholder={t("inbox.decks.replyPlaceholder")}
                className="h-10 md:h-9 min-w-0 flex-1 rounded-xl border border-border-subtle bg-well/80 px-3 text-xs text-ink placeholder:text-ink-muted focus:border-[var(--c-reply)] focus:outline-none"
              />
              <button
                type="button"
                data-testid={`reply-send-${card.card_id}`}
                disabled={busy}
                onClick={handleSendButtonClick}
                className="inline-flex min-h-[44px] md:min-h-[36px] shrink-0 items-center gap-1.5 rounded-xl border border-[var(--c-reply)]/40 bg-[var(--c-reply)]/18 px-3 text-xs font-semibold text-[var(--c-reply)] hover:bg-[var(--c-reply)]/28 disabled:opacity-50 cursor-pointer"
              >
                <Send className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("inbox.decks.replySend")}</span>
              </button>
              {dismissNoticeOption !== null && (
                <button
                  type="button"
                  data-testid={`dismiss-reply-${card.card_id}`}
                  disabled={busy}
                  onClick={() => onTriggerOption(card, dismissNoticeOption)}
                  className="inline-flex min-h-[44px] md:min-h-[36px] shrink-0 items-center rounded-xl border border-border-subtle bg-elevated px-2.5 text-xs font-medium text-ink-secondary hover:border-border-strong hover:text-ink disabled:opacity-50 cursor-pointer"
                >
                  {t("inbox.decks.verbs.markRead")}
                </button>
              )}
            </div>
            {emptyReplyNotice && (
              <p className="m-0 text-[11px] text-danger">
                {t("inbox.decks.replyEmptyHint")}
              </p>
            )}
          </div>
        )}

        {primaryIntent.kind === "trigger_option" && !isReplyComposer && (
          <div className="flex items-center justify-end gap-2">
            <button
              type="button"
              data-testid={`primary-action-${card.card_id}`}
              disabled={busy}
              onClick={executePrimaryIntent}
              className="deck-cta inline-flex min-h-[44px] md:min-h-[36px] items-center gap-1.5 rounded-xl border px-3.5 py-2 text-xs font-semibold disabled:opacity-45 cursor-pointer"
            >
              <span>{primaryVerbLabel}</span>
            </button>
          </div>
        )}

        {primaryIntent.kind === "open_drawer" && !isReplyComposer && (
          <div className="flex items-center justify-between gap-2">
            <span className="text-[11px] font-medium text-ink-muted">
              {isCustomQuestion
                ? t("inbox.decks.optionsCountWithCustom", { count: card.options.length })
                : card.options.length > 0
                  ? t("inbox.decks.optionsCount", { count: card.options.length })
                  : ""}
            </span>
            <button
              type="button"
              data-testid={`primary-action-${card.card_id}`}
              disabled={busy}
              onClick={executePrimaryIntent}
              className="deck-cta inline-flex min-h-[44px] md:min-h-[36px] items-center gap-1.5 rounded-xl border px-3.5 py-2 text-xs font-semibold disabled:opacity-45 cursor-pointer"
            >
              <span>{primaryVerbLabel}</span>
            </button>
          </div>
        )}
      </div>
    </article>
  );
}
