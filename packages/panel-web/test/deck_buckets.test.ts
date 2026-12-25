import { describe, expect, test } from "vitest";

import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_REPLY_UNMANAGED_PI,
  CARD_OPTION_TIER2_APPROVE,
  CARD_OPTION_TIER2_DENY,
} from "../src/api/hub_rest";
import {
  applySkipToBack,
  bucketOpenCards,
  canSwipeCard,
  deckForCard,
  extractQuickBatchGroups,
} from "../src/lib/deck_buckets";
import { attentionCard as makeCard } from "./support/fixtures";

describe("deck_buckets", () => {
  test("classifies cards strictly by priority order using snake_case tier values", () => {
    const tier2Grill = makeCard({
      card_id: "c-t2-grill",
      tier: "tier_2",
      kind: "stage2_grill",
      options: [
        { option_id: CARD_OPTION_TIER2_APPROVE, label: "Approve", description: "" },
        { option_id: CARD_OPTION_TIER2_DENY, label: "Deny", description: "" },
      ],
    });
    const grillCard = makeCard({
      card_id: "c-grill",
      tier: "tier_1",
      kind: "stage2_grill",
      options: [{ option_id: CARD_OPTION_REPLY_GRILL, label: "Reply", description: "" }],
    });
    const specGateCard = makeCard({
      card_id: "c-spec-gate",
      tier: "tier_1",
      kind: "stage2_spec_gate",
      options: [{ option_id: CARD_OPTION_APPROVE_AND_FREEZE, label: "Freeze", description: "" }],
    });
    const replyCard = makeCard({
      card_id: "c-reply",
      tier: "tier_1",
      kind: "unmanaged_interactive_idle",
      options: [{ option_id: CARD_OPTION_REPLY_UNMANAGED_PI, label: "Reply", description: "" }],
    });
    const signOffCard = makeCard({
      card_id: "c-signoff",
      tier: "tier_1",
      kind: "stage4_sign_off",
      options: [
        { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "" },
        { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Tag", description: "" },
      ],
    });
    const batchCard = makeCard({
      card_id: "c-batch",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      batch_group_id: "grp-1",
    });

    expect(deckForCard(tier2Grill)).toBe("grant");
    expect(deckForCard(grillCard)).toBe("spec");
    expect(deckForCard(specGateCard)).toBe("spec");
    expect(deckForCard(replyCard)).toBe("reply");
    expect(deckForCard(signOffCard)).toBe("batch");
    expect(deckForCard(batchCard)).toBe("batch");

    const buckets = bucketOpenCards([
      tier2Grill,
      grillCard,
      specGateCard,
      replyCard,
      signOffCard,
      batchCard,
    ]);
    expect(buckets.grant.map((c) => c.card_id)).toEqual(["c-t2-grill"]);
    expect(buckets.spec.map((c) => c.card_id)).toEqual(["c-grill", "c-spec-gate"]);
    expect(buckets.reply.map((c) => c.card_id)).toEqual(["c-reply"]);
    expect(buckets.batch.map((c) => c.card_id)).toEqual(["c-signoff", "c-batch"]);
  });

  test("applySkipToBack rotates skipped cards locally without dropping or duplicating", () => {
    const c1 = makeCard({ card_id: "c1" });
    const c2 = makeCard({ card_id: "c2" });
    const c3 = makeCard({ card_id: "c3" });

    expect(applySkipToBack([c1, c2, c3], []).map((c) => c.card_id)).toEqual(["c1", "c2", "c3"]);
    expect(applySkipToBack([c1, c2, c3], ["c1"]).map((c) => c.card_id)).toEqual([
      "c2",
      "c3",
      "c1",
    ]);
    expect(applySkipToBack([c1, c2, c3], ["c1", "c2"]).map((c) => c.card_id)).toEqual([
      "c3",
      "c1",
      "c2",
    ]);
    // Skipping c1 again moves c1 after c2 cleanly.
    expect(applySkipToBack([c1, c2, c3], ["c1", "c2", "c1"]).map((c) => c.card_id)).toEqual([
      "c3",
      "c2",
      "c1",
    ]);
  });

  test("canSwipeCard disables both swipes on stage2_grill", () => {
    const grill = makeCard({ card_id: "c-grill", tier: "tier_1", kind: "stage2_grill" });
    expect(canSwipeCard(grill, "spec")).toEqual({ swipeLeft: false, swipeRight: false });

    const tier2 = makeCard({ card_id: "c-t2", tier: "tier_2", kind: "stage3_blocked_question" });
    expect(canSwipeCard(tier2, "grant")).toEqual({ swipeLeft: true, swipeRight: true });
  });

  test("extractQuickBatchGroups returns only homogeneous tier_1 groups (>= 2) and excludes stage4_sign_off", () => {
    const g1a = makeCard({
      card_id: "g1a",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      batch_group_id: "bg-1",
    });
    const g1b = makeCard({
      card_id: "g1b",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      batch_group_id: "bg-1",
    });
    const solo = makeCard({
      card_id: "solo",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      batch_group_id: "bg-solo",
    });
    const signOffA = makeCard({
      card_id: "s1",
      tier: "tier_1",
      kind: "stage4_sign_off",
      batch_group_id: "bg-s4",
    });
    const signOffB = makeCard({
      card_id: "s2",
      tier: "tier_1",
      kind: "stage4_sign_off",
      batch_group_id: "bg-s4",
    });
    const tier2InGroup = makeCard({
      card_id: "t2",
      tier: "tier_2",
      kind: "stage3_blocked_question",
      batch_group_id: "bg-1",
    });

    const cleanupCard = makeCard({
      card_id: "c-cleanup",
      tier: "tier_1",
      kind: "worktree_cleanup_failed",
    });
    const groups = extractQuickBatchGroups([
      g1a,
      g1b,
      solo,
      signOffA,
      signOffB,
      tier2InGroup,
      cleanupCard,
    ]);
    expect(deckForCard(cleanupCard)).toBe("batch");
    expect(groups).toHaveLength(1);
    expect(groups[0]?.batchGroupId).toBe("bg-1");
    expect(groups[0]?.cards.map((c) => c.card_id)).toEqual(["g1a", "g1b"]);
  });
});
