import "@xyflow/react/dist/style.css";
import {
  Background,
  Handle,
  MarkerType,
  MiniMap,
  Position,
  ReactFlow,
  ReactFlowProvider,
  useEdgesState,
  useNodesState,
  useReactFlow,
  useViewport,
  type Edge,
  type Node,
  type NodeProps,
} from "@xyflow/react";
import {
  AlertTriangle,
  Clock,
  CheckCircle2,
  Lock,
  Maximize2,
  Play,
  RefreshCw,
  ShieldCheck,
  XCircle,
  ZoomIn,
  ZoomOut,
} from "lucide-react";
import { useEffect, useMemo } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { TicketResponse } from "../../api/hub_rest";
import { prefersReducedMotion } from "../../lib/keyboard";
import { useTheme } from "../../lib/theme";
import { Badge, Button, StatusDot } from "../ui";
import { ticketStatusVisual } from "./dag_edges";
import { DAG_NODE_HEIGHT, DAG_NODE_WIDTH, computeDagLayout } from "./dag_layout";

export interface DagCanvasProps {
  tickets: readonly TicketResponse[];
  lockHolderId: string | undefined;
}

interface TicketNodeData extends Record<string, unknown> {
  ticket: TicketResponse;
  holdsMergeLock: boolean;
}

type TicketFlowNode = Node<TicketNodeData, "ticket">;

const STATUS_ICONS: Record<TicketResponse["status"], typeof Clock> = {
  pending: Clock,
  ready: Play,
  running: RefreshCw,
  verifying_ticket: ShieldCheck,
  merging_integration: Lock,
  succeeded: CheckCircle2,
  blocked: AlertTriangle,
  failed: XCircle,
};

/** A status the console does not know still needs an icon; the clock says "state unclear". */
function statusIcon(status: TicketResponse["status"]): typeof Clock {
  return STATUS_ICONS[status as TicketResponse["status"]] ?? Clock;
}

function isActiveStatus(status: TicketResponse["status"]): boolean {
  return (
    status === "running" ||
    status === "verifying_ticket" ||
    status === "merging_integration"
  );
}

function TicketCanvasNode({ data }: NodeProps<TicketFlowNode>): ReactElement {
  const { t } = useTranslation();
  const { ticket, holdsMergeLock } = data;
  const visual = ticketStatusVisual(ticket.status);
  const Icon = statusIcon(ticket.status);

  return (
    <div
      data-testid={`ticket-node-${ticket.ticket_id}`}
      data-ticket-id={ticket.ticket_id}
      style={{ width: DAG_NODE_WIDTH, minHeight: DAG_NODE_HEIGHT }}
      className={`rounded-md border bg-panel p-3.5 shadow-[var(--shadow-card)] space-y-2.5 text-ink ${
        holdsMergeLock
          ? "border-merge border-t-[3px] border-t-merge ring-1 ring-merge/40"
          : visual.cardBorder
      }`}
    >
      <Handle
        type="target"
        position={Position.Left}
        className="!size-2.5 !border-border-strong !bg-elevated"
      />
      <div className="flex items-start justify-between gap-2">
        <strong className="text-sm font-semibold text-ink leading-snug line-clamp-2">
          {ticket.spec.title}
        </strong>
        <code className="font-mono-tabular shrink-0 rounded border border-border-subtle bg-subtle px-1.5 py-0.5 text-2xs font-semibold text-ink-secondary">
          {ticket.ticket_id}
        </code>
      </div>

      <div className="flex flex-wrap items-center gap-1.5">
        <Badge tone={visual.badgeTone}>
          <StatusDot tone={visual.dotTone} pulse={visual.pulse} />
          <Icon className="size-3 shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <span data-testid={`ticket-status-${ticket.ticket_id}`}>
            {t(`dag.status.${ticket.status}`)}
          </span>
        </Badge>

        <Badge
          tone={ticket.retry_count > 0 ? "warning" : "neutral"}
          mono
          data-testid={`ticket-retries-${ticket.ticket_id}`}
        >
          {t("dag.retryBadge", {
            count: ticket.retry_count,
            max: ticket.spec.max_verify_retries,
          })}
        </Badge>
      </div>

      {holdsMergeLock && (
        <div>
          <Badge
            tone="merge"
            data-testid={`ticket-lock-${ticket.ticket_id}`}
            className="motion-safe:animate-pulse"
          >
            <Lock className="size-3" strokeWidth={2} aria-hidden="true" />
            <span>{t("dag.mergeLockLabel")}</span>
          </Badge>
        </div>
      )}

      {ticket.depends_on.length > 0 && (
        <p className="font-mono-tabular text-2xs text-ink-muted m-0 truncate">
          {t("dag.afterDepends", { deps: ticket.depends_on.join(", ") })}
        </p>
      )}
      <Handle
        type="source"
        position={Position.Right}
        className="!size-2.5 !border-border-strong !bg-elevated"
      />
    </div>
  );
}

const NODE_TYPES = { ticket: TicketCanvasNode };

