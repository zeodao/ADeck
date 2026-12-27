/**
 * Deterministic Action Deck bucketing, local Skip-to-Back queue rotation,
 * swipe eligibility guards, single-source-of-truth primary intent resolution,
 * and pure-notice / destructive-action predicates.
 *
 * Pure module — does not mutate Hub order or trigger network requests.
 * Completely decoupled from legacy `card.tier`.
 *
 * @see docs/specs/panel-web-action-decks.md
 */
import type { AttentionCard, AttentionOption } from "../api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_CANCEL_BRIEF,
  CARD_OPTION_DISMISS_NOTICE,
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_REPLY_UNMANAGED_PI,
  CARD_OPTION_SNOOZE_LONG_TOOL,
  CARD_OPTION_STAGE3_COLD_RESUME,
} from "../api/hub_rest";

export type ActionDeckId = "spec" | "reply" | "accept" | "notice";

export const ACTION_DECK_ORDER: readonly ActionDeckId[] = ["spec", "reply", "accept", "notice"];

export interface QuickBatchGroup {
  batchGroupId: string;
  cards: AttentionCard[];
}

export interface SwipeEligibility {
  swipeLeft: boolean;
  swipeRight: boolean;
}

export type PrimaryCardIntent =
  | { kind: "inspect"; verbKey: "inbox.decks.verbs.enterSpec" }
  | {
      kind: "send_reply";
      option: AttentionOption;
      text: string;
      verbKey: "inbox.decks.verbs.sendReply";
    }
  | {
      kind: "trigger_option";
      option: AttentionOption;
      verbKey: "inbox.decks.verbs.snooze" | "inbox.decks.verbs.markRead";
    }
  | {
      kind: "open_drawer";
      verbKey: "inbox.decks.verbs.viewOptions" | "inbox.decks.verbs.reviewDetails";
    };

function hasOption(card: AttentionCard, optionId: string): boolean {
  return card.options.some((option) => option.option_id === optionId);
}

/** Determine whether a card represents Stage 4 sign-off/merge/tag (never batchable). */
export function isStage4SignOffCard(card: AttentionCard): boolean {
  return (
    card.kind === "stage4_sign_off" ||
    hasOption(card, CARD_OPTION_ACCEPT_AND_MERGE) ||
    hasOption(card, CARD_OPTION_ACCEPT_AND_TAG)
  );
}

/** Whether a card supports remote text reply via local `pi`. */
export function isPiReplyCard(card: AttentionCard): boolean {
  return hasOption(card, CARD_OPTION_REPLY_UNMANAGED_PI);
}

/**
 * Pure dismissable notice predicate for bulk "Clear notices".
 *
 * Strictly matches ONLY:
 * - `unmanaged_notification` (`notify_human`)
 * - read-only `unmanaged_interactive_idle` (without `CARD_OPTION_REPLY_UNMANAGED_PI`)
 *
 * All operational alerts (`unmanaged_long_tool`, `worker_offline`,
 * `unmanaged_unexpected_stop`, `worktree_cleanup_failed`) MUST return `false`.
 */
export function isPureDismissableNotice(card: AttentionCard): boolean {
  if (!hasOption(card, CARD_OPTION_DISMISS_NOTICE)) return false;
  if (card.kind === "unmanaged_notification") return true;
  if (card.kind === "unmanaged_interactive_idle" && !isPiReplyCard(card)) return true;
  return false;
}

/** Whether a card supports the mutually exclusive `custom_decision` free-text answer in the drawer. */
export function supportsCustomDecision(card: AttentionCard): boolean {
  return (
    card.kind === "stage3_blocked_question" || card.kind === "unmanaged_human_question"
  );
}

/**
 * Whether executing `optionId` is an irreversible action requiring native `<dialog>` confirmation.
 *
 * Strictly limited to Stage 4 merge, Stage 4 tag, and brief cancellation.
 */
export function requiresDestructiveConfirmation(optionId: string): boolean {
  return (
    optionId === CARD_OPTION_ACCEPT_AND_MERGE ||
    optionId === CARD_OPTION_ACCEPT_AND_TAG ||
    optionId === CARD_OPTION_CANCEL_BRIEF
  );
}

/** Classify a single open `AttentionCard` into one of the four Action Decks (ignores `card.tier`). */
export function deckForCard(card: AttentionCard): ActionDeckId {
  // 1. `accept`: Stage 4 sign-off / merge / tag / conflict resolution.
  if (isStage4SignOffCard(card)) {
    return "accept";
  }

  // 2. `spec`: Stage 2 grill, spec freeze gate, and Stage 2 degraded recovery.
  if (
    card.kind === "stage2_grill" ||
    card.kind === "stage2_spec_gate" ||
    hasOption(card, CARD_OPTION_REPLY_GRILL) ||
    hasOption(card, CARD_OPTION_APPROVE_AND_FREEZE) ||
    (card.kind === "degraded_recovery" && !hasOption(card, CARD_OPTION_STAGE3_COLD_RESUME))
  ) {
    return "spec";
  }

  // 3. `reply`: blocking questions, Stage 3 recovery / pre-flight, and replyable `pi` idle cards.
  if (
    card.kind === "stage3_blocked_question" ||
    card.kind === "unmanaged_human_question" ||
    (card.kind === "degraded_recovery" && hasOption(card, CARD_OPTION_STAGE3_COLD_RESUME)) ||
    card.kind === "pre_flight_dirty_tree" ||
    (card.kind === "unmanaged_interactive_idle" && isPiReplyCard(card))
  ) {
    return "reply";
  }

  // 4. `notice`: non-blocking notices and operational alerts.
  return "notice";
}

