/**
 * Periodic tick hook for relative age labels (`formatWaitAge`, `formatHeartbeatAge`,
 * `formatLastSeen`).
 *
 * Views derive relative ages from an injected `now()` clock during render; without a periodic
 * re-render, a quiet view whose SSE stream has no new frames would leave `"waiting 20 s"` or
 * `"last seen just now"` frozen indefinitely. This hook bumps a counter on a `30 s` interval and
 * tears the timer down cleanly on unmount.
 */
import { useEffect, useState } from "react";

/** Default refresh cadence for relative age labels (30 seconds). */
export const DEFAULT_AGE_TICK_MS = 30_000;

/** Trigger a periodic re-render so relative age labels stay current, cleaning up on unmount. */
export function useAgeTick(intervalMs: number = DEFAULT_AGE_TICK_MS): void {
  const [, setTick] = useState(0);

  useEffect(() => {
    if (intervalMs <= 0) return;
    const timerId = globalThis.setInterval(() => {
      setTick((current) => current + 1);
    }, intervalMs);
    return () => {
      globalThis.clearInterval(timerId);
    };
  }, [intervalMs]);
}
