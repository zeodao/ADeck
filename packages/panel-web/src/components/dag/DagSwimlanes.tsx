import {
  AlertTriangle,
  CheckCircle2,
  Clock,
  Lock,
  Play,
  RefreshCw,
  ShieldCheck,
  XCircle,
} from "lucide-react";
import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { TicketResponse } from "../../api/hub_rest";
import { Badge, StatusDot } from "../ui";
import { computeConnectedChain, ticketStatusVisual } from "./dag_edges";

export interface DagSwimlanesProps {
  layers: readonly TicketResponse[][];
  tickets: readonly TicketResponse[];
  lockHolderId: string | undefined;
}

interface EdgePath {
  key: string;
  fromId: string;
  toId: string;
  d: string;
}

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

/**
 * Multi-column topological swimlane DAG board with an adaptive SVG Bézier edge overlay and
 * transitive upstream/downstream hover/focus chain highlighting.
 */
export function DagSwimlanes({
  layers,
  tickets,
  lockHolderId,
}: DagSwimlanesProps): ReactElement {
  const { t } = useTranslation();
  const containerRef = useRef<HTMLDivElement | null>(null);
  const [focusedId, setFocusedId] = useState<string | null>(null);
  const [edges, setEdges] = useState<EdgePath[]>([]);
  const [svgSize, setSvgSize] = useState<{ width: number; height: number }>({
    width: 800,
    height: 400,
  });

  const chain = useMemo(
    () => computeConnectedChain(tickets, focusedId),
    [tickets, focusedId],
  );

  const ticketPairs = useMemo(() => {
    const idSet = new Set(tickets.map((ticket) => ticket.ticket_id));
    const pairs: { fromId: string; toId: string; key: string }[] = [];
    for (const ticket of tickets) {
      for (const dep of ticket.depends_on) {
        if (idSet.has(dep)) {
          pairs.push({ fromId: dep, toId: ticket.ticket_id, key: `${dep}->${ticket.ticket_id}` });
        }
      }
    }
    return pairs;
  }, [tickets]);

  const recomputeEdges = useCallback(() => {
    const container = containerRef.current;
    if (container === null) {
      setEdges([]);
      return;
    }

    const containerRect = container.getBoundingClientRect();
    const width = Math.max(container.scrollWidth || containerRect.width || 800, 1);
    const height = Math.max(container.scrollHeight || containerRect.height || 400, 1);
    setSvgSize({ width, height });

    const nodeEls = new Map<string, HTMLElement>();
    for (const el of container.querySelectorAll<HTMLElement>("[data-ticket-id]")) {
      const id = el.dataset["ticketId"];
      if (id !== undefined) nodeEls.set(id, el);
    }

    const computed: EdgePath[] = [];
    for (const { fromId, toId, key } of ticketPairs) {
      const fromEl = nodeEls.get(fromId);
      const toEl = nodeEls.get(toId);
      if (fromEl === undefined || toEl === undefined) continue;

      const fromRect = fromEl.getBoundingClientRect();
      const toRect = toEl.getBoundingClientRect();

      let x1 = fromRect.right - containerRect.left + container.scrollLeft;
      let y1 = fromRect.top + fromRect.height / 2 - containerRect.top + container.scrollTop;
      let x2 = toRect.left - containerRect.left + container.scrollLeft;
      let y2 = toRect.top + toRect.height / 2 - containerRect.top + container.scrollTop;

      // Fallback coordinates when layout rects are all 0 (e.g. jsdom) so paths stay valid.
      if (fromRect.width === 0 && toRect.width === 0) {
        x1 = 100;
        y1 = 40;
        x2 = 260;
        y2 = 40;
      }

      const dx = Math.max(Math.abs(x2 - x1) * 0.45, 36);
      const d = `M ${x1} ${y1} C ${x1 + dx} ${y1}, ${x2 - dx} ${y2}, ${x2} ${y2}`;
      computed.push({ key, fromId, toId, d });
    }
    setEdges(computed);
  }, [ticketPairs]);

  useLayoutEffect(() => {
    recomputeEdges();
    const container = containerRef.current;
    if (container === null || typeof ResizeObserver !== "function") return;
    const observer = new ResizeObserver(() => recomputeEdges());
    observer.observe(container);
    for (const el of container.querySelectorAll<HTMLElement>("[data-ticket-id]")) {
      observer.observe(el);
    }
    return () => observer.disconnect();
  }, [recomputeEdges, layers]);

  const hasFocus = focusedId !== null && chain.activeIds.size > 0;

  return (
    <div
      ref={containerRef}
      className="relative overflow-x-auto rounded-lg border border-border-subtle bg-subtle/40 p-4"
    >
      {/* Adaptive SVG Bézier dependency-edge overlay */}
      <svg
        data-testid="dag-edges"
        width={svgSize.width}
        height={svgSize.height}
        viewBox={`0 0 ${svgSize.width} ${svgSize.height}`}
        aria-hidden="true"
        className="pointer-events-none absolute inset-0 hidden md:block"
      >
        <defs>
          <marker
            id="dag-arrow"
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--border-strong)" />
          </marker>
          <marker
            id="dag-arrow-active"
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--accent-primary)" />
          </marker>
        </defs>

        {edges.map((edge) => {
          const isHighlighted = chain.activeEdges.has(edge.key);
          const isDimmed = hasFocus && !isHighlighted;
          return (
            <path
              key={edge.key}
              data-edge={edge.key}
              data-highlighted={isHighlighted ? "true" : "false"}
              d={edge.d}
              fill="none"
              stroke={isHighlighted ? "var(--accent-primary)" : "var(--border-strong)"}
              strokeWidth={isHighlighted ? 2.25 : 1.5}
              strokeOpacity={isDimmed ? 0.25 : isHighlighted ? 1 : 0.75}
              markerEnd={isHighlighted ? "url(#dag-arrow-active)" : "url(#dag-arrow)"}
            />
          );
        })}
      </svg>

      {/* Topological swimlanes */}
      <div className="relative z-10 flex flex-col gap-5 md:flex-row md:items-start md:gap-8">
        {layers.map((layer, depth) => (
          <section
            key={depth}
            className="dag-layer min-w-0 flex-1 md:min-w-[260px] md:max-w-[320px] space-y-3"
            data-testid={`dag-layer-${depth}`}
            aria-label={t("dag.layerHeading", { depth })}
          >
            <div className="flex items-center justify-between border-b border-border-subtle pb-1.5">
              <h3 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
                {t("dag.layerHeading", { depth })}
              </h3>
              <Badge tone="neutral" mono>
                {layer.length}
              </Badge>
            </div>

            <ul className="space-y-3 m-0 p-0 list-none">
              {layer.map((ticket) => {
                const holdsMergeLock = lockHolderId === ticket.ticket_id;
                const visual = ticketStatusVisual(ticket.status);
                const Icon = statusIcon(ticket.status);
                const isFocused = focusedId === ticket.ticket_id;
                const chainRole = isFocused
                  ? "focus"
                  : chain.upstream.has(ticket.ticket_id)
                    ? "upstream"
                    : chain.downstream.has(ticket.ticket_id)
                      ? "downstream"
                      : undefined;
                const isDimmed = hasFocus && !chain.activeIds.has(ticket.ticket_id);

                return (
                  <li
                    key={ticket.ticket_id}
                    tabIndex={0}
                    onMouseEnter={() => setFocusedId(ticket.ticket_id)}
                    onMouseLeave={() =>
                      setFocusedId((current) => (current === ticket.ticket_id ? null : current))
                    }
                    onFocus={() => setFocusedId(ticket.ticket_id)}
                    onBlur={() =>
                      setFocusedId((current) => (current === ticket.ticket_id ? null : current))
                    }
                    data-testid={`ticket-node-${ticket.ticket_id}`}
                    data-ticket-id={ticket.ticket_id}
                    data-chain={chainRole}
                    className={`@container rounded-md border bg-panel p-3.5 shadow-[var(--shadow-card)] space-y-2.5 transition-opacity duration-150 outline-none focus-visible:ring-2 focus-visible:ring-accent ${
                      holdsMergeLock
                        ? "border-merge border-t-[3px] border-t-merge ring-1 ring-merge/40"
                        : visual.cardBorder
                    } ${chainRole !== undefined ? "ring-2 ring-accent/60" : ""} ${
                      isDimmed ? "opacity-45" : "opacity-100"
                    }`}
                  >
                    <div className="flex items-start justify-between gap-2">
                      <strong className="text-sm font-semibold text-ink leading-snug">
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
                      <p className="font-mono-tabular text-2xs text-ink-muted m-0">
                        {t("dag.afterDepends", { deps: ticket.depends_on.join(", ") })}
                      </p>
                    )}
                  </li>
                );
              })}
            </ul>
          </section>
        ))}
      </div>
    </div>
  );
}
