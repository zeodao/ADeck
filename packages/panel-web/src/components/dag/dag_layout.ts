import dagre from "@dagrejs/dagre";

import type { TicketResponse } from "../../api/hub_rest";

export const DAG_NODE_WIDTH = 276;
export const DAG_NODE_HEIGHT = 132;

export interface LayoutNode {
  ticket: TicketResponse;
  x: number;
  y: number;
}

export interface LayoutEdge {
  id: string;
  source: string;
  target: string;
}

export interface DagLayoutResult {
  nodes: LayoutNode[];
  edges: LayoutEdge[];
}

/**
 * Compute deterministic left-to-right (`LR`) hierarchical coordinates from `TicketResponse[]`
 * using `@dagrejs/dagre`.
 *
 * Gracefully handles empty graphs, disconnected roots, missing dependencies, and malformed cycles
 * (cycle back-edges are omitted from rank calculation while preserved as visual edges).
 */
export function computeDagLayout(tickets: readonly TicketResponse[]): DagLayoutResult {
  if (tickets.length === 0) {
    return { nodes: [], edges: [] };
  }

  const ordered = [...tickets].sort((a, b) => a.ticket_id.localeCompare(b.ticket_id));
  const byId = new Map(ordered.map((ticket) => [ticket.ticket_id, ticket]));

  // Collect valid edges (ignoring unknown dependencies) and identify acyclic rank edges.
  const allEdges: LayoutEdge[] = [];
  const adj = new Map<string, string[]>();
  for (const ticket of ordered) {
    for (const dep of ticket.depends_on) {
      if (!byId.has(dep)) continue;
      allEdges.push({
        id: `${dep}->${ticket.ticket_id}`,
        source: dep,
        target: ticket.ticket_id,
      });
      const list = adj.get(dep) ?? [];
      list.push(ticket.ticket_id);
      adj.set(dep, list);
    }
  }

  // DFS color marking (0 = unvisited, 1 = on stack, 2 = done) to break cycles cleanly.
  const color = new Map<string, number>();
  const backEdges = new Set<string>();
  const visit = (id: string): void => {
    color.set(id, 1);
    for (const next of adj.get(id) ?? []) {
      const state = color.get(next) ?? 0;
      if (state === 1) {
        backEdges.add(`${id}->${next}`);
      } else if (state === 0) {
        visit(next);
      }
    }
    color.set(id, 2);
  };
  for (const ticket of ordered) {
    if ((color.get(ticket.ticket_id) ?? 0) === 0) {
      visit(ticket.ticket_id);
    }
  }

  const graph = new dagre.graphlib.Graph();
  graph.setDefaultEdgeLabel(() => ({}));
  graph.setGraph({
    rankdir: "LR",
    nodesep: 44,
    ranksep: 96,
    marginx: 24,
    marginy: 24,
  });

  for (const ticket of ordered) {
    graph.setNode(ticket.ticket_id, { width: DAG_NODE_WIDTH, height: DAG_NODE_HEIGHT });
  }
  for (const edge of allEdges) {
    if (!backEdges.has(edge.id)) {
      graph.setEdge(edge.source, edge.target);
    }
  }

  dagre.layout(graph);

  const nodes: LayoutNode[] = ordered.map((ticket, index) => {
    const pos = graph.node(ticket.ticket_id);
    const x =
      pos !== undefined && Number.isFinite(pos.x)
        ? Math.round(pos.x - DAG_NODE_WIDTH / 2)
        : index * (DAG_NODE_WIDTH + 64);
    const y =
      pos !== undefined && Number.isFinite(pos.y)
        ? Math.round(pos.y - DAG_NODE_HEIGHT / 2)
        : 0;
    return { ticket, x, y };
  });

  return { nodes, edges: allEdges };
}
