import type { ImplementFlowLedgerSnapshot } from "../api/client";
import type { BriefSummary } from "../api/hub_rest";

/**
 * Whether `brief` is stopped, has zero open `AttentionCard`s in the Attention Inbox, and has no
 * actively running Stage 2 or Stage 3 execution so it can be safely archived.
 */
export function isBriefArchivable(
  brief: BriefSummary,
  openCardCount: number,
  implementFlowLedger?: ImplementFlowLedgerSnapshot | null,
): boolean {
  if (openCardCount > 0) return false;
  const stage = brief.stage ?? "discuss";
  if (stage === "specify") {
    return (
      brief.stage2_substate !== "worker_exploring" &&
      brief.stage2_substate !== "mcp_solving" &&
      brief.stage2_substate !== "worker_comparing"
    );
  }
  if (stage === "implement") {
    return implementFlowLedger != null && implementFlowLedger.state !== "running";
  }
  return true;
}
