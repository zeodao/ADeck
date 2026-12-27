import { describe, expect, test } from "vitest";

import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_ACK_UNEXPECTED_STOP,
  CARD_OPTION_ACK_WORKER_OFFLINE,
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_CANCEL_BRIEF,
  CARD_OPTION_DISMISS_NOTICE,
  CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_REPLY_UNMANAGED_PI,
  CARD_OPTION_RETRY_STAGE2_SESSION,
  CARD_OPTION_RETRY_WORKTREE_CLEANUP,
  CARD_OPTION_SNOOZE_LONG_TOOL,
  CARD_OPTION_STAGE3_COLD_RESUME,
  CARD_OPTION_STAGE4_REJECT_AND_REWORK,
} from "../src/api/hub_rest";
import {
  ACTION_DECK_ORDER,
  applySkipToBack,
  bucketOpenCards,
  canSwipeCard,
  deckForCard,
  extractQuickBatchGroups,
  isPureDismissableNotice,
  requiresDestructiveConfirmation,
  resolvePrimaryCardIntent,
  supportsCustomDecision,
} from "../src/lib/deck_buckets";
import { attentionCard as makeCard } from "./support/fixtures";

describe("deck_buckets", () => {
  test("ACTION_DECK_ORDER is strictly ['spec', 'reply', 'accept', 'notice']", () => {
    expect(ACTION_DECK_ORDER).toEqual(["spec", "reply", "accept", "notice"]);
  });

  test("classifies all 13 AttentionKinds deterministically ignoring card.tier", () => {
    const stage2GrillT2 = makeCard({
      card_id: "c-grill-t2",
      tier: "tier_2",
      kind: "stage2_grill",
      options: [{ option_id: CARD_OPTION_REPLY_GRILL, label: "Reply", description: "" }],
    });
    const stage2SpecGateT2 = makeCard({
      card_id: "c-spec-gate-t2",
      tier: "tier_2",
      kind: "stage2_spec_gate",
      options: [{ option_id: CARD_OPTION_APPROVE_AND_FREEZE, label: "Freeze", description: "" }],
    });
    const stage2Recovery = makeCard({
      card_id: "c-rec-s2",
      tier: "tier_2",
      kind: "degraded_recovery",
      options: [{ option_id: CARD_OPTION_RETRY_STAGE2_SESSION, label: "Retry", description: "" }],
    });
    const stage3Question = makeCard({
      card_id: "c-s3-q",
      tier: "tier_1",
      kind: "stage3_blocked_question",
      options: [
        { option_id: "opt-a", label: "Option A", description: "" },
        { option_id: "opt-b", label: "Option B", description: "" },
      ],
    });
    const unmanagedQuestion = makeCard({
      card_id: "c-unm-q",
      tier: "tier_2",
      kind: "unmanaged_human_question",
      options: [
        { option_id: "yes", label: "Yes", description: "" },
        { option_id: "no", label: "No", description: "" },
      ],
    });
    const stage3Recovery = makeCard({
      card_id: "c-rec-s3",
      tier: "tier_2",
      kind: "degraded_recovery",
      options: [{ option_id: CARD_OPTION_STAGE3_COLD_RESUME, label: "Resume", description: "" }],
    });
    const preflight = makeCard({
      card_id: "c-preflight",
      tier: "tier_1",
      kind: "pre_flight_dirty_tree",
    });
    const piIdle = makeCard({
      card_id: "c-pi-idle",
      tier: "tier_1",
      kind: "unmanaged_interactive_idle",
      agent_kind: "pi",
      options: [
        { option_id: CARD_OPTION_REPLY_UNMANAGED_PI, label: "Reply", description: "" },
        { option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" },
      ],
    });
    const stage4SignOffT2 = makeCard({
      card_id: "c-signoff-t2",
      tier: "tier_2",
      kind: "stage4_sign_off",
      options: [
        { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "" },
        { option_id: CARD_OPTION_ACCEPT_AND_TAG, label: "Tag", description: "" },
        { option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK, label: "Rework", description: "" },
      ],
    });
    const notice = makeCard({
      card_id: "c-notice",
      tier: "tier_1",
      kind: "unmanaged_notification",
      options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
    });
    const readOnlyIdle = makeCard({
      card_id: "c-ro-idle",
      tier: "tier_1",
      kind: "unmanaged_interactive_idle",
      agent_kind: "opencode",
      options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
    });
    const longTool = makeCard({
      card_id: "c-long-tool",
      tier: "tier_1",
      kind: "unmanaged_long_tool",
      options: [{ option_id: CARD_OPTION_SNOOZE_LONG_TOOL, label: "Snooze", description: "" }],
    });
    const workerOffline = makeCard({
      card_id: "c-worker-offline",
      tier: "tier_1",
      kind: "worker_offline",
      options: [{ option_id: CARD_OPTION_ACK_WORKER_OFFLINE, label: "Ack", description: "" }],
    });
    const unexpectedStop = makeCard({
      card_id: "c-crash",
      tier: "tier_1",
      kind: "unmanaged_unexpected_stop",
      options: [{ option_id: CARD_OPTION_ACK_UNEXPECTED_STOP, label: "Ack", description: "" }],
    });
    const cleanup = makeCard({
      card_id: "c-cleanup",
      tier: "tier_1",
      kind: "worktree_cleanup_failed",
      options: [
        { option_id: CARD_OPTION_RETRY_WORKTREE_CLEANUP, label: "Retry", description: "" },
        { option_id: CARD_OPTION_DISMISS_WORKTREE_CLEANUP, label: "Dismiss", description: "" },
      ],
    });

    expect(deckForCard(stage2GrillT2)).toBe("spec");
    expect(deckForCard(stage2SpecGateT2)).toBe("spec");
    expect(deckForCard(stage2Recovery)).toBe("spec");

    expect(deckForCard(stage3Question)).toBe("reply");
    expect(deckForCard(unmanagedQuestion)).toBe("reply");
    expect(deckForCard(stage3Recovery)).toBe("reply");
    expect(deckForCard(preflight)).toBe("reply");
    expect(deckForCard(piIdle)).toBe("reply");

    expect(deckForCard(stage4SignOffT2)).toBe("accept");

    expect(deckForCard(notice)).toBe("notice");
    expect(deckForCard(readOnlyIdle)).toBe("notice");
    expect(deckForCard(longTool)).toBe("notice");
    expect(deckForCard(workerOffline)).toBe("notice");
    expect(deckForCard(unexpectedStop)).toBe("notice");
    expect(deckForCard(cleanup)).toBe("notice");

    const buckets = bucketOpenCards([
      stage2GrillT2,
      stage2SpecGateT2,
      stage2Recovery,
      stage3Question,
      unmanagedQuestion,
      stage3Recovery,
      preflight,
      piIdle,
      stage4SignOffT2,
      notice,
      readOnlyIdle,
      longTool,
      workerOffline,
      unexpectedStop,
      cleanup,
    ]);
    expect(buckets.spec.map((c) => c.card_id)).toEqual([
      "c-grill-t2",
      "c-spec-gate-t2",
      "c-rec-s2",
    ]);
    expect(buckets.reply.map((c) => c.card_id)).toEqual([
      "c-s3-q",
      "c-unm-q",
      "c-rec-s3",
      "c-preflight",
      "c-pi-idle",
    ]);
    expect(buckets.accept.map((c) => c.card_id)).toEqual(["c-signoff-t2"]);
    expect(buckets.notice.map((c) => c.card_id)).toEqual([
      "c-notice",
      "c-ro-idle",
      "c-long-tool",
      "c-worker-offline",
      "c-crash",
      "c-cleanup",
    ]);
  });

  test("isPureDismissableNotice matches only notify_human and read-only idle", () => {
    expect(
      isPureDismissableNotice(
        makeCard({
          kind: "unmanaged_notification",
          options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
        }),
      ),
    ).toBe(true);
    expect(
      isPureDismissableNotice(
        makeCard({
          kind: "unmanaged_notification",
          options: [],
        }),
      ),
    ).toBe(false);
    expect(
      isPureDismissableNotice(
        makeCard({
          kind: "unmanaged_interactive_idle",
          agent_kind: "antigravity",
          options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
        }),
      ),
    ).toBe(true);

    // Replyable `pi` idle card MUST NOT be bulk-dismissed.
    expect(
      isPureDismissableNotice(
        makeCard({
          kind: "unmanaged_interactive_idle",
          agent_kind: "pi",
          options: [
            { option_id: CARD_OPTION_REPLY_UNMANAGED_PI, label: "Reply", description: "" },
            { option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" },
          ],
        }),
      ),
    ).toBe(false);

    // All 4 operational alerts MUST return false.
    expect(isPureDismissableNotice(makeCard({ kind: "unmanaged_long_tool" }))).toBe(false);
    expect(isPureDismissableNotice(makeCard({ kind: "worker_offline" }))).toBe(false);
    expect(isPureDismissableNotice(makeCard({ kind: "unmanaged_unexpected_stop" }))).toBe(false);
    expect(isPureDismissableNotice(makeCard({ kind: "worktree_cleanup_failed" }))).toBe(false);
  });

  test("supportsCustomDecision and requiresDestructiveConfirmation match ADR-0025", () => {
    expect(supportsCustomDecision(makeCard({ kind: "stage3_blocked_question" }))).toBe(true);
    expect(supportsCustomDecision(makeCard({ kind: "unmanaged_human_question" }))).toBe(true);
    expect(supportsCustomDecision(makeCard({ kind: "stage4_sign_off" }))).toBe(false);
    expect(supportsCustomDecision(makeCard({ kind: "stage2_spec_gate" }))).toBe(false);

    expect(requiresDestructiveConfirmation(CARD_OPTION_ACCEPT_AND_MERGE)).toBe(true);
    expect(requiresDestructiveConfirmation(CARD_OPTION_ACCEPT_AND_TAG)).toBe(true);
    expect(requiresDestructiveConfirmation(CARD_OPTION_CANCEL_BRIEF)).toBe(true);

    expect(requiresDestructiveConfirmation(CARD_OPTION_APPROVE_AND_FREEZE)).toBe(false);
    expect(requiresDestructiveConfirmation(CARD_OPTION_STAGE4_REJECT_AND_REWORK)).toBe(false);
    expect(requiresDestructiveConfirmation(CARD_OPTION_STAGE3_COLD_RESUME)).toBe(false);
    expect(requiresDestructiveConfirmation(CARD_OPTION_DISMISS_NOTICE)).toBe(false);
  });

  test("resolvePrimaryCardIntent provides single source of truth across card button, swipe, and Enter", () => {
    const grill = makeCard({ kind: "stage2_grill" });
    expect(resolvePrimaryCardIntent(grill, "")).toEqual({
      kind: "inspect",
      verbKey: "inbox.decks.verbs.enterSpec",
    });

    const piCard = makeCard({
      kind: "unmanaged_interactive_idle",
      options: [
        { option_id: CARD_OPTION_REPLY_UNMANAGED_PI, label: "Reply", description: "" },
        { option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" },
      ],
    });
    expect(resolvePrimaryCardIntent(piCard, "  ")).toEqual({
      kind: "open_drawer",
      verbKey: "inbox.decks.verbs.reviewDetails",
    });
    expect(resolvePrimaryCardIntent(piCard, "  go ahead  ")).toMatchObject({
      kind: "send_reply",
      text: "go ahead",
      verbKey: "inbox.decks.verbs.sendReply",
    });

    const noticeCard = makeCard({
      kind: "unmanaged_notification",
      options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
    });
    expect(resolvePrimaryCardIntent(noticeCard, "")).toMatchObject({
      kind: "trigger_option",
      verbKey: "inbox.decks.verbs.markRead",
    });

    const longToolCard = makeCard({
      kind: "unmanaged_long_tool",
      options: [{ option_id: CARD_OPTION_SNOOZE_LONG_TOOL, label: "Snooze", description: "" }],
    });
    expect(resolvePrimaryCardIntent(longToolCard, "")).toMatchObject({
      kind: "trigger_option",
      verbKey: "inbox.decks.verbs.snooze",
    });

    const questionCard = makeCard({
      kind: "stage3_blocked_question",
      options: [
        { option_id: "a", label: "A", description: "" },
        { option_id: "b", label: "B", description: "" },
      ],
    });
    expect(resolvePrimaryCardIntent(questionCard, "")).toEqual({
      kind: "open_drawer",
      verbKey: "inbox.decks.verbs.viewOptions",
    });

    const signOff = makeCard({
      kind: "stage4_sign_off",
      options: [
        { option_id: CARD_OPTION_ACCEPT_AND_MERGE, label: "Merge", description: "" },
        { option_id: CARD_OPTION_STAGE4_REJECT_AND_REWORK, label: "Rework", description: "" },
      ],
    });
    expect(resolvePrimaryCardIntent(signOff, "")).toEqual({
      kind: "open_drawer",
      verbKey: "inbox.decks.verbs.reviewDetails",
    });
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
    expect(applySkipToBack([c1, c2, c3], ["c1", "c2", "c1"]).map((c) => c.card_id)).toEqual([
      "c3",
      "c2",
      "c1",
    ]);
  });

  test("canSwipeCard enables left and right swipe on ALL cards including stage2_grill", () => {
    const grill = makeCard({ card_id: "c-grill", tier: "tier_2", kind: "stage2_grill" });
    expect(canSwipeCard(grill, "spec")).toEqual({ swipeLeft: true, swipeRight: true });

    const signOff = makeCard({ card_id: "c-s4", tier: "tier_2", kind: "stage4_sign_off" });
    expect(canSwipeCard(signOff, "accept")).toEqual({ swipeLeft: true, swipeRight: true });
  });

  test("extractQuickBatchGroups only returns pure dismissable notice groups (>= 2)", () => {
    const n1 = makeCard({
      card_id: "n1",
      kind: "unmanaged_notification",
      batch_group_id: "bg-notice",
      options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
    });
    const n2 = makeCard({
      card_id: "n2",
      kind: "unmanaged_notification",
      batch_group_id: "bg-notice",
      options: [{ option_id: CARD_OPTION_DISMISS_NOTICE, label: "Dismiss", description: "" }],
    });
    const q1 = makeCard({
      card_id: "q1",
      kind: "stage3_blocked_question",
      batch_group_id: "bg-q",
    });
    const q2 = makeCard({
      card_id: "q2",
      kind: "stage3_blocked_question",
      batch_group_id: "bg-q",
    });
    const alert1 = makeCard({
      card_id: "a1",
      kind: "unmanaged_long_tool",
      batch_group_id: "bg-a",
    });
    const alert2 = makeCard({
      card_id: "a2",
      kind: "unmanaged_long_tool",
      batch_group_id: "bg-a",
    });

    const groups = extractQuickBatchGroups([n1, n2, q1, q2, alert1, alert2]);
    expect(groups).toHaveLength(1);
    expect(groups[0]?.batchGroupId).toBe("bg-notice");
    expect(groups[0]?.cards.map((c) => c.card_id)).toEqual(["n1", "n2"]);
  });
});
