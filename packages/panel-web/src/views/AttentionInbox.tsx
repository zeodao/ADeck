/**
 * Action Decks — the console's landing view.
 *
 * Refactors open `AttentionCard` items into four deterministic physical card decks:
 * - `grant` (`--c-grant`): all `tier_2` cards (two-step `<dialog>` confirmation)
 * - `spec` (`--c-spec`): Stage 2 grill & spec gate (`stage2_grill` swipe-disabled, click -> Stage 2)
 * - `reply` (`--c-reply`): unmanaged interactive idle (header-only drag, non-empty reply guard)
 * - `batch` (`--c-batch`): remaining `tier_1` cards + homogeneous `QuickBatch` (excluding `stage4_sign_off`)
 *
 * @see docs/specs/panel-web-action-decks.md
 */
import "../i18n";
import {
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  FileCode2,
  Maximize2,
  MessageSquare,
  Minimize2,
  ShieldAlert,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";
import type { CSSProperties, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type {
  AttentionCard,
  AttentionKind,
  AttentionOption,
  PanelClient,
} from "../api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_REPLY_UNMANAGED_PI,
  CARD_OPTION_STAGE3_COLD_RESUME,
} from "../api/hub_rest";
import type { PanelState } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import { ActionDeckCard } from "../components/inbox/ActionDeckCard";
import { DeckContextDrawer } from "../components/inbox/DeckContextDrawer";
import { AlertBanner, ConfirmDialog } from "../components/ui";
import {
  ACTION_DECK_ORDER,
  applySkipToBack,
  bucketOpenCards,
  extractQuickBatchGroups,
  type ActionDeckId,
} from "../lib/deck_buckets";
import { formatWaitAge, messageOf } from "../lib/format";
import { hasModifierKey, shouldSuppressKeyboardShortcut } from "../lib/keyboard";
import { useRoute } from "../lib/router";
import { useAgeTick } from "../lib/use_age_tick";

/** Detail stages an AttentionCard's "Inspect" action can jump to. */
export type InspectTargetStage = "specify" | "implement" | "accept";

/** Legacy detail pane alias kept for compatibility. */
export type InspectTargetPane = "spec-studio" | "pipeline-dag";

/** Whether `card` carries a Stage 4 acceptance/recovery option (`accept_and_merge` / `accept_and_tag`). */
export function isStage4OfferCard(card: AttentionCard): boolean {
  return (
    card.kind === "stage4_sign_off" ||
    card.options.some(
      (option) =>
        option.option_id === CARD_OPTION_ACCEPT_AND_MERGE ||
        option.option_id === CARD_OPTION_ACCEPT_AND_TAG,
    )
  );
}

/** Whether `card` is a Stage 3 recovery card (`stage3_cold_resume` option). */
export function isStage3RecoveryCard(card: AttentionCard): boolean {
  return (
    card.kind === "degraded_recovery" &&
    card.options.some((option) => option.option_id === CARD_OPTION_STAGE3_COLD_RESUME)
  );
}

export type InboxCategory = "all" | "blocking" | "alerts_and_notices";

/** Which Brief Workspace stage a card's "Inspect" action opens. */
export function targetStageForCard(card: AttentionCard): InspectTargetStage {
  if (isStage4OfferCard(card)) return "accept";
  if (isStage3RecoveryCard(card)) return "implement";
  switch (card.kind) {
    case "stage3_blocked_question":
      return "implement";
    case "stage4_sign_off":
      return "accept";
    case "stage2_grill":
    case "stage2_spec_gate":
    case "pre_flight_dirty_tree":
    case "degraded_recovery":
    case "unmanaged_human_question":
    case "unmanaged_notification":
    case "unmanaged_interactive_idle":
    case "unmanaged_long_tool":
    case "unmanaged_unexpected_stop":
    case "worker_offline":
    case "worktree_cleanup_failed":
      return "specify";
  }
}

/** Which detail pane a card's "Inspect" action opens. */
export function targetPaneForCard(card: AttentionCard): InspectTargetPane {
  return targetStageForCard(card) === "specify" ? "spec-studio" : "pipeline-dag";
}

/** The one batch a Commander may resolve in a single click. */
export interface QuickBatchGroup {
  batchGroupId: string;
  cards: AttentionCard[];
}

/** What the inbox needs. */
export interface AttentionInboxProps {
  state: PanelState;
  client: PanelClient;
  now?: () => number;
  projectFilterId?: string | null;
  onInspectCard?: (
    projectId: string,
    briefId: string | null,
    targetStage: InspectTargetStage,
  ) => void;
}

const STAGE_TAGS: Record<AttentionKind, string> = {
  stage2_grill: "Stage 2 · Grill",
  stage2_spec_gate: "Stage 2 · Spec gate",
  pre_flight_dirty_tree: "Pre-flight · Dirty tree",
  stage3_blocked_question: "Stage 3 · Blocked question",
  stage4_sign_off: "Stage 4 · Sign-off",
  degraded_recovery: "Recovery · Degraded",
  unmanaged_human_question: "Unmanaged · Question",
  unmanaged_notification: "Unmanaged · Notice",
  unmanaged_interactive_idle: "Unmanaged · Idle",
  unmanaged_long_tool: "Unmanaged · Long tool",
  unmanaged_unexpected_stop: "Unmanaged · Crash",
  worker_offline: "Worker · Offline",
  worktree_cleanup_failed: "Worktree · Cleanup failed",
};

export function stageTag(kind: AttentionKind): string {
  return STAGE_TAGS[kind];
}

export function unlockBadge(card: AttentionCard): string {
  const count = card.priority.downstream_blocked_count;
  return `Unlocks ${count} downstream ${count === 1 ? "ticket" : "tickets"}`;
}

const NAMED_RECOMMENDATION = /recommends?\s+`([^`]+)`/i;

export function recommendedOption(card: AttentionCard): AttentionOption | null {
  const fallback = card.options[0];
  if (fallback === undefined) return null;

  const named = NAMED_RECOMMENDATION.exec(card.question)?.[1]?.trim().toLowerCase();
  if (named === undefined || named === "") return fallback;
  const match = card.options.find(
    (option) => option.option_id.toLowerCase() === named || option.label.toLowerCase() === named,
  );
  return match ?? fallback;
}

export function sharedBatchOptions(cards: readonly AttentionCard[]): AttentionOption[] {
  const first = cards[0];
  if (first === undefined) return [];
  if (cards.some((c) => c.kind === "stage2_grill" || c.kind === "stage2_spec_gate")) {
    return [];
  }
  const batchable = (options: readonly AttentionOption[]) =>
    options.filter((option) => option.option_id !== CARD_OPTION_REPLY_UNMANAGED_PI);
  const firstBatchable = batchable(first.options);
  if (cards.length === 1) return firstBatchable;
  const otherOptionSets = cards
    .slice(1)
    .map((card) => new Set(batchable(card.options).map((option) => option.option_id)));
  const intersection = firstBatchable.filter((option) =>
    otherOptionSets.every((set) => set.has(option.option_id)),
  );
  return intersection.length > 0 ? intersection : firstBatchable;
}

export function quickBatchGroups(state: PanelState): QuickBatchGroup[] {
  const byCardId = new Map(selectOpenCards(state).map((card) => [card.card_id, card]));
  const groups: QuickBatchGroup[] = [];
  for (const batch of state.quickBatches) {
    const cards: AttentionCard[] = [];
    for (const cardId of batch.card_ids) {
      const card = byCardId.get(cardId);
      if (card !== undefined) cards.push(card);
    }
    if (cards.length === 0) continue;
    groups.push({ batchGroupId: batch.batch_group_id, cards });
  }
  return groups;
}

const DECK_META: Record<
  ActionDeckId,
  {
    accent: string;
    icon: typeof ShieldAlert;
    labelKey:
      | "inbox.decks.grant"
      | "inbox.decks.spec"
      | "inbox.decks.reply"
      | "inbox.decks.batch";
  }
> = {
  grant: { accent: "var(--c-grant)", icon: ShieldAlert, labelKey: "inbox.decks.grant" },
  spec: { accent: "var(--c-spec)", icon: FileCode2, labelKey: "inbox.decks.spec" },
  reply: { accent: "var(--c-reply)", icon: MessageSquare, labelKey: "inbox.decks.reply" },
  batch: { accent: "var(--c-batch)", icon: CheckCircle2, labelKey: "inbox.decks.batch" },
};

export function AttentionInbox({
  state,
  client,
  now,
  projectFilterId = null,
  onInspectCard,
}: AttentionInboxProps): ReactElement {
  const { t } = useTranslation();
  const route = useRoute();
  useAgeTick();
  const currentTimeMs = now !== undefined ? now() : Date.now();

  const [focusedDeck, setFocusedDeck] = useState<ActionDeckId>("grant");
  const [mobileDeck, setMobileDeck] = useState<ActionDeckId>("grant");
  const [zenDeck, setZenDeck] = useState<ActionDeckId | null>(null);
  const [expandedDecks, setExpandedDecks] = useState<Record<ActionDeckId, boolean>>({
    grant: false,
    spec: false,
    reply: false,
    batch: false,
  });
  const [skippedByDeck, setSkippedByDeck] = useState<Record<ActionDeckId, string[]>>({
    grant: [],
    spec: [],
    reply: [],
    batch: [],
  });
  const [drawerCardId, setDrawerCardId] = useState<string | null>(null);
  const [busyCardIds, setBusyCardIds] = useState<ReadonlySet<string>>(new Set());
  const [shockwaveCardId, setShockwaveCardId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const [pendingTier2, setPendingTier2] = useState<{
    card: AttentionCard;
    option: AttentionOption;
    textReply?: string;
  } | null>(null);
  const [pendingDeleteCard, setPendingDeleteCard] = useState<AttentionCard | null>(null);

  const filterBriefId = route.kind === "inbox" ? route.filterBriefId : null;

  const openCards = useMemo(() => {
    const raw = selectOpenCards(state);
    return raw.filter((card) => {
      if (projectFilterId !== null && card.project_id !== projectFilterId) return false;
      if (filterBriefId !== null && card.brief_id !== filterBriefId) return false;
      return true;
    });
  }, [state, projectFilterId, filterBriefId]);

  const deckBuckets = useMemo(() => {
    const raw = bucketOpenCards(openCards);
    return {
      grant: applySkipToBack(raw.grant, skippedByDeck.grant),
      spec: applySkipToBack(raw.spec, skippedByDeck.spec),
      reply: applySkipToBack(raw.reply, skippedByDeck.reply),
      batch: applySkipToBack(raw.batch, skippedByDeck.batch),
    };
  }, [openCards, skippedByDeck]);

  const batchSubgroups = useMemo(
    () => extractQuickBatchGroups(deckBuckets.batch),
    [deckBuckets.batch],
  );

  // If the mobile selected deck becomes empty, smoothly fall back to the first non-empty deck.
  useEffect(() => {
    if (deckBuckets[mobileDeck].length > 0) return;
    const next = ACTION_DECK_ORDER.find((id) => deckBuckets[id].length > 0);
    if (next !== undefined && next !== mobileDeck) {
      setMobileDeck(next);
    }
  }, [deckBuckets, mobileDeck]);

  const drawerCard = useMemo(() => {
    if (drawerCardId === null) return null;
    return openCards.find((c) => c.card_id === drawerCardId) ?? null;
  }, [drawerCardId, openCards]);

  const setCardBusy = useCallback((cardId: string, busy: boolean) => {
    setBusyCardIds((prev) => {
      const next = new Set(prev);
      if (busy) next.add(cardId);
      else next.delete(cardId);
      return next;
    });
  }, []);

  const executeResolve = useCallback(
    async (card: AttentionCard, option: AttentionOption, textReply?: string): Promise<void> => {
      setActionError(null);
      setCardBusy(card.card_id, true);
      if (card.tier === "tier_2") {
        setShockwaveCardId(card.card_id);
      }
      try {
        await client.resolveCard(card.card_id, {
          chosen_option_id: option.option_id,
          ...(textReply === undefined ? {} : { note: textReply }),
        });
      } catch (failure) {
        setActionError(messageOf(failure));
      } finally {
        setCardBusy(card.card_id, false);
        window.setTimeout(() => {
          setShockwaveCardId((curr) => (curr === card.card_id ? null : curr));
        }, 520);
      }
    },
    [client, setCardBusy],
  );

  const handleTriggerOption = useCallback(
    (card: AttentionCard, option: AttentionOption, textReply?: string): void => {
      // ALL tier_2 decisions strictly require Step 1 native <dialog> confirmation first.
      if (card.tier === "tier_2") {
        setPendingTier2(
          textReply === undefined ? { card, option } : { card, option, textReply },
        );
        return;
      }
      void executeResolve(card, option, textReply);
    },
    [executeResolve],
  );

  const handleSkipToBack = useCallback((deck: ActionDeckId, card: AttentionCard): void => {
    setSkippedByDeck((prev) => ({
      ...prev,
      [deck]: [...prev[deck].filter((id) => id !== card.card_id), card.card_id],
    }));
  }, []);

  const handleInspect = useCallback(
    (card: AttentionCard): void => {
      if (!card.brief_id && card.session_id) {
        window.location.hash = `#/fleet?session=${encodeURIComponent(card.session_id)}`;
        return;
      }
      onInspectCard?.(card.project_id, card.brief_id ?? null, targetStageForCard(card));
    },
    [onInspectCard],
  );

  const handleQuickBatch = useCallback(
    async (group: QuickBatchGroup): Promise<void> => {
      const options = sharedBatchOptions(group.cards);
      const firstOption = options[0];
      if (firstOption === undefined) return;
      setActionError(null);
      for (const card of group.cards) {
        setCardBusy(card.card_id, true);
      }
      try {
        await client.resolveBatch({
          batch_group_id: group.batchGroupId,
          chosen_option_id: firstOption.option_id,
        });
      } catch (failure) {
        setActionError(messageOf(failure));
      } finally {
        for (const card of group.cards) {
          setCardBusy(card.card_id, false);
        }
      }
    },
    [client, setCardBusy],
  );

  const handleConfirmDelete = useCallback(async (): Promise<void> => {
    const target = pendingDeleteCard;
    setPendingDeleteCard(null);
    if (target === null) return;
    setActionError(null);
    setCardBusy(target.card_id, true);
    try {
      await client.deleteCard(target.card_id);
    } catch (failure) {
      setActionError(messageOf(failure));
    } finally {
      setCardBusy(target.card_id, false);
    }
  }, [client, pendingDeleteCard, setCardBusy]);

  // Keyboard shortcuts: 1-4 focus deck, E skip-to-back, Space toggle drawer, Enter primary action.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent): void => {
      if (hasModifierKey(event) || shouldSuppressKeyboardShortcut(event.target)) return;

      if (event.key === "1" || event.key === "2" || event.key === "3" || event.key === "4") {
        const idx = Number(event.key) - 1;
        const target = ACTION_DECK_ORDER[idx];
        if (target !== undefined) {
          event.preventDefault();
          setFocusedDeck(target);
          setMobileDeck(target);
        }
        return;
      }

      const activeCards = deckBuckets[focusedDeck];
      const topCard = activeCards[0];
      if (topCard === undefined) return;

      if (event.key.toLowerCase() === "e") {
        if (topCard.kind === "stage2_grill") return;
        event.preventDefault();
        handleSkipToBack(focusedDeck, topCard);
        return;
      }

      if (event.key === " ") {
        event.preventDefault();
        setDrawerCardId((curr) => (curr === topCard.card_id ? null : topCard.card_id));
        return;
      }

      if (event.key === "Enter") {
        event.preventDefault();
        if (topCard.kind === "stage2_grill") {
          handleInspect(topCard);
          return;
        }
        if (focusedDeck === "reply") return;
        const rec = recommendedOption(topCard);
        if (rec !== null) {
          handleTriggerOption(topCard, rec);
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [deckBuckets, focusedDeck, handleInspect, handleSkipToBack, handleTriggerOption]);

  const projectNameFor = (projectId: string): string =>
    state.projectsById[projectId]?.name ?? projectId;

  const isCardBriefArchived = (card: AttentionCard): boolean => {
    if (!card.brief_id) return false;
    const active = state.briefsById[card.brief_id];
    if (active !== undefined) return Boolean(active.archived_at_ms);
    return true;
  };

  const visibleDecks: readonly ActionDeckId[] =
    zenDeck !== null ? [zenDeck] : ACTION_DECK_ORDER;

  return (
    <section className="space-y-4" data-testid="action-decks-view">
      {actionError !== null && (
        <AlertBanner tone="danger" liveRole="alert">
          {actionError}
        </AlertBanner>
      )}

      {/* Mobile (< 768px) horizontal scrollable category pills */}
      <div
        role="tablist"
        aria-label={t("shell.views.inbox")}
        data-testid="mobile-deck-pills"
        className="flex items-center gap-2 overflow-x-auto pb-1 md:hidden"
      >
        {ACTION_DECK_ORDER.map((deckId) => {
          const meta = DECK_META[deckId];
          const count = deckBuckets[deckId].length;
          const active = mobileDeck === deckId;
          return (
            <button
              key={deckId}
              type="button"
              role="tab"
              data-testid={`mobile-deck-pill-${deckId}`}
              aria-selected={active}
              onClick={() => {
                setMobileDeck(deckId);
                setFocusedDeck(deckId);
              }}
              className={`inline-flex min-h-[44px] shrink-0 items-center gap-1.5 rounded-full border px-3.5 text-xs font-semibold whitespace-nowrap transition-colors cursor-pointer ${
                active
                  ? "bg-elevated text-ink border-border-strong shadow-xs"
                  : "bg-panel/70 text-ink-secondary border-border-subtle"
              }`}
              style={active ? { borderColor: meta.accent } : undefined}
            >
              <span
                className="size-2 rounded-full"
                style={{ backgroundColor: meta.accent }}
                aria-hidden="true"
              />
              <span>{t(meta.labelKey)}</span>
              <span className="font-mono-tabular text-[11px] text-ink-muted">{count}</span>
            </button>
          );
        })}
      </div>

      {/* Desktop 4-col (Tablet 2-col) / Zen Focus 1-col / Mobile single active deck */}
      <div
        className={`grid gap-5 items-start ${
          zenDeck !== null ? "grid-cols-1 max-w-2xl mx-auto" : "grid-cols-1 md:grid-cols-2 xl:grid-cols-4"
        }`}
      >
        {visibleDecks.map((deckId) => {
          const meta = DECK_META[deckId];
          const Icon = meta.icon;
          const cards = deckBuckets[deckId];
          const expanded = expandedDecks[deckId];
          const isFocused = focusedDeck === deckId;
          const hiddenOnMobile = zenDeck === null && mobileDeck !== deckId;

          return (
            <div
              key={deckId}
              data-testid={`action-deck-${deckId}`}
              onClick={() => setFocusedDeck(deckId)}
              className={`space-y-3 min-w-0 ${hiddenOnMobile ? "hidden md:block" : "block"}`}
              style={{ "--deck-accent": meta.accent } as CSSProperties}
            >
              {/* Single-row deck header: [icon] title [count] + expand/zen controls */}
              <div className="flex items-center justify-between gap-2 px-1">
                <div className="flex min-w-0 items-center gap-2">
                  <Icon
                    className="size-4 shrink-0"
                    style={{ color: meta.accent }}
                    strokeWidth={1.9}
                    aria-hidden="true"
                  />
                  <h2 className="m-0 truncate text-sm font-semibold text-ink">
                    {t(meta.labelKey)}
                  </h2>
                  <span
                    className="inline-flex min-w-[22px] items-center justify-center rounded-full border border-border-subtle bg-elevated/80 px-1.5 py-0.5 font-mono-tabular text-[11px] font-semibold text-ink"
                    data-testid={`deck-count-${deckId}`}
                  >
                    {cards.length}
                  </span>
                </div>

                <div className="flex shrink-0 items-center gap-1">
                  {cards.length > 1 && (
                    <button
                      type="button"
                      data-testid={`deck-expand-${deckId}`}
                      onClick={(event) => {
                        event.stopPropagation();
                        setExpandedDecks((prev) => ({ ...prev, [deckId]: !prev[deckId] }));
                      }}
                      className="inline-flex h-7 items-center gap-1 rounded-full border border-border-subtle bg-panel/80 px-2 text-[11px] font-medium text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer whitespace-nowrap"
                    >
                      {expanded ? (
                        <>
                          <ChevronUp className="size-3" strokeWidth={2} aria-hidden="true" />
                          <span>{t("inbox.decks.collapse")}</span>
                        </>
                      ) : (
                        <>
                          <ChevronDown className="size-3" strokeWidth={2} aria-hidden="true" />
                          <span>{t("inbox.decks.expand", { count: cards.length })}</span>
                        </>
                      )}
                    </button>
                  )}
                  <button
                    type="button"
                    data-testid={`deck-zen-${deckId}`}
                    onClick={(event) => {
                      event.stopPropagation();
                      setFocusedDeck(deckId);
                      setZenDeck((curr) => (curr === deckId ? null : deckId));
                    }}
                    title={
                      zenDeck === deckId ? t("inbox.decks.exitZen") : t("inbox.decks.zenFocus")
                    }
                    aria-label={
                      zenDeck === deckId ? t("inbox.decks.exitZen") : t("inbox.decks.zenFocus")
                    }
                    className="inline-flex size-7 items-center justify-center rounded-full border border-border-subtle bg-panel/80 text-ink-secondary hover:border-border-strong hover:text-ink cursor-pointer"
                  >
                    {zenDeck === deckId ? (
                      <Minimize2 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                    ) : (
                      <Maximize2 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                    )}
                  </button>
                </div>
              </div>

              {/* Homogeneous QuickBatch button strictly inside `batch` deck */}
              {deckId === "batch" && batchSubgroups.length > 0 && (
                <div className="flex flex-wrap gap-1.5 px-1">
                  {batchSubgroups.map((group) => (
                    <button
                      key={group.batchGroupId}
                      type="button"
                      data-testid={`quick-batch-${group.batchGroupId}`}
                      onClick={() => void handleQuickBatch(group)}
                      className="inline-flex min-h-[36px] items-center gap-1.5 rounded-full border border-[var(--c-batch)]/40 bg-[var(--c-batch)]/14 px-3 text-xs font-semibold text-[var(--c-batch)] hover:bg-[var(--c-batch)]/24 cursor-pointer"
                    >
                      <CheckCircle2 className="size-3.5" strokeWidth={2} aria-hidden="true" />
                      <span>
                        {t("inbox.decks.quickBatchButton", { count: group.cards.length })}
                      </span>
                    </button>
                  ))}
                </div>
              )}

              {/* Deck body: empty well / stacked physical pile / staggered fan */}
              {cards.length === 0 ? (
                <div className="flex h-36 items-center justify-center rounded-2xl border border-dashed border-border-subtle bg-well/40 text-xs font-medium text-ink-muted">
                  {t("inbox.decks.empty")}
                </div>
              ) : expanded ? (
                <div className="space-y-3" data-testid={`deck-fan-${deckId}`}>
                  {cards.map((card, index) => (
                    <div
                      key={card.card_id}
                      className="deck-fan-item"
                      style={{ animationDelay: `${Math.min(index, 12) * 45}ms` }}
                    >
                      <ActionDeckCard
                        card={card}
                        deck={deckId}
                        accentColor={meta.accent}
                        projectName={projectNameFor(card.project_id)}
                        isBriefArchived={isCardBriefArchived(card)}
                        waitAge={formatWaitAge(card.created_at_ms, currentTimeMs)}
                        isTop={index === 0}
                        isFocusedDeck={isFocused && index === 0}
                        shockwave={shockwaveCardId === card.card_id}
                        busy={busyCardIds.has(card.card_id)}
                        recommendedOption={recommendedOption(card)}
                        onSkipToBack={(c) => handleSkipToBack(deckId, c)}
                        onOpenDrawer={(c) => setDrawerCardId(c.card_id)}
                        onInspect={handleInspect}
                        onDelete={setPendingDeleteCard}
                        onTriggerOption={handleTriggerOption}
                      />
                    </div>
                  ))}
                </div>
              ) : (
                <div className="group relative pb-6">
                  {/* Under-stack card edge 2 */}
                  {cards.length >= 3 && (
                    <div
                      aria-hidden="true"
                      className="pointer-events-none absolute inset-x-0 top-0 h-full rounded-2xl border border-border-subtle bg-panel/45 transition-transform duration-300 ease-[cubic-bezier(0.22,1,0.36,1)] motion-reduce:transition-none group-hover:translate-y-[18px]"
                      style={{ transform: "translateY(23px) scale(0.916)" }}
                    />
                  )}
                  {/* Under-stack card edge 1 */}
                  {cards.length >= 2 && (
                    <div
                      aria-hidden="true"
                      className="pointer-events-none absolute inset-x-0 top-0 h-full rounded-2xl border border-border-subtle bg-panel/65 transition-transform duration-300 ease-[cubic-bezier(0.22,1,0.36,1)] motion-reduce:transition-none group-hover:translate-y-[9px]"
                      style={{ transform: "translateY(12px) scale(0.958)" }}
                    />
                  )}
                  {/* Top active card */}
                  <div className="relative z-10 deck-card-rise" key={cards[0]!.card_id}>
                    <ActionDeckCard
                      card={cards[0]!}
                      deck={deckId}
                      accentColor={meta.accent}
                      projectName={projectNameFor(cards[0]!.project_id)}
                      isBriefArchived={isCardBriefArchived(cards[0]!)}
                      waitAge={formatWaitAge(cards[0]!.created_at_ms, currentTimeMs)}
                      isTop
                      isFocusedDeck={isFocused}
                      shockwave={shockwaveCardId === cards[0]!.card_id}
                      busy={busyCardIds.has(cards[0]!.card_id)}
                      recommendedOption={recommendedOption(cards[0]!)}
                      onSkipToBack={(c) => handleSkipToBack(deckId, c)}
                      onOpenDrawer={(c) => setDrawerCardId(c.card_id)}
                      onInspect={handleInspect}
                      onDelete={setPendingDeleteCard}
                      onTriggerOption={handleTriggerOption}
                    />
                  </div>
                </div>
              )}
            </div>
          );
        })}
      </div>

      {/* Right Context Drawer (Desktop) / Bottom Sheet (Mobile) */}
      <DeckContextDrawer
        card={drawerCard}
        projectName={drawerCard !== null ? projectNameFor(drawerCard.project_id) : undefined}
        isBriefArchived={drawerCard !== null ? isCardBriefArchived(drawerCard) : false}
        deckAccent={drawerCard !== null ? DECK_META[focusedDeck].accent : "var(--accent-primary)"}
        waitAge={drawerCard !== null ? formatWaitAge(drawerCard.created_at_ms, currentTimeMs) : ""}
        onClose={() => setDrawerCardId(null)}
        onInspect={handleInspect}
        onSelectOption={handleTriggerOption}
      />

      {/* Native <dialog> confirmation for ALL tier_2 authorizations */}
      <ConfirmDialog
        open={pendingTier2 !== null}
        testId="tier2-confirm-dialog"
        title={t("inbox.decks.confirmTier2Title")}
        description={t("inbox.decks.confirmTier2Prompt", {
          option: pendingTier2?.option.label ?? "",
        })}
        confirmLabel={t("inbox.decks.confirmTier2Action")}
        cancelLabel={t("common.cancel")}
        destructive={false}
        onCancel={() => setPendingTier2(null)}
        onConfirm={() => {
          const target = pendingTier2;
          setPendingTier2(null);
          if (target !== null) {
            void executeResolve(target.card, target.option, target.textReply);
          }
        }}
      />

      {/* Native <dialog> confirmation for card deletion */}
      <ConfirmDialog
        open={pendingDeleteCard !== null}
        testId="delete-card-dialog"
        title={t("inbox.decks.deleteCardTitle")}
        description={t("inbox.decks.deleteCardPrompt")}
        confirmLabel={t("inbox.decks.deleteCardConfirm")}
        cancelLabel={t("common.cancel")}
        destructive
        onCancel={() => setPendingDeleteCard(null)}
        onConfirm={() => void handleConfirmDelete()}
      />
    </section>
  );
}