function DagCanvasInner({ tickets, lockHolderId }: DagCanvasProps): ReactElement {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const { zoomIn, zoomOut, fitView } = useReactFlow();
  const { zoom } = useViewport();
  const reducedMotion = prefersReducedMotion();

  const topologyKey = useMemo(
    () =>
      [...tickets]
        .sort((a, b) => a.ticket_id.localeCompare(b.ticket_id))
        .map((ticket) => `${ticket.ticket_id}:${[...ticket.depends_on].sort().join(",")}`)
        .join("|"),
    [tickets],
  );

  const layout = useMemo(() => computeDagLayout(tickets), [topologyKey]);

  const [nodes, setNodes, onNodesChange] = useNodesState<TicketFlowNode>([]);
  const [edges, setEdges, onEdgesChange] = useEdgesState<Edge>([]);

  // Recompute positions only when DAG topology changes (not on status-only SSE frames).
  useEffect(() => {
    const byId = new Map(tickets.map((ticket) => [ticket.ticket_id, ticket]));
    setNodes(
      layout.nodes.map((node) => {
        const latest = byId.get(node.ticket.ticket_id) ?? node.ticket;
        return {
          id: latest.ticket_id,
          type: "ticket",
          position: { x: node.x, y: node.y },
          data: {
            ticket: latest,
            holdsMergeLock: lockHolderId === latest.ticket_id,
          },
          draggable: true,
        };
      }),
    );
  }, [layout, setNodes]);

  // Live SSE ticket status / lock updates refresh node data & edge animation without resetting viewport.
  useEffect(() => {
    const byId = new Map(tickets.map((ticket) => [ticket.ticket_id, ticket]));
    setNodes((current) =>
      current.map((node) => {
        const latest = byId.get(node.id);
        if (latest === undefined) return node;
        return {
          ...node,
          data: {
            ticket: latest,
            holdsMergeLock: lockHolderId === latest.ticket_id,
          },
        };
      }),
    );

    setEdges(
      layout.edges.map((edge) => {
        const sourceTicket = byId.get(edge.source);
        const targetTicket = byId.get(edge.target);
        const active =
          (sourceTicket !== undefined && isActiveStatus(sourceTicket.status)) ||
          (targetTicket !== undefined && isActiveStatus(targetTicket.status));
        const merging =
          targetTicket?.status === "merging_integration" ||
          sourceTicket?.status === "merging_integration";
        const stroke = merging
          ? "var(--status-merge)"
          : active
            ? "var(--accent-primary)"
            : "var(--border-strong)";

        return {
          id: edge.id,
          source: edge.source,
          target: edge.target,
          animated: active && !reducedMotion,
          style: {
            stroke,
            strokeWidth: active ? 2.25 : 1.5,
          },
          markerEnd: {
            type: MarkerType.ArrowClosed,
            color: stroke,
          },
        };
      }),
    );
  }, [tickets, lockHolderId, layout, reducedMotion, setNodes, setEdges]);

  return (
    <div
      data-testid="dag-canvas"
      aria-label={t("dag.canvas.ariaLabel")}
      className="relative h-[500px] w-full overflow-hidden rounded-lg border border-border-subtle bg-subtle/40"
    >
      <div
        data-testid="dag-canvas-toolbar"
        className="absolute top-3 right-3 z-20 flex items-center gap-1.5 rounded-md border border-border-strong bg-panel/90 p-1 shadow-[var(--shadow-card)] backdrop-blur-md"
      >
        <Button
          variant="ghost"
          size="sm"
          aria-label={t("dag.canvas.zoomOut")}
          title={t("dag.canvas.zoomOut")}
          onClick={() => void zoomOut({ duration: reducedMotion ? 0 : 180 })}
        >
          <ZoomOut className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
        </Button>
        <span
          data-testid="dag-canvas-zoom"
          className="font-mono-tabular min-w-[3.25rem] text-center text-xs font-medium text-ink-secondary"
        >
          {t("dag.canvas.zoomReadout", { pct: Math.round(zoom * 100) })}
        </span>
        <Button
          variant="ghost"
          size="sm"
          aria-label={t("dag.canvas.zoomIn")}
          title={t("dag.canvas.zoomIn")}
          onClick={() => void zoomIn({ duration: reducedMotion ? 0 : 180 })}
        >
          <ZoomIn className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
        </Button>
        <Button
          variant="secondary"
          size="sm"
          onClick={() => void fitView({ padding: 0.25, duration: reducedMotion ? 0 : 200 })}
        >
          <Maximize2 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("dag.canvas.fitView")}</span>
        </Button>
      </div>

      <ReactFlow
        nodes={nodes}
        edges={edges}
        nodeTypes={NODE_TYPES}
        onNodesChange={onNodesChange}
        onEdgesChange={onEdgesChange}
        className={resolvedTheme}
        fitView
        fitViewOptions={{ padding: 0.25 }}
        minZoom={0.25}
        maxZoom={2}
        proOptions={{ hideAttribution: true }}
      >
        <Background gap={20} size={1} color="var(--border-subtle)" />
        <MiniMap
          pannable
          zoomable
          nodeColor="var(--accent-primary)"
          maskColor="color-mix(in oklab, var(--surface-canvas) 75%, transparent)"
          className="!rounded-sm !border !border-border-strong !bg-panel/90"
        />
      </ReactFlow>
    </div>
  );
}

/** Interactive zoom/pan/minimap React Flow DAG canvas with deterministic Dagre layout. */
export function DagCanvas(props: DagCanvasProps): ReactElement {
  return (
    <ReactFlowProvider>
      <DagCanvasInner {...props} />
    </ReactFlowProvider>
  );
}
