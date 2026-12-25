/**
 * Browser Notification API integration driven by live SSE state transitions.
 *
 * Pure diffing (`collectCompletionNotifications`) detects task completions &
 * high-signal attention arrivals without spamming on initial snapshot hydration:
 * - Ticket transitions into `succeeded` or `failed`
 * - Brief stage transitions into `accept` or `completed`
 * - Newly created `AttentionCard` items (`stage4_sign_off`, `unmanaged_notification`,
 *   `unmanaged_interactive_idle`, `tier_2` gates)
 *
 * Works with zero backend/VAPID setup while the tab is open or in the background.
 */
import { useCallback, useEffect, useRef, useState } from "react";
import type { TFunction } from "i18next";

import type { PanelState } from "../api/sse_store";

export const BROWSER_NOTIFICATIONS_STORAGE_KEY = "panel-browser-notifications";
export const SOUND_NOTIFICATIONS_STORAGE_KEY = "panel-sound-notifications";

export type NotificationPermissionState = "default" | "granted" | "denied" | "unsupported";

export interface BrowserNotificationItem {
  /** Deduplication key & browser `tag` so repeated renders collapse cleanly. */
  key: string;
  title: string;
  body: string;
  /** Optional hash route opened when the user clicks the notification. */
  hash: string;
}

export function isBrowserNotificationSupported(): boolean {
  return typeof window !== "undefined" && typeof window.Notification !== "undefined";
}

export function readNotificationPermission(): NotificationPermissionState {
  if (!isBrowserNotificationSupported()) return "unsupported";
  return window.Notification.permission;
}

export function readNotificationsEnabled(): boolean {
  if (typeof window === "undefined") return false;
  try {
    return window.localStorage.getItem(BROWSER_NOTIFICATIONS_STORAGE_KEY) === "true";
  } catch {
    return false;
  }
}

export function writeNotificationsEnabled(enabled: boolean): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(BROWSER_NOTIFICATIONS_STORAGE_KEY, enabled ? "true" : "false");
  } catch {
    // Ignore storage quota or private-mode restrictions.
  }
}

export function readSoundEnabled(): boolean {
  if (typeof window === "undefined") return false;
  try {
    return window.localStorage.getItem(SOUND_NOTIFICATIONS_STORAGE_KEY) === "true";
  } catch {
    return false;
  }
}

export function writeSoundEnabled(enabled: boolean): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(SOUND_NOTIFICATIONS_STORAGE_KEY, enabled ? "true" : "false");
  } catch {
    // Ignore storage quota or private-mode restrictions.
  }
}

