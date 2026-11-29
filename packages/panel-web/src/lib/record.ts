/**
 * The one `unknown`-to-`Record<string, unknown>` narrowing in the console.
 *
 * `api/client.ts` narrows an error body and `api/events.ts` narrows an SSE frame; both need exactly
 * this predicate, and two byte-identical copies are two places for it to be wrong differently. It
 * lives here so the frame parsers and the REST failure reader cannot drift.
 */

/** Whether `value` is a non-null object, i.e. something whose fields can be read by name. */
export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}
