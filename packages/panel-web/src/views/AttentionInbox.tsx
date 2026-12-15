/**
 * The Attention Inbox: the console's landing view.
 *
 * Ranks open `AttentionCard` items strictly by the Hub's `selectOpenCards` order (descending
 * `priority_score`), presents a prominent Quick Batch bar for homogeneous `Tier 1` groups, and
 * highlights the recommended option and downstream unblock leverage on every card.
 *
 * @see docs/specs/m5-panel-web.md §"Implementation Decisions §2. View Component Contracts"
 * @see docs/specs/panel-web-ui-redesign.md §6.2
 */
import "../i18n";
import {
  ArrowUpRight,
  CheckCircle2,
  Inbox,
  Keyboard,
  Sparkles,
  Trash2,
  X,
  Zap,
} from "lucide-react";
import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import type { ReactElement, ReactNode } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient } from "../api/client";
import type { AttentionCard, AttentionKind, AttentionOption } from "../api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_REPLY_UNMANAGED_PI,
  CARD_OPTION_STAGE3_COLD_RESUME,
} from "../api/hub_rest";
import type { PanelState } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import {
  AlertBanner,
  Badge,
  Button,
  Card,
  ConfirmDialog,
  EmptyState,
  HeadingTooltip,
  type BadgeTone,
} from "../components/ui";
import { formatWaitAge, messageOf } from "../lib/format";
import {
  hasModifierKey,
  prefersReducedMotion,
  shouldSuppressKeyboardShortcut,
} from "../lib/keyboard";
import { navigate, useRoute } from "../lib/router";
import { agentRuntimeLabel } from "../lib/enum_labels";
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

function matchesInboxCategory(card: AttentionCard, category: InboxCategory): boolean {
  if (category === "all") return true;
  const isAlertOrNotice =
    card.kind === "unmanaged_long_tool" ||
    card.kind === "unmanaged_notification" ||
    card.kind === "unmanaged_interactive_idle";
  return category === "alerts_and_notices" ? isAlertOrNotice : !isAlertOrNotice;
}

/** Whether deleting `card` affects an active requirement gate that can also cancel its brief. */
function isGateCardWithBrief(card: AttentionCard): boolean {
  if (!card.brief_id || card.brief_id.trim() === "") return false;
  switch (card.kind) {
    case "stage2_grill":
    case "stage2_spec_gate":
    case "stage3_blocked_question":
    case "stage4_sign_off":
    case "degraded_recovery":
      return true;
    case "pre_flight_dirty_tree":
    case "unmanaged_human_question":
    case "unmanaged_notification":
    case "unmanaged_interactive_idle":
    case "unmanaged_long_tool":
    case "unmanaged_unexpected_stop":
    case "worker_offline":
      return false;
  }
}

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
      return "specify";
  }
}

/** Which detail pane a card's "Inspect" action opens. */
export function targetPaneForCard(card: AttentionCard): InspectTargetPane {
  return targetStageForCard(card) === "specify" ? "spec-studio" : "pipeline-dag";
}

/** The one batch a Commander may resolve in a single click. */
export interface QuickBatchGroup {
  /** The `batch_group_id` the Hub grouped these cards under. */
  batchGroupId: string;
  /** The group's members that are still open, in the Hub's inbox (priority) order. */
  cards: AttentionCard[];
}

/** What the inbox needs. */
export interface AttentionInboxProps {
  /** The live snapshot the shell reads from the state store. */
  state: PanelState;
  /** The REST client the Quick Batch decision goes through. */
  client: PanelClient;
  /** Clock for the wait ages, injected so a test reads a fixed "now". */
  now?: () => number;
  /** Jump from a brief/ticket-scoped card to its owning project, brief, and stage. */
  onInspectCard?: (
    projectId: string,
    briefId: string | null,
    targetStage: InspectTargetStage,
  ) => void;
}

/** The human name of each card kind, which is the stage the decision belongs to. */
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
};

/** The stage tag a card renders. */
export function stageTag(kind: AttentionKind): string {
  return STAGE_TAGS[kind];
}

/**
 * The unlock-leverage badge: the `N_downstream` the decision unblocks, which is also the dominant
 * term of the card's `priority_score`.
 */
export function unlockBadge(card: AttentionCard): string {
  const count = card.priority.downstream_blocked_count;
  return `Unlocks ${count} downstream ${count === 1 ? "ticket" : "tickets"}`;
}

/** The recommendation the Hub wrote into a card's question, e.g. ``agent recommends `Bulk insert` ``. */
const NAMED_RECOMMENDATION = /recommends?\s+`([^`]+)`/i;

/**
 * The option the inbox highlights for `card`.
 */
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

/** Options shared across every card in a homogeneous Quick Batch, preserving the first card's order. */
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

/**
 * The Hub's Quick Batches, joined to the open cards each one names.
 */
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

/** Left semantic accent bar & stage badge tone by card urgency/kind. */
function cardAccentStyle(card: AttentionCard): { borderClass: string; stageTone: BadgeTone } {
  if (card.tier === "tier_2") {
    return { borderClass: "border-l-[3px] border-l-warning", stageTone: "warning" };
  }
  switch (card.kind) {
    case "stage4_sign_off":
      return { borderClass: "border-l-[3px] border-l-merge", stageTone: "merge" };
    case "stage2_grill":
    case "stage2_spec_gate":
      return { borderClass: "border-l-[3px] border-l-accent", stageTone: "accent" };
    case "pre_flight_dirty_tree":
      return { borderClass: "border-l-[3px] border-l-warning", stageTone: "warning" };
    case "stage3_blocked_question":
    case "unmanaged_human_question":
      return { borderClass: "border-l-[3px] border-l-info", stageTone: "info" };
    case "degraded_recovery":
    case "unmanaged_unexpected_stop":
    case "worker_offline":
      return { borderClass: "border-l-[3px] border-l-danger", stageTone: "danger" };
    case "unmanaged_long_tool":
      return { borderClass: "border-l-[3px] border-l-warning", stageTone: "warning" };
    case "unmanaged_notification":
    case "unmanaged_interactive_idle":
      return { borderClass: "border-l-[3px] border-l-border-strong", stageTone: "neutral" };
  }
}

/** Highlight inline `` `code` `` spans in card questions with monospace styling. */
function renderQuestionWithCode(question: string): ReactNode {
  const parts = question.split(/(`[^`]+`)/g);
  return parts.map((part, index) => {
    if (part.startsWith("`") && part.endsWith("`") && part.length >= 2) {
      return (
        <code
          key={index}
          className="font-mono-tabular rounded border border-border-subtle bg-subtle px-1.5 py-0.5 text-xs text-ink"
        >
          {part.slice(1, -1)}
        </code>
      );
    }
    return <Fragment key={index}>{part}</Fragment>;
  });
}

