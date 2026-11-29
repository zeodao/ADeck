/**
 * The console's one duration ladder, plus the one sentence a failed request should read as.
 *
 * Three views used to carry their own copy of the same `5 s / 60 s / 24 h / d` thresholds —
 * the inbox's wait age, the token console's `last seen`, the fleet monitor's heartbeat age — and
 * three copies drift: a card could read `waiting 2 d` beside a session reading `48 h ago` for the
 * same span of time. [`compactAge`] is the ladder; the three views keep their own wording on top of
 * it, because "waiting 20 s", "20 s ago" and "last seen 20 s ago" are different sentences about
 * the same number, not different numbers.
 */

/** How long something has been waiting or silent, in the one shape the whole console uses. */
export function compactAge(elapsedMs: number): string {
  const seconds = Math.floor(Math.max(0, elapsedMs) / 1_000);
  if (seconds < 5) return "just now";
  if (seconds < 60) return `${seconds} s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} h`;
  return `${Math.floor(hours / 24)} d`;
}

/** How long an `AttentionCard` has waited, from its creation to `nowMs` (ADR 0005's wait-age). */
export function formatWaitAge(createdAtMs: number, nowMs: number): string {
  return `waiting ${compactAge(nowMs - createdAtMs)}`;
}

/**
 * A Worker's `last_seen_at_ms` as an age, or `never connected` for one that has not called in yet.
 */
export function formatLastSeen(lastSeenAtMs: number | null, nowMs: number): string {
  if (lastSeenAtMs === null) return "never connected";
  const age = compactAge(nowMs - lastSeenAtMs);
  return age === "just now" ? "last seen just now" : `last seen ${age} ago`;
}

/** An `AgentHeartbeatEvent.reported_at_ms` as an age, for the fleet monitor's rows. */
export function formatHeartbeatAge(reportedAtMs: number, nowMs: number): string {
  const age = compactAge(nowMs - reportedAtMs);
  return age === "just now" ? age : `${age} ago`;
}

/**
 * The sentence a Commander should read when something failed: the Hub's own message when the Hub
 * answered, and one honest line when it did not. `ApiError extends Error`, so one branch covers both
 * the Hub's refusals and transport failures.
 */
export function messageOf(failure: unknown): string {
  return failure instanceof Error ? failure.message : "The Hub could not be reached.";
}
