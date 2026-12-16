import type { TicketResponse } from "../../api/hub_rest";
import type { BadgeTone, StatusDotTone } from "../ui";

export interface ConnectedChain {
  /** Transitive upstream prerequisite ticket IDs (excluding `focusId`). */
  upstream: Set<string>;
  /** Transitive downstream dependent ticket IDs (excluding `focusId`). */
  downstream: Set<string>;
  /** All highlighted ticket IDs (`focusId` + `upstream` + `downstream`). */
  activeIds: Set<string>;
  /** Directed edge keys `"${fromId}->${toId}"` along the highlighted chain. */
  activeEdges: Set<string>;
}

/**
 * Compute transitive upstream prerequisites and downstream dependents for a focused/hovered ticket.
 * Cycle-safe via visited tracking.
 */
export function computeConnectedChain(
  tickets: readonly TicketResponse[],
  focusId: string | null,
): ConnectedChain {
  const upstream = new Set<string>();
  const downstream = new Set<string>();
  const activeIds = new Set<string>();
  const activeEdges = new Set<string>();

  if (focusId === null) {
    return { upstream, downstream, activeIds, activeEdges };
  }

  const byId = new Map<string, TicketResponse>();
  const childrenById = new Map<string, string[]>();
  for (const ticket of tickets) {
    byId.set(ticket.ticket_id, ticket);
    for (const dep of ticket.depends_on) {
      const list = childrenById.get(dep) ?? [];
      list.push(ticket.ticket_id);
      childrenById.set(dep, list);
    }
  }

  if (!byId.has(focusId)) {
    return { upstream, downstream, activeIds, activeEdges };
  }

  activeIds.add(focusId);

  // Walk upstream prerequisites
  const upQueue: string[] = [focusId];
  const upVisited = new Set<string>([focusId]);
  while (upQueue.length > 0) {
    const currentId = upQueue.shift();
    if (currentId === undefined) continue;
    const ticket = byId.get(currentId);
    if (ticket === undefined) continue;
    for (const dep of ticket.depends_on) {
      if (!byId.has(dep)) continue;
      activeEdges.add(`${dep}->${currentId}`);
      if (!upVisited.has(dep)) {
        upVisited.add(dep);
        upstream.add(dep);
        activeIds.add(dep);
        upQueue.push(dep);
      }
    }
  }

  // Walk downstream dependents
  const downQueue: string[] = [focusId];
  const downVisited = new Set<string>([focusId]);
  while (downQueue.length > 0) {
    const currentId = downQueue.shift();
    if (currentId === undefined) continue;
    for (const childId of childrenById.get(currentId) ?? []) {
      activeEdges.add(`${currentId}->${childId}`);
      if (!downVisited.has(childId)) {
        downVisited.add(childId);
        downstream.add(childId);
        activeIds.add(childId);
        downQueue.push(childId);
      }
    }
  }

  return { upstream, downstream, activeIds, activeEdges };
}

/**
 * Semantic badge & dot tones for each of the 8 `TicketStatus` states.
 *
 * A `status` the console build does not know (a newer Hub reporting a new lifecycle state)
 * degrades to the neutral visual instead of returning `undefined` and tearing the render tree
 * down; the node itself stays on the board.
 */
export function ticketStatusVisual(status: TicketResponse["status"]): {
  badgeTone: BadgeTone;
  dotTone: StatusDotTone;
  pulse: boolean;
  cardBorder: string;
} {
  switch (status) {
    case "pending":
      return {
        badgeTone: "neutral",
        dotTone: "neutral",
        pulse: false,
        cardBorder: "border-border-subtle",
      };
    case "ready":
      return {
        badgeTone: "accent",
        dotTone: "info",
        pulse: false,
        cardBorder: "border-accent-border",
      };
    case "running":
      return {
        badgeTone: "info",
        dotTone: "info",
        pulse: true,
        cardBorder: "border-info-border",
      };
    case "verifying_ticket":
      return {
        badgeTone: "info",
        dotTone: "info",
        pulse: true,
        cardBorder: "border-info-border",
      };
    case "merging_integration":
      return {
        badgeTone: "merge",
        dotTone: "merge",
        pulse: true,
        cardBorder: "border-merge ring-1 ring-merge/40",
      };
    case "succeeded":
      return {
        badgeTone: "success",
        dotTone: "success",
        pulse: false,
        cardBorder: "border-success-border",
      };
    case "blocked":
      return {
        badgeTone: "warning",
        dotTone: "warning",
        pulse: true,
        cardBorder: "border-warning-border",
      };
    case "failed":
      return {
        badgeTone: "danger",
        dotTone: "danger",
        pulse: false,
        cardBorder: "border-danger-border",
      };
    default:
      return {
        badgeTone: "neutral",
        dotTone: "neutral",
        pulse: false,
        cardBorder: "border-border-subtle",
      };
  }
}