/** Heuristic fallback for 6-line overflow in non-layout test environments (e.g. jsdom). */
function isOverflowHeuristic(text: string): boolean {
  return text.split("\n").length > 6 || text.length > 300;
}

/** Clamps long text to 6 lines by default with an accessible Show more / Show less toggle. */
function ExpandableText({
  text,
  children,
  className,
  testId,
}: {
  text: string;
  children?: ReactNode;
  className: string;
  testId?: string;
}): ReactElement {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const [canExpand, setCanExpand] = useState(() => isOverflowHeuristic(text));
  const contentRef = useRef<HTMLParagraphElement | null>(null);

  useEffect(() => {
    const el = contentRef.current;
    if (el === null) return;

    const measure = (): void => {
      if (expanded) return;
      if (el.clientHeight === 0 && el.scrollHeight === 0) {
        setCanExpand(isOverflowHeuristic(text));
      } else {
        setCanExpand(el.scrollHeight > el.clientHeight + 1);
      }
    };

    measure();
    if (typeof ResizeObserver === "function") {
      const observer = new ResizeObserver(measure);
      observer.observe(el);
      return () => observer.disconnect();
    }
    return undefined;
  }, [text, expanded]);

  return (
    <div className="space-y-1">
      <p
        ref={contentRef}
        data-testid={testId}
        className={`${className} ${expanded ? "" : "line-clamp-6"}`}
      >
        {children ?? text}
      </p>
      {canExpand && (
        <button
          type="button"
          aria-expanded={expanded}
          data-testid={testId !== undefined ? `${testId}-toggle` : undefined}
          onClick={() => setExpanded((prev) => !prev)}
          className="text-xs font-medium text-accent hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent cursor-pointer"
        >
          {expanded ? t("inbox.showLess") : t("inbox.showMore")}
        </button>
      )}
    </div>
  );
}