/** Play a short two-note chime via Web Audio API (no external audio assets needed). */
export function playNotificationChime(kind: "complete" | "attention" = "complete"): void {
  if (typeof window === "undefined") return;
  const AudioCtx =
    window.AudioContext ||
    (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
  if (typeof AudioCtx !== "function") return;
  try {
    const ctx = new AudioCtx();
    const now = ctx.currentTime;
    const notes = kind === "complete" ? [523.25, 659.25] : [440, 554.37];
    notes.forEach((freq, idx) => {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.type = "sine";
      osc.frequency.setValueAtTime(freq, now + idx * 0.11);
      gain.gain.setValueAtTime(0.001, now + idx * 0.11);
      gain.gain.exponentialRampToValueAtTime(0.12, now + idx * 0.11 + 0.02);
      gain.gain.exponentialRampToValueAtTime(0.001, now + idx * 0.11 + 0.24);
      osc.connect(gain);
      gain.connect(ctx.destination);
      osc.start(now + idx * 0.11);
      osc.stop(now + idx * 0.11 + 0.26);
    });
    window.setTimeout(() => {
      void ctx.close().catch(() => {});
    }, 600);
  } catch {
    // Ignore autoplay/audio device restrictions.
  }
}

const NOTIFIABLE_CARD_KINDS = new Set<string>([
  "stage4_sign_off",
  "unmanaged_notification",
  "unmanaged_interactive_idle",
]);

function briefTitle(state: PanelState, briefId: string): string {
  const brief = state.briefsById[briefId];
  return brief?.requirement.title.trim() || briefId;
}

/**
 * Pure transition detector comparing `prev` and `next` `PanelState` snapshots.
 *
 * Callers MUST pass `prev` after the initial hydration snapshot (`prev.snapshotAtMs !== null`)
 * so reloading the page never replays historical notifications.
 */
export function collectCompletionNotifications(
  prev: PanelState,
  next: PanelState,
  t: TFunction,
): BrowserNotificationItem[] {
  if (prev.snapshotAtMs === null || next.snapshotAtMs === null) return [];

  const items: BrowserNotificationItem[] = [];

  // 1. Ticket completed or failed
  for (const [briefId, nextTickets] of Object.entries(next.ticketsByBriefId)) {
    const prevTickets = prev.ticketsByBriefId[briefId];
    if (prevTickets === undefined) continue;
    const brief = next.briefsById[briefId];
    const projectHash =
      brief !== undefined ? `#/p/${brief.project_id}/b/${briefId}/implement` : "#/inbox";
    for (const [ticketId, ticket] of Object.entries(nextTickets)) {
      const prevTicket = prevTickets[ticketId];
      if (prevTicket === undefined || prevTicket.status === ticket.status) continue;
      if (ticket.status === "succeeded") {
        items.push({
          key: `ticket:${briefId}:${ticketId}:succeeded`,
          title: t("shell.notifications.ticketSucceededTitle", { ticketId }),
          body: t("shell.notifications.ticketBody", {
            title: ticket.spec.title,
            brief: briefTitle(next, briefId),
          }),
          hash: projectHash,
        });
      } else if (ticket.status === "failed") {
        items.push({
          key: `ticket:${briefId}:${ticketId}:failed`,
          title: t("shell.notifications.ticketFailedTitle", { ticketId }),
          body: t("shell.notifications.ticketBody", {
            title: ticket.spec.title,
            brief: briefTitle(next, briefId),
          }),
          hash: projectHash,
        });
      }
    }
  }

  // 2. Brief reached acceptance or completion
  for (const [briefId, brief] of Object.entries(next.briefsById)) {
    const prevBrief = prev.briefsById[briefId];
    if (prevBrief === undefined || prevBrief.stage === brief.stage) continue;
    if (brief.stage === "accept") {
      items.push({
        key: `brief:${briefId}:accept`,
        title: t("shell.notifications.briefAcceptTitle"),
        body: briefTitle(next, briefId),
        hash: `#/p/${brief.project_id}/b/${briefId}/accept`,
      });
    }
  }

  // 3. New high-signal attention cards (sign-off, tier_2, unmanaged notification/idle)
  for (const [cardId, card] of Object.entries(next.attentionCardsById)) {
    if (card.status !== "open") continue;
    if (prev.attentionCardsById[cardId] !== undefined) continue;
    if (card.tier !== "tier_2" && !NOTIFIABLE_CARD_KINDS.has(card.kind)) continue;
    const summary = card.title.trim() || card.question.split(/\r?\n/)[0]?.trim() || cardId;
    const hash =
      !card.brief_id && card.session_id
        ? `#/fleet?session=${encodeURIComponent(card.session_id)}`
        : "#/inbox";
    items.push({
      key: `card:${cardId}`,
      title:
        card.kind === "stage4_sign_off"
          ? t("shell.notifications.briefAcceptTitle")
          : card.tier === "tier_2"
            ? t("shell.notifications.tier2Title")
            : t("shell.notifications.attentionTitle"),
      body: summary,
      hash,
    });
  }

  return items;
}

const MAX_SEEN_KEYS = 200;

export interface UseBrowserNotificationsResult {
  permission: NotificationPermissionState;
  enabled: boolean;
  supported: boolean;
  soundEnabled: boolean;
  toggle: () => Promise<void>;
  toggleSound: () => void;
}

/**
 * React hook managing opt-in browser toast notifications & chime sounds for live `PanelState` updates.
 */
export function useBrowserNotifications(
  state: PanelState | null,
  t: TFunction,
): UseBrowserNotificationsResult {
  const [permission, setPermission] = useState<NotificationPermissionState>(
    readNotificationPermission,
  );
  const [enabled, setEnabled] = useState<boolean>(readNotificationsEnabled);
  const [soundEnabled, setSoundEnabled] = useState<boolean>(readSoundEnabled);
  const prevStateRef = useRef<PanelState | null>(null);
  const seenKeysRef = useRef<Set<string>>(new Set());

  const supported = permission !== "unsupported";

  const toggleSound = useCallback((): void => {
    setSoundEnabled((prev) => {
      const next = !prev;
      writeSoundEnabled(next);
      if (next) playNotificationChime("complete");
      return next;
    });
  }, []);

  const toggle = useCallback(async (): Promise<void> => {
    if (!isBrowserNotificationSupported()) {
      setPermission("unsupported");
      return;
    }

    if (enabled && permission === "granted") {
      setEnabled(false);
      writeNotificationsEnabled(false);
      return;
    }

    let nextPermission: NotificationPermission = window.Notification.permission;
    if (nextPermission === "default") {
      nextPermission = await window.Notification.requestPermission();
    }
    setPermission(nextPermission);

    if (nextPermission === "granted") {
      setEnabled(true);
      writeNotificationsEnabled(true);
    } else {
      setEnabled(false);
      writeNotificationsEnabled(false);
    }
  }, [enabled, permission]);

  useEffect(() => {
    const prev = prevStateRef.current;
    prevStateRef.current = state;

    const canDesktopNotify = enabled && permission === "granted" && isBrowserNotificationSupported();
    if (state === null || (!canDesktopNotify && !soundEnabled)) return;
    if (prev === null || prev.snapshotAtMs === null || state.snapshotAtMs === null) return;

    const items = collectCompletionNotifications(prev, state, t);
    let playedSound = false;
    for (const item of items) {
      if (seenKeysRef.current.has(item.key)) continue;
      seenKeysRef.current.add(item.key);
      if (seenKeysRef.current.size > MAX_SEEN_KEYS) {
        const oldest = seenKeysRef.current.values().next().value;
        if (oldest !== undefined) seenKeysRef.current.delete(oldest);
      }

      if (soundEnabled && !playedSound) {
        playedSound = true;
        playNotificationChime(item.key.startsWith("card:") ? "attention" : "complete");
      }

      if (!canDesktopNotify) continue;
      try {
        const notification = new window.Notification(item.title, {
          body: item.body,
          tag: item.key,
        });
        notification.onclick = () => {
          window.focus();
          window.location.hash = item.hash;
          notification.close();
        };
      } catch {
        // Ignore environments that expose Notification constructor but block direct creation.
      }
    }
  }, [state, enabled, permission, soundEnabled, t]);

  return {
    permission,
    enabled: enabled && permission === "granted",
    supported,
    soundEnabled,
    toggle,
    toggleSound,
  };
}