/**
 * Single source of truth for right-swipe, card-face primary CTA, and keyboard `Enter`.
 */
export function resolvePrimaryCardIntent(
  card: AttentionCard,
  replyDraft = "",
): PrimaryCardIntent {
  if (card.kind === "stage2_grill") {
    return { kind: "inspect", verbKey: "inbox.decks.verbs.enterSpec" };
  }

  if (isPiReplyCard(card)) {
    const replyOption = card.options.find(
      (option) => option.option_id === CARD_OPTION_REPLY_UNMANAGED_PI,
    );
    const trimmed = replyDraft.trim();
    if (replyOption !== undefined && trimmed !== "") {
      return {
        kind: "send_reply",
        option: replyOption,
        text: trimmed,
        verbKey: "inbox.decks.verbs.sendReply",
      };
    }
    return { kind: "open_drawer", verbKey: "inbox.decks.verbs.reviewDetails" };
  }

  if (deckForCard(card) === "notice" && card.options.length === 1) {
    const single = card.options[0]!;
    return {
      kind: "trigger_option",
      option: single,
      verbKey:
        single.option_id === CARD_OPTION_SNOOZE_LONG_TOOL
          ? "inbox.decks.verbs.snooze"
          : "inbox.decks.verbs.markRead",
    };
  }

  return {
    kind: "open_drawer",
    verbKey: supportsCustomDecision(card)
      ? "inbox.decks.verbs.viewOptions"
      : "inbox.decks.verbs.reviewDetails",
  };
}

/** Deterministically bucket open cards while preserving Hub `priority_score` descending order. */
export function bucketOpenCards(
  cards: readonly AttentionCard[],
): Record<ActionDeckId, AttentionCard[]> {
  const buckets: Record<ActionDeckId, AttentionCard[]> = {
    spec: [],
    reply: [],
    accept: [],
    notice: [],
  };
  for (const card of cards) {
    buckets[deckForCard(card)].push(card);
  }
  return buckets;
}

/**
 * Pure local "Skip to Back" queue rotation.
 *
 * Non-skipped cards stay in Hub priority order at the front; skipped cards are appended
 * to the end in the order they were skipped (deduplicated, keeping last occurrence).
 */
export function applySkipToBack(
  cards: readonly AttentionCard[],
  skippedIds: readonly string[],
): AttentionCard[] {
  if (skippedIds.length === 0 || cards.length <= 1) return [...cards];

  const byId = new Map(cards.map((card) => [card.card_id, card]));
  const lastOrder: string[] = [];
  const seen = new Set<string>();
  for (let i = skippedIds.length - 1; i >= 0; i -= 1) {
    const id = skippedIds[i];
    if (id === undefined || seen.has(id) || !byId.has(id)) continue;
    seen.add(id);
    lastOrder.unshift(id);
  }
  if (lastOrder.length === 0) return [...cards];

  const front: AttentionCard[] = [];
  for (const card of cards) {
    if (!seen.has(card.card_id)) {
      front.push(card);
    }
  }
  const back: AttentionCard[] = [];
  for (const id of lastOrder) {
    const card = byId.get(id);
    if (card !== undefined) back.push(card);
  }
  return [...front, ...back];
}

/** All cards across all four Action Decks support both left-swipe (skip) and right-swipe (primary intent). */
export function canSwipeCard(_card: AttentionCard, _deck: ActionDeckId): SwipeEligibility {
  return { swipeLeft: true, swipeRight: true };
}

/**
 * Extract homogeneous pure-notice QuickBatch subgroups (legacy compatibility).
 *
 * Strictly excludes:
 * - all Stage 2, Stage 4, and blocking question cards
 * - all operational alerts (`unmanaged_long_tool`, `worker_offline`, `unmanaged_unexpected_stop`, `worktree_cleanup_failed`)
 * - replyable `pi` idle cards
 * - cards without a non-empty `batch_group_id`
 * - singleton groups (`cards.length < 2`)
 */
export function extractQuickBatchGroups(cards: readonly AttentionCard[]): QuickBatchGroup[] {
  const byGroup = new Map<string, AttentionCard[]>();
  for (const card of cards) {
    if (!isPureDismissableNotice(card)) continue;
    const groupId = card.batch_group_id?.trim();
    if (!groupId) continue;

    let list = byGroup.get(groupId);
    if (list === undefined) {
      list = [];
      byGroup.set(groupId, list);
    }
    list.push(card);
  }

  const groups: QuickBatchGroup[] = [];
  for (const [batchGroupId, groupCards] of byGroup.entries()) {
    if (groupCards.length < 2) continue;
    groups.push({ batchGroupId, cards: groupCards });
  }
  return groups;
}