/** The Attention Inbox. */
export function AttentionInbox({
  state,
  client,
  now = () => Date.now(),
  onInspectCard,
}: AttentionInboxProps): ReactElement {
  const { t } = useTranslation();
  const route = useRoute();
  useAgeTick();

  const filterBriefId = route.kind === "inbox" ? route.filterBriefId : null;

  const [excludedCardIds, setExcludedCardIds] = useState<readonly string[]>([]);
  const [batchOptionById, setBatchOptionById] = useState<Record<string, string>>({});
  const [pendingBatchId, setPendingBatchId] = useState<string | null>(null);
  const [pendingDecision, setPendingDecision] = useState<{
    cardId: string;
    optionId: string;
  } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [outcome, setOutcome] = useState<string | null>(null);
  const [activeIndex, setActiveIndex] = useState(-1);
  const [tier2PendingConfirm, setTier2PendingConfirm] = useState<{
    card: AttentionCard;
    option: AttentionOption;
  } | null>(null);
  const [fallbackPopoverOpen, setFallbackPopoverOpen] = useState(false);
  const [pendingDeleteCard, setPendingDeleteCard] = useState<AttentionCard | null>(null);
  const [deletingCardId, setDeletingCardId] = useState<string | null>(null);
  const [category, setCategory] = useState<InboxCategory>("all");

  const popoverRef = useRef<HTMLDivElement | null>(null);
  const cardRefs = useRef(new Map<string, HTMLLIElement>());

  const nowMs = now();
  const allOpenCards = selectOpenCards(state);
  const cards = allOpenCards.filter(
    (card) =>
      (filterBriefId === null || card.brief_id === filterBriefId) &&
      matchesInboxCategory(card, category),
  );
  const allGroups = quickBatchGroups(state);
  const groups = allGroups
    .map((group) => {
      const visibleGroupCards = group.cards.filter(
        (card) =>
          (filterBriefId === null || card.brief_id === filterBriefId) &&
          matchesInboxCategory(card, category),
      );
      const hiddenCardIds = group.cards
        .filter(
          (card) =>
            !(
              (filterBriefId === null || card.brief_id === filterBriefId) &&
              matchesInboxCategory(card, category)
            ),
        )
        .map((card) => card.card_id);
      return { batchGroupId: group.batchGroupId, cards: visibleGroupCards, hiddenCardIds };
    })
    .filter((group) => group.cards.length > 0);
  const filteredBriefTitle =
    filterBriefId !== null
      ? (state.briefsById[filterBriefId]?.requirement.title ?? filterBriefId)
      : null;
  const batchedCardIds = new Set(groups.flatMap((group) => group.cards.map((card) => card.card_id)));
  const deciding = pendingDecision !== null || pendingBatchId !== null || deletingCardId !== null;
  const supportsNativePopover =
    typeof HTMLElement !== "undefined" && "popover" in HTMLElement.prototype;

  // Reset keyboard focus index when switching brief filter.
  useEffect(() => {
    setActiveIndex(-1);
  }, [filterBriefId]);

  // Keep keyboard focus index in bounds as cards arrive or resolve over SSE.
  useEffect(() => {
    if (cards.length === 0) {
      setActiveIndex(-1);
      return;
    }
    setActiveIndex((current) => (current >= cards.length ? cards.length - 1 : current));
  }, [cards.length]);

  const toggleShortcutPopover = useCallback(() => {
    const el = popoverRef.current;
    if (el !== null && typeof el.togglePopover === "function") {
      el.togglePopover();
    } else {
      setFallbackPopoverOpen((open) => !open);
    }
  }, []);

  function toggleMember(cardId: string, included: boolean): void {
    setExcludedCardIds((current) => {
      if (included) return current.filter((id) => id !== cardId);
      return current.includes(cardId) ? current : [...current, cardId];
    });
  }

  async function applyBatch(
    group: QuickBatchGroup & { hiddenCardIds: string[] },
    choice: AttentionOption | null,
    isDefaultOption: boolean,
  ): Promise<void> {
    if (choice === null) return;
    const excludedVisible = group.cards
      .filter((card) => excludedCardIds.includes(card.card_id))
      .map((card) => card.card_id);
    const excluded = Array.from(new Set([...excludedVisible, ...group.hiddenCardIds]));

    setPendingBatchId(group.batchGroupId);
    setError(null);
    setOutcome(null);
    try {
      const reply = await client.resolveBatch({
        batch_group_id: group.batchGroupId,
        chosen_option_id: choice.option_id,
        exclude_card_ids: excluded,
      });
      const count = reply.resolved_card_ids.length;
      setOutcome(
        isDefaultOption
          ? t("inbox.outcome.batchDefault", { count })
          : t("inbox.outcome.batchCustom", { label: choice.label, count }),
      );
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setPendingBatchId(null);
    }
  }

  const decide = useCallback(
    async (card: AttentionCard, option: AttentionOption, note?: string): Promise<void> => {
      setPendingDecision({ cardId: card.card_id, optionId: option.option_id });
      setError(null);
      setOutcome(null);
      try {
        const reply = await client.resolveCard(card.card_id, {
          chosen_option_id: option.option_id,
          ...(note === undefined ? {} : { note }),
        });
        const dispatched = reply.dispatched_ticket_ids.length;
        setOutcome(
          dispatched > 0
            ? t("inbox.outcome.decideDispatched", { label: option.label, count: dispatched })
            : t("inbox.outcome.decideSimple", { label: option.label }),
        );
      } catch (failure) {
        setError(messageOf(failure));
      } finally {
        setPendingDecision(null);
      }
    },
    [client, t],
  );

  const deleteCard = useCallback(
    async (card: AttentionCard, options?: { cancelBrief?: boolean }) => {
      setError(null);
      setOutcome(null);
      setDeletingCardId(card.card_id);
      try {
        await client.deleteCard(card.card_id, options);
        setOutcome(
          options?.cancelBrief === true
            ? t("inbox.deletedAndBriefCancelledOutcome", { title: card.title })
            : t("inbox.deletedOutcome", { title: card.title }),
        );
      } catch (failure) {
        setError(messageOf(failure));
      } finally {
        setDeletingCardId(null);
      }
    },
    [client, t],
  );

  // Scroll newly activated card into view when navigating with j/k or ArrowUp/ArrowDown.
  useEffect(() => {
    if (activeIndex < 0 || activeIndex >= cards.length) return;
    const activeCard = cards[activeIndex];
    if (activeCard === undefined) return;
    const node = cardRefs.current.get(activeCard.card_id);
    if (node !== undefined && typeof node.scrollIntoView === "function") {
      node.scrollIntoView({
        block: "nearest",
        behavior: prefersReducedMotion() ? "auto" : "smooth",
      });
    }
  }, [activeIndex, cards]);

  // Inbox keyboard decision flow: j/k (or ↓/↑), 1–9 options (Tier 2 guarded), Enter Inspect, ? help.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent): void => {
      if (hasModifierKey(event)) return;
      if (tier2PendingConfirm !== null || pendingDeleteCard !== null) return;
      if (shouldSuppressKeyboardShortcut(event.target)) return;

      if (event.key === "?" || (event.key === "/" && event.shiftKey)) {
        event.preventDefault();
        toggleShortcutPopover();
        return;
      }

      if (cards.length === 0) return;

      if (event.key === "j" || event.key === "ArrowDown") {
        event.preventDefault();
        setActiveIndex((current) =>
          current < 0 ? 0 : Math.min(current + 1, cards.length - 1),
        );
        return;
      }

      if (event.key === "k" || event.key === "ArrowUp") {
        event.preventDefault();
        setActiveIndex((current) => (current < 0 ? 0 : Math.max(current - 1, 0)));
        return;
      }

      const activeCard = activeIndex >= 0 ? cards[activeIndex] : undefined;
      if (activeCard === undefined) return;

      if (/^[1-9]$/.test(event.key)) {
        if (deciding) return;
        const option = activeCard.options[Number(event.key) - 1];
        if (option === undefined) return;
        event.preventDefault();
        if (activeCard.tier === "tier_2") {
          setTier2PendingConfirm({ card: activeCard, option });
        } else {
          void decide(activeCard, option);
        }
        return;
      }

      if (event.key === "Enter") {
        if (
          event.target instanceof HTMLButtonElement ||
          event.target instanceof HTMLAnchorElement ||
          (event.target instanceof HTMLElement && event.target.tagName === "SUMMARY")
        ) {
          return;
        }
        const briefId = activeCard.brief_id?.trim() ? activeCard.brief_id : null;
        const hasTicket = activeCard.ticket_id != null && activeCard.ticket_id.trim() !== "";
        if (onInspectCard !== undefined && (briefId !== null || hasTicket)) {
          event.preventDefault();
          onInspectCard(
            activeCard.project_id,
            briefId,
            targetStageForCard(activeCard),
          );
        } else if (activeCard.kind.startsWith("unmanaged_") || activeCard.kind === "worker_offline") {
          event.preventDefault();
          navigate(
            activeCard.session_id && activeCard.kind !== "worker_offline"
              ? { kind: "fleet", sessionId: activeCard.session_id }
              : { kind: "fleet" },
          );
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    activeIndex,
    cards,
    deciding,
    decide,
    onInspectCard,
    tier2PendingConfirm,
    toggleShortcutPopover,
  ]);

  return (
    <section className="space-y-5" aria-labelledby="inbox-title">
      <header className="flex flex-wrap items-end justify-between gap-3">
        <div className="space-y-1">
          <div className="flex items-center gap-2">
            <Inbox className="size-5 text-accent" strokeWidth={1.75} aria-hidden="true" />
            <HeadingTooltip content={t("inbox.subtitle")}>
              <h1 id="inbox-title" className="text-xl font-semibold tracking-tight text-ink m-0">
                {t("inbox.title")}
              </h1>
            </HeadingTooltip>
            {cards.length > 0 && (
              <Badge tone="accent" mono>
                {cards.length}
              </Badge>
            )}
          </div>
        </div>

        <div className="relative hidden md:block">
          <Button
            variant="ghost"
            size="sm"
            data-testid="inbox-shortcuts-trigger"
            {...(supportsNativePopover
              ? { popoverTarget: "inbox-shortcuts-popover" }
              : { onClick: toggleShortcutPopover })}
          >
            <Keyboard className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("shortcuts.triggerLabel")}</span>
            <kbd className="rounded border border-border-subtle bg-elevated px-1 py-0.5 font-mono-tabular text-2xs text-ink-secondary">
              ?
            </kbd>
          </Button>

          <div
            ref={popoverRef}
            id="inbox-shortcuts-popover"
            data-testid="inbox-shortcuts-popover"
            {...(supportsNativePopover
              ? ({ popover: "auto" } as Record<string, string>)
              : { hidden: !fallbackPopoverOpen })}
            className="m-auto w-80 rounded-lg border border-border-strong bg-panel p-4 text-ink shadow-[var(--shadow-elevated)] space-y-3"
          >
            <div className="flex items-center justify-between gap-2 border-b border-border-subtle pb-2">
              <div className="flex items-center gap-2">
                <Keyboard className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
                <h2 className="text-sm font-semibold text-ink m-0">
                  {t("shortcuts.popoverTitle")}
                </h2>
              </div>
              <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5 font-mono-tabular text-2xs text-ink-muted">
                ?
              </kbd>
            </div>
            <dl className="space-y-2 text-xs m-0">
              <div className="flex items-center justify-between gap-3">
                <dt className="text-ink-secondary">{t("shortcuts.moveSelection")}</dt>
                <dd className="flex items-center gap-1 m-0 font-mono-tabular">
                  <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5">
                    j
                  </kbd>
                  <span>/</span>
                  <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5">
                    k
                  </kbd>
                </dd>
              </div>
              <div className="flex items-center justify-between gap-3">
                <dt className="text-ink-secondary">{t("shortcuts.chooseOption")}</dt>
                <dd className="m-0 font-mono-tabular">
                  <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5">
                    1
                  </kbd>{" "}
                  –{" "}
                  <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5">
                    9
                  </kbd>
                </dd>
              </div>
              <div className="flex items-center justify-between gap-3">
                <dt className="text-ink-secondary">{t("shortcuts.inspectCard")}</dt>
                <dd className="m-0 font-mono-tabular">
                  <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5">
                    Enter
                  </kbd>
                </dd>
              </div>
              <div className="flex items-center justify-between gap-3">
                <dt className="text-ink-secondary">{t("shortcuts.commandPalette")}</dt>
                <dd className="m-0 font-mono-tabular">
                  <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5">
                    ⌘K
                  </kbd>
                </dd>
              </div>
              <div className="flex items-center justify-between gap-3">
                <dt className="text-ink-secondary">{t("shortcuts.toggleHelp")}</dt>
                <dd className="m-0 font-mono-tabular">
                  <kbd className="rounded border border-border-subtle bg-elevated px-1.5 py-0.5">
                    ?
                  </kbd>
                </dd>
              </div>
            </dl>
          </div>
        </div>
      </header>

      {state.quickBatchesStale && (
        <AlertBanner tone="warning" liveRole="status">
          {t("inbox.staleWarning")}
        </AlertBanner>
      )}

      <div
        className="flex flex-wrap items-center gap-1.5"
        role="group"
        aria-label="Inbox category filter"
        data-testid="inbox-category-filters"
      >
        {(["all", "blocking", "alerts_and_notices"] as const).map((cat) => {
          const active = category === cat;
          return (
            <button
              key={cat}
              type="button"
              aria-pressed={active}
              data-testid={`inbox-category-${cat}`}
              onClick={() => setCategory(cat)}
              className={`rounded-full border px-3 py-1 text-xs font-medium transition-colors cursor-pointer ${
                active
                  ? "border-accent-border bg-accent-soft text-accent"
                  : "border-border-subtle bg-panel text-ink-secondary hover:border-border-strong hover:text-ink"
              }`}
            >
              {t(`inbox.categories.${cat}`)}
            </button>
          );
        })}
      </div>

      {filterBriefId !== null && (
        <div
          data-testid="inbox-brief-filter-bar"
          className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-accent-border bg-accent-soft px-3 py-2 text-sm text-ink"
        >
          <span className="min-w-0 truncate font-medium">
            {t("inbox.filteringByBrief", { title: filteredBriefTitle })}
          </span>
          <Button
            variant="ghost"
            size="sm"
            data-testid="inbox-clear-filter"
            onClick={() => navigate({ kind: "inbox", filterBriefId: null })}
          >
            <X className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("inbox.clearFilter")}</span>
          </Button>
        </div>
      )}

      {groups.map((group) => {
        const selected = group.cards.filter((card) => !excludedCardIds.includes(card.card_id));
        const sharedOptions = sharedBatchOptions(group.cards);
        const member = group.cards[0];
        const defaultChoice = member === undefined ? null : recommendedOption(member);
        const pickedId = batchOptionById[group.batchGroupId];
        const choice =
          sharedOptions.find((option) => option.option_id === pickedId) ??
          (defaultChoice !== null &&
          sharedOptions.some((option) => option.option_id === defaultChoice.option_id)
            ? defaultChoice
            : sharedOptions[0]) ??
          null;
        const isDefaultOption =
          choice !== null &&
          defaultChoice !== null &&
          choice.option_id === defaultChoice.option_id;
        const pending = pendingBatchId === group.batchGroupId;
        const optionSelectId = `quick-batch-option-${group.batchGroupId}`;
        return (
          <Card
            key={group.batchGroupId}
            className="border-accent-border bg-accent-soft space-y-3.5"
            data-testid={`quick-batch-${group.batchGroupId}`}
            aria-labelledby={`quick-batch-title-${group.batchGroupId}`}
          >
            <div className="flex flex-col gap-3 @lg:flex-row @lg:items-center @lg:justify-between">
              <div className="flex items-center gap-2">
                <span className="flex size-7 shrink-0 items-center justify-center rounded-sm bg-accent text-accent-fg">
                  <Zap className="size-4" strokeWidth={2} aria-hidden="true" />
                </span>
                <h2
                  id={`quick-batch-title-${group.batchGroupId}`}
                  className="text-sm font-semibold text-ink m-0"
                >
                  {t("inbox.quickBatch.heading", { count: group.cards.length })}
                </h2>
              </div>

              {sharedOptions.length > 0 && (
                <div className="flex items-center gap-2">
                  <label
                    htmlFor={optionSelectId}
                    className="text-xs font-medium text-ink-secondary shrink-0"
                  >
                    {t("inbox.quickBatch.optionLabel")}
                  </label>
                  <select
                    id={optionSelectId}
                    value={choice?.option_id ?? ""}
                    disabled={pending}
                    onChange={(event) =>
                      setBatchOptionById((current) => ({
                        ...current,
                        [group.batchGroupId]: event.target.value,
                      }))
                    }
                    className="h-8 rounded-sm border border-border-strong bg-panel px-2.5 text-xs font-medium text-ink focus-visible:border-accent"
                  >
                    {sharedOptions.map((option) => (
                      <option key={option.option_id} value={option.option_id}>
                        {option.label}
                      </option>
                    ))}
                  </select>
                </div>
              )}
            </div>

            <p className="text-xs text-ink-secondary m-0">
              {t("inbox.quickBatch.note", {
                option: choice?.label ?? t("inbox.quickBatch.recommendedFallback"),
                count: selected.length,
              })}
            </p>

            <ul className="space-y-2 m-0 p-0 list-none">
              {group.cards.map((card) => (
                <li
                  key={card.card_id}
                  className="rounded-sm border border-border-subtle bg-panel/90 px-3 py-2"
                >
                  <label className="flex items-center gap-2.5 cursor-pointer text-sm font-medium text-ink">
                    <input
                      type="checkbox"
                      checked={!excludedCardIds.includes(card.card_id)}
                      onChange={(event) => toggleMember(card.card_id, event.target.checked)}
                      className="size-4 rounded border-border-strong accent-accent"
                    />
                    <span className="quick-batch-item-title">{card.title}</span>
                  </label>
                  {card.question.trim() !== "" && (
                    <p
                      className="mt-1 pl-6 text-xs text-ink-secondary m-0"
                      data-testid={`quick-batch-summary-${card.card_id}`}
                    >
                      {card.question}
                    </p>
                  )}
                </li>
              ))}
            </ul>

            <div className="flex flex-wrap items-center justify-end gap-2">
              <Button
                variant="primary"
                className="w-full @md:w-auto"
                disabled={pending || selected.length === 0 || choice === null}
                onClick={() => void applyBatch(group, choice, isDefaultOption)}
              >
                {pending
                  ? t("inbox.quickBatch.approving")
                  : isDefaultOption || choice === null
                    ? t("inbox.quickBatch.approveCount", { count: selected.length })
                    : t("inbox.quickBatch.applyOptionCount", {
                        label: choice.label,
                        count: selected.length,
                      })}
              </Button>
            </div>
          </Card>
        );
      })}

      {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
      {outcome !== null && (
        <AlertBanner tone="success" liveRole="status">
          {outcome}
        </AlertBanner>
      )}

      {cards.length === 0 ? (
        <EmptyState
          className="inbox-empty"
          icon={<CheckCircle2 className="size-5" strokeWidth={1.75} aria-hidden="true" />}
          title={t("inbox.emptyTitle")}
          description={t("inbox.empty")}
        />
      ) : (
        <ol className="inbox-cards space-y-3 m-0 p-0 list-none" data-testid="inbox-cards">
          {cards.map((card, index) => (
            <CardItem
              key={card.card_id}
              refCallback={(node) => {
                if (node === null) {
                  cardRefs.current.delete(card.card_id);
                } else {
                  cardRefs.current.set(card.card_id, node);
                }
              }}
              card={card}
              projectName={
                state.projectsById[card.project_id]?.is_anonymous
                  ? t("inbox.anonymousProject")
                  : (state.projectsById[card.project_id]?.name ?? t("inbox.unknownProject"))
              }
              briefTitle={
                card.brief_id && card.brief_id.trim() !== ""
                  ? (state.briefsById[card.brief_id]?.requirement.title ?? t("inbox.unknownBrief"))
                  : null
              }
              nowMs={nowMs}
              batched={batchedCardIds.has(card.card_id)}
              keyboardActive={index === activeIndex}
              pendingOptionId={
                pendingDecision !== null && pendingDecision.cardId === card.card_id
                  ? pendingDecision.optionId
                  : null
              }
              deciding={deciding}
              onDecide={(option, note) => void decide(card, option, note)}
              onDelete={() => setPendingDeleteCard(card)}
              {...(onInspectCard === undefined ? {} : { onInspectCard })}
            />
          ))}
        </ol>
      )}

      <ConfirmDialog
        open={tier2PendingConfirm !== null}
        title={t("shortcuts.tier2ConfirmTitle")}
        description={
          tier2PendingConfirm === null
            ? ""
            : t("shortcuts.tier2ConfirmPrompt", {
                option: tier2PendingConfirm.option.label,
                title: tier2PendingConfirm.card.title,
              })
        }
        confirmLabel={t("shortcuts.tier2ConfirmButton", {
          option: tier2PendingConfirm?.option.label ?? "",
        })}
        cancelLabel={t("common.cancel")}
        destructive
        busy={deciding}
        testId="tier2-keyboard-confirm"
        onConfirm={() => {
          const pending = tier2PendingConfirm;
          setTier2PendingConfirm(null);
          if (pending !== null) {
            void decide(pending.card, pending.option);
          }
        }}
        onCancel={() => setTier2PendingConfirm(null)}
      />

      <ConfirmDialog
        open={pendingDeleteCard !== null}
        title={t("inbox.deleteTitle")}
        description={
          pendingDeleteCard === null
            ? ""
            : isGateCardWithBrief(pendingDeleteCard)
              ? t("inbox.deleteGatePrompt", { title: pendingDeleteCard.title })
              : t("inbox.deletePrompt", { title: pendingDeleteCard.title })
        }
        confirmLabel={
          deletingCardId !== null ? t("inbox.deleting") : t("inbox.deleteConfirm")
        }
        cancelLabel={t("common.cancel")}
        secondaryLabel={
          pendingDeleteCard !== null && isGateCardWithBrief(pendingDeleteCard)
            ? t("inbox.deleteCancelBrief")
            : undefined
        }
        secondaryTestId="delete-card-cancel-brief"
        destructive
        busy={deletingCardId !== null}
        testId="delete-card-confirm"
        onConfirm={() => {
          const target = pendingDeleteCard;
          setPendingDeleteCard(null);
          if (target !== null) {
            void deleteCard(target);
          }
        }}
        onSecondary={() => {
          const target = pendingDeleteCard;
          setPendingDeleteCard(null);
          if (target !== null) {
            void deleteCard(target, { cancelBrief: true });
          }
        }}
        onCancel={() => setPendingDeleteCard(null)}
      />
    </section>
  );
}

