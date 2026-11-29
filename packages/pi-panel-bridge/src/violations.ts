// Turning `panel-protocol`'s `ViolationEntry` list into the text `pi` reads.
//
// The Worker answers `422` with every reason a submission failed at once
// (`IpcValidationErrorResponse`: "every reason the submission was rejected, at once, so a single
// repair round can fix them all"). The bridge must preserve all of that: one line per violation,
// the exact JSON path, and the hint that says what to change — otherwise the model repairs the first
// error, resubmits, and burns a turn per violation.

import type { ViolationEntry } from "./ipc-client.ts";

/** One violation as `[source] field_path: message (Hint: remediation_hint)`. */
export function formatViolation(violation: ViolationEntry): string {
  return `[${violation.source}] ${violation.field_path}: ${violation.message} (Hint: ${violation.remediation_hint})`;
}

/** The whole `isError: true` body for one rejected call of `toolName`. */
export function formatViolations(toolName: string, violations: readonly ViolationEntry[]): string {
  const header =
    violations.length === 0
      ? `The Worker rejected ${toolName} but reported no violations; this is a Worker bug — stop and report it, do not resubmit blindly.`
      : `The Worker rejected ${toolName} with ${violations.length} violation(s). Fix every field below, then call ${toolName} again in this same turn:`;
  return [header, ...violations.map(formatViolation)].join("\n");
}
