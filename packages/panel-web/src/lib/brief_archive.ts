import type { ImplementFlowLedgerSnapshot } from "../api/client";
import type { BriefSummary } from "../api/hub_rest";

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
  return !brief.archived_at_ms;
}