/** One card of the ranked feed, with the controls that decide or inspect it. */
function CardItem({
  refCallback,
  card,
  projectName,
  briefTitle,
  nowMs,
  batched,
  keyboardActive,
  pendingOptionId,
  deciding,
  onDecide,
  onDelete,
  onInspectCard,
}: {
  refCallback: (node: HTMLLIElement | null) => void;
  card: AttentionCard;
  projectName: string;
  briefTitle: string | null;
  nowMs: number;
  batched: boolean;
  keyboardActive: boolean;
  pendingOptionId: string | null;
  deciding: boolean;
  onDecide: (option: AttentionOption, note?: string) => void;
  onDelete: () => void;
  onInspectCard?: (
    projectId: string,
    briefId: string | null,
    targetStage: InspectTargetStage,
  ) => void;
}): ReactElement {
  const { t } = useTranslation();
  const [piReplyDraft, setPiReplyDraft] = useState("");
  const [grillReplyDraft, setGrillReplyDraft] = useState("");
  const recommended = recommendedOption(card);
  const briefId = card.brief_id?.trim() ? card.brief_id : null;
  const hasBrief = briefId !== null;
  const hasTicket = card.ticket_id != null && card.ticket_id.trim() !== "";
  const isUnmanaged = card.kind.startsWith("unmanaged_") || card.kind === "worker_offline";
  const inspectable = (onInspectCard !== undefined && (hasBrief || hasTicket)) || isUnmanaged;
  const targetStage = targetStageForCard(card);
  const { borderClass, stageTone } = cardAccentStyle(card);
  const downstreamCount = card.priority.downstream_blocked_count;
  const chipLabel = briefTitle !== null ? `${projectName} / ${briefTitle}` : projectName;

  return (
    <li
      ref={refCallback}
      className={`@container rounded-md border bg-panel p-4 shadow-[var(--shadow-card)] space-y-3 transition-colors hover:border-border-strong ${borderClass} ${
        keyboardActive
          ? "border-accent ring-2 ring-accent/50"
          : "border-border-subtle"
      }`}
      data-testid={`card-${card.card_id}`}
      data-priority-score={card.priority_score}
      data-keyboard-active={keyboardActive ? "true" : "false"}
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <h3 className="text-base font-semibold text-ink m-0 leading-snug">{card.title}</h3>
        <div className="flex items-center gap-1.5">
          {inspectable && (
            <>
              <Button
                variant="secondary"
                size="sm"
                data-testid={`inspect-card-${card.card_id}`}
                title={
                  targetStage === "specify"
                    ? t("inbox.inspectSpecTitle")
                    : t("inbox.inspectDagTitle")
                }
                onClick={() => {
                  if (hasBrief || hasTicket) {
                    onInspectCard?.(card.project_id, briefId, targetStage);
                  } else if (isUnmanaged) {
                    navigate(
                      card.session_id && card.kind !== "worker_offline"
                        ? { kind: "fleet", sessionId: card.session_id }
                        : { kind: "fleet" },
                    );
                  }
                }}
              >
                <span>{t("inbox.inspect")}</span>
                <ArrowUpRight className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
              </Button>
              <kbd
                aria-hidden="true"
                className="hidden md:inline-flex [@media(pointer:coarse)]:hidden rounded border border-border-subtle bg-elevated px-1.5 py-0.5 font-mono-tabular text-2xs text-ink-muted"
              >
                ↵
              </kbd>
            </>
          )}
          <Button
            variant="ghost"
            size="sm"
            data-testid={`delete-card-${card.card_id}`}
            aria-label={`${t("inbox.delete")} ${card.title}`}
            title={t("inbox.delete")}
            disabled={deciding}
            onClick={onDelete}
          >
            <Trash2 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("inbox.delete")}</span>
          </Button>
        </div>
      </div>

      <div className="min-w-0">
        {hasBrief ? (
          <button
            type="button"
            data-testid={`card-brief-chip-${card.card_id}`}
            title={chipLabel}
            aria-label={`${t("inbox.filterByBrief")}: ${chipLabel}`}
            onClick={() => navigate({ kind: "inbox", filterBriefId: briefId })}
            className="inline-flex max-w-full items-center gap-1 rounded-full border border-border-subtle bg-subtle px-2.5 py-0.5 text-xs font-medium text-ink-secondary transition-colors hover:border-accent-border hover:bg-accent-soft hover:text-accent focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent cursor-pointer"
          >
            <span className="truncate">{chipLabel}</span>
          </button>
        ) : (
          <span
            data-testid={`card-brief-chip-${card.card_id}`}
            title={chipLabel}
            className="inline-flex max-w-full items-center gap-1 rounded-full border border-border-subtle bg-subtle px-2.5 py-0.5 text-xs font-medium text-ink-secondary"
          >
            <span className="truncate">{chipLabel}</span>
          </span>
        )}
      </div>

      <div className="flex flex-wrap items-center gap-1.5">
        <Badge tone={stageTone}>{t(`inbox.stageTags.${card.kind}`)}</Badge>
        {isUnmanaged && card.agent_kind && (
          <Badge tone="accent" data-testid={`card-runtime-${card.card_id}`}>
            {agentRuntimeLabel(card.agent_kind, t)}
          </Badge>
        )}
        {isUnmanaged && card.session_cwd && (
          <Badge tone="neutral" mono data-testid={`card-cwd-${card.card_id}`}>
            {card.session_cwd}
          </Badge>
        )}
        {isUnmanaged && card.session_label && (
          <Badge tone="neutral" data-testid={`card-label-${card.card_id}`}>
            {card.session_label}
          </Badge>
        )}
        <Badge tone={card.tier === "tier_2" ? "warning" : "neutral"}>
          {card.tier === "tier_1" ? t("inbox.tier1") : t("inbox.tier2")}
        </Badge>
        <Badge tone={downstreamCount > 0 ? "accent" : "neutral"} mono>
          {t("inbox.unlocks", { count: downstreamCount })}
        </Badge>
        <Badge tone="neutral" mono>
          {t("inbox.priorityLabel")} {Math.round(card.priority_score)}
        </Badge>
        <Badge tone="neutral" mono>
          {formatWaitAge(card.created_at_ms, nowMs)}
        </Badge>
        {batched && <Badge tone="info">{t("inbox.quickBatchBadge")}</Badge>}
      </div>

      <ExpandableText
        text={card.question}
        className="text-sm text-ink-secondary leading-relaxed m-0 whitespace-pre-wrap break-words"
        testId={`card-question-${card.card_id}`}
      >
        {renderQuestionWithCode(card.question)}
      </ExpandableText>

      {card.kind === "stage2_grill" || card.kind === "stage2_spec_gate" ? (
        <div
          className="space-y-2 rounded-sm border border-border-subtle bg-subtle/70 p-2.5"
          data-testid={`stage2-inbox-guard-${card.card_id}`}
        >
          {card.kind === "stage2_grill" &&
          card.options.some((o) => o.option_id === CARD_OPTION_REPLY_GRILL) ? (
            <>
              <textarea
                rows={2}
                value={grillReplyDraft}
                disabled={deciding}
                onChange={(event) => setGrillReplyDraft(event.target.value)}
                onKeyDown={(event) => {
                  if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
                    event.preventDefault();
                    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                    const trimmed = grillReplyDraft.trim();
                    const replyOption = card.options.find(
                      (o) => o.option_id === CARD_OPTION_REPLY_GRILL,
                    );
                    if (trimmed && replyOption && !deciding) {
                      onDecide(replyOption, trimmed);
                    }
                  }
                }}
                placeholder={t("inbox.stage2GrillReplyPlaceholder")}
                aria-label={t("inbox.stage2GrillReplyPlaceholder")}
                data-testid={`stage2-grill-reply-input-${card.card_id}`}
                className="w-full rounded-sm border border-border-subtle bg-panel px-2.5 py-1.5 text-sm text-ink placeholder:text-ink-muted focus:border-accent focus:outline-none"
              />
              <div className="flex flex-wrap items-center gap-2">
                {(() => {
                  const replyOption = card.options.find(
                    (o) => o.option_id === CARD_OPTION_REPLY_GRILL,
                  );
                  const replyPending = pendingOptionId === CARD_OPTION_REPLY_GRILL;
                  return (
                    <>
                      {replyOption && (
                        <Button
                          variant="primary"
                          size="sm"
                          disabled={deciding || grillReplyDraft.trim() === ""}
                          aria-busy={replyPending}
                          data-testid={`stage2-grill-reply-send-${card.card_id}`}
                          onClick={() => {
                            const trimmed = grillReplyDraft.trim();
                            if (trimmed) {
                              onDecide(replyOption, trimmed);
                            }
                          }}
                        >
                          {replyPending
                            ? t("inbox.stage2GrillSending")
                            : t("inbox.stage2GrillSendReply")}
                        </Button>
                      )}
                      {onInspectCard && (
                        <Button
                          variant="secondary"
                          size="sm"
                          data-testid={`stage2-go-specify-${card.card_id}`}
                          onClick={() => onInspectCard(card.project_id, briefId, targetStage)}
                        >
                          {t("inbox.stage2GoToSpecify")}
                        </Button>
                      )}
                    </>
                  );
                })()}
              </div>
            </>
          ) : (
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="text-xs text-ink-secondary">{t("inbox.stage2InspectPrompt")}</span>
              {onInspectCard && (
                <Button
                  variant="primary"
                  size="sm"
                  data-testid={`stage2-go-specify-${card.card_id}`}
                  onClick={() => onInspectCard(card.project_id, briefId, targetStage)}
                >
                  {t("inbox.stage2GoToSpecify")}
                </Button>
              )}
            </div>
          )}
        </div>
      ) : card.kind === "unmanaged_interactive_idle" &&
      card.options.some((o) => o.option_id === CARD_OPTION_REPLY_UNMANAGED_PI) ? (
        <div
          className="space-y-2 rounded-sm border border-border-subtle bg-subtle/70 p-2.5"
          data-testid={`unmanaged-pi-reply-composer-${card.card_id}`}
        >
          <textarea
            rows={2}
            value={piReplyDraft}
            disabled={deciding}
            onChange={(event) => setPiReplyDraft(event.target.value)}
            onKeyDown={(event) => {
              if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
                event.preventDefault();
                const trimmed = piReplyDraft.trim();
                const replyOption = card.options.find(
                  (o) => o.option_id === CARD_OPTION_REPLY_UNMANAGED_PI,
                );
                if (trimmed && replyOption && !deciding) {
                  onDecide(replyOption, trimmed);
                }
              }
            }}
            placeholder={t("inbox.unmanagedPiReplyPlaceholder")}
            aria-label={t("inbox.unmanagedPiReplyPlaceholder")}
            data-testid={`unmanaged-pi-reply-input-${card.card_id}`}
            className="w-full rounded-sm border border-border-subtle bg-panel px-2.5 py-1.5 text-sm text-ink placeholder:text-ink-muted focus:border-accent focus:outline-none"
          />
          <div className="flex flex-wrap items-center gap-2">
            {(() => {
              const replyOption = card.options.find(
                (o) => o.option_id === CARD_OPTION_REPLY_UNMANAGED_PI,
              );
              const dismissOption = card.options.find(
                (o) => o.option_id !== CARD_OPTION_REPLY_UNMANAGED_PI,
              );
              const replyPending = pendingOptionId === CARD_OPTION_REPLY_UNMANAGED_PI;
              const dismissPending =
                dismissOption !== undefined && pendingOptionId === dismissOption.option_id;
              return (
                <>
                  {replyOption && (
                    <Button
                      variant="primary"
                      size="sm"
                      disabled={deciding || piReplyDraft.trim() === ""}
                      aria-busy={replyPending}
                      data-testid={`unmanaged-pi-reply-send-${card.card_id}`}
                      onClick={() => {
                        const trimmed = piReplyDraft.trim();
                        if (trimmed) {
                          onDecide(replyOption, trimmed);
                        }
                      }}
                    >
                      {replyPending
                        ? t("inbox.unmanagedPiSending")
                        : t("inbox.unmanagedPiSendReply")}
                    </Button>
                  )}
                  {dismissOption && (
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={deciding}
                      aria-busy={dismissPending}
                      data-testid={`unmanaged-pi-dismiss-${card.card_id}`}
                      onClick={() => onDecide(dismissOption)}
                    >
                      {dismissPending
                        ? t("inbox.decidingOption", { label: dismissOption.label })
                        : dismissOption.label}
                    </Button>
                  )}
                </>
              );
            })()}
          </div>
        </div>
      ) : (
        <ul className="grid grid-cols-1 gap-2 @md:flex @md:flex-wrap m-0 p-0 list-none">
          {card.options.map((option, optionIndex) => {
            const highlighted = recommended !== null && option.option_id === recommended.option_id;
            const pending = pendingOptionId === option.option_id;
            return (
              <li
                key={option.option_id}
                data-option-id={option.option_id}
                data-recommended={highlighted ? "true" : "false"}
                className={`flex flex-col gap-1.5 rounded-sm border p-2.5 @md:min-w-[210px] @md:flex-1 ${
                  highlighted
                    ? "border-accent-border bg-accent-soft"
                    : "border-border-subtle bg-subtle/70"
                }`}
              >
                <div className="flex flex-wrap items-center gap-2">
                  {optionIndex < 9 && (
                    <kbd
                      aria-hidden="true"
                      className="hidden md:inline-flex [@media(pointer:coarse)]:hidden rounded border border-border-subtle bg-panel px-1.5 py-0.5 font-mono-tabular text-2xs text-ink-muted"
                    >
                      {optionIndex + 1}
                    </kbd>
                  )}
                  <Button
                    variant={highlighted ? "primary" : "secondary"}
                    size="sm"
                    className="w-full @md:w-auto min-h-[40px] @md:min-h-[32px]"
                    disabled={deciding}
                    aria-busy={pending}
                    onClick={() => onDecide(option)}
                  >
                    {pending
                      ? t("inbox.decidingOption", { label: option.label })
                      : option.label}
                  </Button>
                  {highlighted && (
                    <Badge tone="accent">
                      <Sparkles className="size-3" strokeWidth={1.75} aria-hidden="true" />
                      <span>{t("inbox.recommended")}</span>
                    </Badge>
                  )}
                </div>
                {option.description.trim() !== "" && (
                  <ExpandableText
                    text={option.description}
                    className="text-xs text-ink-secondary m-0 whitespace-pre-line"
                    testId={`card-option-desc-${card.card_id}-${option.option_id}`}
                  />
                )}
              </li>
            );
          })}
        </ul>
      )}
    </li>
  );
}
