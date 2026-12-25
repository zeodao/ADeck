import { afterEach, beforeEach, describe, expect, test } from "vitest";

import { emptyPanelData } from "../src/api/events";
import type { PanelState } from "../src/api/sse_store";
import { i18n, setLocale } from "../src/i18n";
import {
  BROWSER_NOTIFICATIONS_STORAGE_KEY,
  collectCompletionNotifications,
  readNotificationsEnabled,
  writeNotificationsEnabled,
} from "../src/lib/browser_notifications";
import { attentionCard, briefSummary, ticketResponse } from "./support/fixtures";

function stateWith(overrides: Partial<PanelState>): PanelState {
  return {
    ...emptyPanelData(),
    connection: "live",
    snapshotAtMs: 1_700_000_000_000,
    ...overrides,
  };
}

describe("browser_notifications", () => {
  beforeEach(() => {
    localStorage.clear();
    setLocale("en");
  });

  afterEach(() => {
    localStorage.clear();
    setLocale("en");
  });

  test("persists enabled flag in localStorage", () => {
    expect(readNotificationsEnabled()).toBe(false);
    writeNotificationsEnabled(true);
    expect(localStorage.getItem(BROWSER_NOTIFICATIONS_STORAGE_KEY)).toBe("true");
    expect(readNotificationsEnabled()).toBe(true);
    writeNotificationsEnabled(false);
    expect(readNotificationsEnabled()).toBe(false);
  });

  test("ignores initial snapshot hydration", () => {
    const prev = stateWith({ snapshotAtMs: null });
    const next = stateWith({
      briefsById: { "brief-1": briefSummary({ stage: "accept" }) },
      attentionCardsById: { "c-1": attentionCard({ kind: "stage4_sign_off" }) },
    });
    expect(collectCompletionNotifications(prev, next, i18n.t)).toEqual([]);
  });

  test("detects ticket succeeded and failed transitions", () => {
    const brief = briefSummary({ brief_id: "brief-1", project_id: "proj-1" });
    const prev = stateWith({
      briefsById: { "brief-1": brief },
      ticketsByBriefId: {
        "brief-1": {
          T1: ticketResponse({ ticket_id: "T1", status: "running" }),
          T2: ticketResponse({ ticket_id: "T2", status: "running" }),
        },
      },
    });
    const next = stateWith({
      briefsById: { "brief-1": brief },
      ticketsByBriefId: {
        "brief-1": {
          T1: ticketResponse({ ticket_id: "T1", status: "succeeded" }),
          T2: ticketResponse({ ticket_id: "T2", status: "failed" }),
        },
      },
    });

    const items = collectCompletionNotifications(prev, next, i18n.t);
    expect(items).toHaveLength(2);
    expect(items[0]?.key).toBe("ticket:brief-1:T1:succeeded");
    expect(items[0]?.hash).toBe("#/p/proj-1/b/brief-1/implement");
    expect(items[1]?.key).toBe("ticket:brief-1:T2:failed");
  });

  test("detects brief accept stage transition", () => {
    const prev = stateWith({
      briefsById: {
        "b-1": briefSummary({ brief_id: "b-1", project_id: "p-1", stage: "implement" }),
      },
    });
    const next = stateWith({
      briefsById: {
        "b-1": briefSummary({ brief_id: "b-1", project_id: "p-1", stage: "accept" }),
      },
    });

    const items = collectCompletionNotifications(prev, next, i18n.t);
    expect(items).toHaveLength(1);
    expect(items[0]?.key).toBe("brief:b-1:accept");
  });

  test("notifies on high-signal new cards only", () => {
    const prev = stateWith({});
    const next = stateWith({
      attentionCardsById: {
        "c-s4": attentionCard({ card_id: "c-s4", kind: "stage4_sign_off", tier: "tier_1" }),
        "c-t2": attentionCard({ card_id: "c-t2", kind: "degraded_recovery", tier: "tier_2" }),
        "c-unm": attentionCard({
          card_id: "c-unm",
          brief_id: null,
          session_id: "sess-1",
          kind: "unmanaged_notification",
          tier: "tier_1",
        }),
        "c-t1": attentionCard({ card_id: "c-t1", kind: "stage3_blocked_question", tier: "tier_1" }),
      },
    });

    const items = collectCompletionNotifications(prev, next, i18n.t);
    expect(items.map((i) => i.key)).toEqual(["card:c-s4", "card:c-t2", "card:c-unm"]);
    expect(items[2]?.hash).toBe("#/fleet?session=sess-1");
  });
});
