/**
 * Deterministic Action Deck bucketing, local Skip-to-Back queue rotation,
 * swipe eligibility guards, and homogeneous QuickBatch extraction.
 *
 * Pure module — does not mutate Hub order or trigger network requests.
 *
 * @see docs/specs/panel-web-action-decks.md §2
 */
import type { AttentionCard } from "../api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_REPLY_UNMANAGED_PI,
} from "../api/hub_rest";

export type ActionDeckId = "grant" | "spec" | "reply" | "batch";

export const ACTION_DECK_ORDER: readonly ActionDeckId[] = ["grant", "spec", "reply", "batch"];

export interface QuickBatchGroup {
  batchGroupId: string;
  cards: AttentionCard[];
}

export interface SwipeEligibility {
  swipeLeft: boolean;
  swipeRight: boolean;
}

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

/** Classify a single open `AttentionCard` into one of the four Action Decks by strict priority. */
export function deckForCard(card: AttentionCard): ActionDeckId {
  // Priority 1: All tier_2 cards strictly go to Strong Grant (`grant`).
  if (card.tier === "tier_2") return "grant";

  // Priority 2: Stage 2 scoping & spec freeze (`spec`).
  if (
    card.kind === "stage2_grill" ||
    card.kind === "stage2_spec_gate" ||
    hasOption(card, CARD_OPTION_REPLY_GRILL) ||
    hasOption(card, CARD_OPTION_APPROVE_AND_FREEZE)
  ) {
    return "spec";
  }

  // Priority 3: Unmanaged interactive idle remote wake-up (`reply`).
  if (
    card.kind === "unmanaged_interactive_idle" ||
    hasOption(card, CARD_OPTION_REPLY_UNMANAGED_PI)
  ) {
    return "reply";
  }

  // Priority 4: Everything else (tier_1, including stage4_sign_off and worktree_cleanup_failed).
  return "batch";
}

/** Deterministically bucket open cards while preserving Hub `priority_score` descending order. */
export function bucketOpenCards(
  cards: readonly AttentionCard[],
): Record<ActionDeckId, AttentionCard[]> {
  const buckets: Record<ActionDeckId, AttentionCard[]> = {
    grant: [],
    spec: [],
    reply: [],
    batch: [],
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

/** Determine whether a card allows left/right swipe gestures in its deck. */
export function canSwipeCard(card: AttentionCard, deck: ActionDeckId): SwipeEligibility {
  // Stage 2 Grill requires full review inside BriefWorkspace — never allow swipe dismiss/approve.
  if (card.kind === "stage2_grill") {
    return { swipeLeft: false, swipeRight: false };
  }
  if (deck === "grant" || card.tier === "tier_2") {
    // swipeLeft rotates locally without confirmation; swipeRight triggers Step 1 dialog only.
    return { swipeLeft: true, swipeRight: true };
  }
  if (deck === "reply") {
    // Header-only drag & non-empty reply guard are enforced by the card gesture handler.
    return { swipeLeft: true, swipeRight: true };
  }
  return { swipeLeft: true, swipeRight: true };
}

/**
 * Extract homogeneous `tier_1` QuickBatch subgroups from the `batch` deck.
 *
 * Strictly excludes:
 * - any `tier_2` card
 * - any `stage4_sign_off` / `accept_and_merge` / `accept_and_tag` card
 * - any `stage2_grill` or `stage2_spec_gate` card
 * - cards without a non-empty `batch_group_id`
 * - singleton groups (`cards.length < 2`)
 */
export function extractQuickBatchGroups(batchCards: readonly AttentionCard[]): QuickBatchGroup[] {
  const byGroup = new Map<string, AttentionCard[]>();
  for (const card of batchCards) {
    if (card.tier !== "tier_1") continue;
    if (isStage4SignOffCard(card)) continue;
    if (
      card.kind === "stage2_grill" ||
      card.kind === "stage2_spec_gate" ||
      card.kind === "worktree_cleanup_failed"
    ) {
      continue;
    }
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
  for (const [batchGroupId, cards] of byGroup.entries()) {
    if (cards.length < 2) continue;
    groups.push({ batchGroupId, cards });
  }
  return groups;
}
