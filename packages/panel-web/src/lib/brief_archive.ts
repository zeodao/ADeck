import type { ImplementFlowLedgerSnapshot } from "../api/client";
import type { BriefSummary } from "../api/hub_rest";

/** Whether `brief` has been soft-archived (`archived_at_ms != null`). */
export function isBriefArchived(brief: BriefSummary | null | undefined): boolean {
  return brief?.archived_at_ms != null;
}

/**
 * Whether `brief` can be archived right now.
 *
 * Any unarchived brief (`!archived_at_ms`) can be archived directly: archiving an unfinished
 * brief aborts active sessions, closes the brief, and reclaims local Git worktrees and unmerged
 * branches (Stage 4 sign-off/tag auto-archives it).
 */
export function isBriefArchivable(
  brief: BriefSummary,
  _openCardCount?: number,
  _implementFlowLedger?: ImplementFlowLedgerSnapshot | null,
): boolean {
  return !isBriefArchived(brief);
}

export type ArchivedOutcomeKey =
  | "workspace.archived.outcomeMerged"
  | "workspace.archived.outcomeAcceptedTagged"
  | "workspace.archived.outcomeAccepted"
  | "workspace.archived.outcomeClosed";

/** Terminal outcome i18n key for an archived brief. */
export function archivedOutcomeKey(brief: BriefSummary): ArchivedOutcomeKey {
  if (brief.accepted_mode === "local_merge") return "workspace.archived.outcomeMerged";
  if (brief.accepted_mode === "tag_archive") return "workspace.archived.outcomeAcceptedTagged";
  if (brief.accepted_at_ms != null) return "workspace.archived.outcomeAccepted";
  return "workspace.archived.outcomeClosed";
}

/** Format an `archived_at_ms` Unix millisecond timestamp for display in the archived banner. */
export function formatArchivedTimestamp(archivedAtMs: number): string {
  if (!Number.isFinite(archivedAtMs) || archivedAtMs <= 0) return "";
  try {
    return new Date(archivedAtMs).toLocaleString();
  } catch {
    return new Date(archivedAtMs).toISOString();
  }
}
