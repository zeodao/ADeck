/**
 * The Stage 3 Ticket DAG Board and the Stage 4 acceptance console.
 *
 * @see docs/specs/m5-panel-web.md §Solution §4
 * @see docs/specs/panel-web-ui-redesign.md §6.4
 */
import "../i18n";
import { Columns3, GitBranch, Lock, Network, ShieldAlert, Unlock, X } from "lucide-react";
import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AcceptanceBundle, AttentionCard } from "../api/client";
import type { PanelClient } from "../api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_CANCEL_BRIEF,
  CARD_OPTION_STAGE3_COLD_RESUME,
  type TicketResponse,
} from "../api/hub_rest";
import type { PanelState } from "../api/sse_store";
import { selectAgentFleet, selectOpenCards } from "../api/sse_store";
import { DagSwimlanes, ImplementFlowLedgerPanel, Stage4Review } from "../components/dag";
import { DagCanvas } from "../components/dag/DagCanvas";
import {
  Badge,
  Button,
  CancelBriefButton,
  CancelBriefDialog,
  CancelBriefFeedback,
  Card,
  EmptyState,
  StatusDot,
  useCancelBrief,
} from "../components/ui";
import { isBriefArchived } from "../lib/brief_archive";
import { workflowStageLabel } from "../lib/enum_labels";
import { messageOf } from "../lib/format";
import { navigate } from "../lib/router";

/**
 * Re-exported M1-generated Stage 4 option constants (`panel_protocol::CARD_OPTION_CONSTANTS`,
 * ADR-0008 §7). `ACCEPT_AND_MERGE_OPTION` is retained as a backwards-compatible alias.
 */
export { CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG };
export const ACCEPT_AND_MERGE_OPTION = CARD_OPTION_ACCEPT_AND_MERGE;

/** What the board needs. */
export interface PipelineDagBoardProps {
  /** The live store snapshot: projects, briefs, tickets and the open cards. */
  state: PanelState;
  /** The requirement on screen, chosen in the shell's requirement picker (`App.tsx`). */
  briefId?: string;
  /** The REST client the Stage 4 sign-off goes through. */
  client?: PanelClient;
  /** The sanitized `AcceptanceBundle` to review, as read from the Hub. */
  bundle?: AcceptanceBundle | null;
  /** When hosted inside `BriefWorkspace` Implement tab, Stage 4 lives in Accept tab. */
  hideStage4?: boolean;
  /** When hosted inside `BriefWorkspace`, the workspace header owns CancelBrief. */
  hideCancelBrief?: boolean;
  /** When the brief is archived, render read-only with write controls disabled and dimmed. */
  readOnly?: boolean;
}

export type DagViewMode = "swimlanes" | "canvas";

export const DAG_VIEW_MODE_STORAGE_KEY = "panel-dag-view-mode";

function readDagViewMode(): DagViewMode {
  try {
    return globalThis.localStorage?.getItem(DAG_VIEW_MODE_STORAGE_KEY) === "canvas"
      ? "canvas"
      : "swimlanes";
  } catch {
    return "swimlanes";
  }
}

/** The DAG board. */
export function PipelineDagBoard({
  state,
  briefId,
  client,
  bundle = null,
  hideStage4 = false,
  hideCancelBrief = false,
  readOnly = false,
}: PipelineDagBoardProps): ReactElement {
  const { t } = useTranslation();
  const [viewMode, setViewMode] = useState<DagViewMode>(() => readDagViewMode());
  const [resolvingRecoveryOption, setResolvingRecoveryOption] = useState<string | null>(null);
  const [pendingRecoveryCardCancel, setPendingRecoveryCardCancel] = useState<AttentionCard | null>(
    null,
  );
  const [selectedMobileTicket, setSelectedMobileTicket] = useState<TicketResponse | null>(null);

  function switchViewMode(next: DagViewMode): void {
    setViewMode(next);
    try {
      globalThis.localStorage?.setItem(DAG_VIEW_MODE_STORAGE_KEY, next);
    } catch {
      // Ignore storage write errors.
    }
  }
  const activeBriefId = briefId;
  const brief =
    activeBriefId === undefined
      ? undefined
      : (state.briefsById[activeBriefId] ?? state.archivedBriefsById?.[activeBriefId]);
  const isReadOnly = readOnly || isBriefArchived(brief);
  const cancelBrief = useCancelBrief(
    client,
    activeBriefId,
    brief?.stage,
    t("dag.cancelBriefOutcome"),
  );
  useEffect(() => {
    setPendingRecoveryCardCancel(null);
  }, [activeBriefId]);
  const tickets =
    activeBriefId === undefined ? [] : Object.values(state.ticketsByBriefId[activeBriefId] ?? {});
  const layers = dagLayers(tickets);
  const lockHolder = tickets.find((ticket) => ticket.status === "merging_integration");
  const projectId = brief?.project_id;
  const project = projectId === undefined ? undefined : state.projectsById[projectId];
  const succeededCount = tickets.filter((ticket) => ticket.status === "succeeded").length;
  const progressPct =
    tickets.length === 0 ? 0 : Math.round((succeededCount / tickets.length) * 100);
  const ledger =
    activeBriefId === undefined ? undefined : state.implementFlowLedgersByBriefId[activeBriefId];
  const managedSessions = selectAgentFleet(state).filter((session) => session.managed);

  return (
    <section className="space-y-5" aria-labelledby="dag-board-title">
      <Card className="space-y-3">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div className="space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <GitBranch className="size-5 text-accent" strokeWidth={1.75} aria-hidden="true" />
              <h2
                id="dag-board-title"
                className="text-xl font-semibold tracking-tight text-ink m-0"
              >
                {t("dag.title")}
              </h2>
              {project !== undefined && (
                <span className="inline-flex items-center gap-1.5 text-sm text-ink-secondary">
                  <span>· {project.name}</span>
                  <Badge tone="info" data-testid="project-stage">
                    {workflowStageLabel(project.current_stage, t)}
                  </Badge>
                </span>
              )}
            </div>
            {brief !== undefined && (
              <p className="text-sm text-ink-secondary m-0">{brief.requirement.title}</p>
            )}
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <div
              role="group"
              aria-label={t("dag.viewMode.label")}
              data-testid="dag-view-toggle"
              className="inline-flex items-center gap-1 rounded-sm border border-border-subtle bg-canvas p-0.5"
            >
              <button
                type="button"
                aria-pressed={viewMode === "swimlanes"}
                onClick={() => switchViewMode("swimlanes")}
                className={`inline-flex items-center gap-1.5 rounded-xs px-2.5 py-1 text-xs font-medium transition-colors cursor-pointer ${
                  viewMode === "swimlanes"
                    ? "bg-elevated text-ink border border-border-strong shadow-xs"
                    : "text-ink-muted hover:text-ink border border-transparent"
                }`}
              >
                <Columns3 className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("dag.viewMode.swimlanes")}</span>
              </button>
              <button
                type="button"
                aria-pressed={viewMode === "canvas"}
                onClick={() => switchViewMode("canvas")}
                className={`inline-flex items-center gap-1.5 rounded-xs px-2.5 py-1 text-xs font-medium transition-colors cursor-pointer ${
                  viewMode === "canvas"
                    ? "bg-elevated text-ink border border-border-strong shadow-xs"
                    : "text-ink-muted hover:text-ink border border-transparent"
                }`}
              >
                <Network className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("dag.viewMode.canvas")}</span>
              </button>
            </div>

            <div
              data-testid="merge-lock"
              className={`inline-flex items-center gap-2 rounded-full border px-3 py-1 text-xs font-medium ${
                lockHolder !== undefined
                  ? "border-merge-border bg-merge-bg text-merge"
                  : "border-border-subtle bg-elevated text-ink-secondary"
              }`}
            >
            {lockHolder !== undefined ? (
              <>
                <StatusDot tone="merge" pulse />
                <Lock className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>
                  {t("dag.mergeLockLabel")}:{" "}
                  <strong>
                    {t("dag.mergeLockHeldBy", { ticketId: lockHolder.ticket_id })}
                  </strong>
                </span>
              </>
            ) : (
              <>
                <Unlock className="size-3.5 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
                <span>
                  {t("dag.mergeLockLabel")}: {t("dag.mergeLockFree")}
                </span>
              </>
            )}
            </div>

            {!hideCancelBrief &&
              brief !== undefined &&
              client !== undefined &&
              (!cancelBrief.isCancelled || isReadOnly) && (
                <CancelBriefButton
                  cancelling={cancelBrief.cancelling}
                  disabled={isReadOnly}
                  label={t("dag.cancelBriefButton")}
                  cancellingLabel={t("dag.cancellingBrief")}
                  testId="dag-cancel-brief-btn"
                  onClick={() => {
                    if (isReadOnly) return;
                    setPendingRecoveryCardCancel(null);
                    cancelBrief.openConfirm();
                  }}
                />
              )}
          </div>
        </div>

        {tickets.length > 0 && (
          <div className="space-y-1.5 pt-1">
            <div className="flex items-center justify-between text-xs text-ink-secondary">
              <span className="font-mono-tabular">
                {t("dag.progressSummary", { succeeded: succeededCount, total: tickets.length })}
              </span>
              <span className="font-mono-tabular text-ink-muted">{progressPct}%</span>
            </div>
            <div className="h-2 w-full overflow-hidden rounded-full bg-subtle">
              <div
                className="h-full rounded-full bg-success transition-[width] duration-200"
                style={{ width: `${progressPct}%` }}
              />
            </div>
          </div>
        )}
      </Card>

      <CancelBriefFeedback
        isCancelled={cancelBrief.isCancelled}
        cancelledBanner={t("dag.cancelledBanner")}
        cancelledBannerTestId="dag-brief-cancelled-banner"
        outcome={cancelBrief.outcome}
        error={cancelBrief.error}
      />

      {(() => {
        const recoveryCard = stage3RecoveryCardFor(state, activeBriefId);
        if (cancelBrief.isCancelled || recoveryCard === undefined) return null;
        return (
          <Card
            className="border-danger-border bg-danger-bg/40 space-y-3"
            data-testid="stage3-recovery-card"
          >
            <div className="flex items-start gap-2">
              <ShieldAlert className="size-4 text-danger shrink-0 mt-0.5" aria-hidden="true" />
              <div className="space-y-1 flex-1">
                <h3 className="text-sm font-semibold text-ink m-0">{recoveryCard.title}</h3>
                <p className="text-xs text-ink-secondary m-0">{recoveryCard.question}</p>
              </div>
            </div>
            {client !== undefined && (
              <div className={`flex flex-wrap items-center gap-2${isReadOnly ? " opacity-60" : ""}`}>
                {recoveryCard.options.some(
                  (opt) => opt.option_id === CARD_OPTION_STAGE3_COLD_RESUME,
                ) && (
                  <Button
                    type="button"
                    variant="primary"
                    size="sm"
                    disabled={isReadOnly || resolvingRecoveryOption !== null || cancelBrief.cancelling}
                    data-testid="stage3-cold-resume-btn"
                    onClick={async () => {
                      if (isReadOnly) return;
                      cancelBrief.setError(null);
                      cancelBrief.setOutcome(null);
                      setResolvingRecoveryOption(CARD_OPTION_STAGE3_COLD_RESUME);
                      try {
                        await client.resolveCard(recoveryCard.card_id, {
                          chosen_option_id: CARD_OPTION_STAGE3_COLD_RESUME,
                        });
                        cancelBrief.setOutcome(t("dag.stage3Recovery.resumedOutcome"));
                      } catch (failure) {
                        cancelBrief.setError(messageOf(failure));
                      } finally {
                        setResolvingRecoveryOption(null);
                      }
                    }}
                  >
                    {resolvingRecoveryOption === CARD_OPTION_STAGE3_COLD_RESUME
                      ? t("dag.stage3Recovery.resuming")
                      : t("dag.stage3Recovery.coldResume")}
                  </Button>
                )}
                {recoveryCard.options.some(
                  (opt) => opt.option_id === CARD_OPTION_CANCEL_BRIEF,
                ) && (
                  <Button
                    type="button"
                    variant="danger"
                    size="sm"
                    disabled={isReadOnly || resolvingRecoveryOption !== null || cancelBrief.cancelling}
                    data-testid="stage3-recovery-cancel-btn"
                    onClick={() => {
                      if (isReadOnly) return;
                      setPendingRecoveryCardCancel(recoveryCard);
                      cancelBrief.openConfirm();
                    }}
                  >
                    {t("dag.stage3Recovery.cancelBrief")}
                  </Button>
                )}
              </div>
            )}
          </Card>
        );
      })()}

      {tickets.length === 0 ? (
        <EmptyState
          icon={<GitBranch className="size-5" strokeWidth={1.75} aria-hidden="true" />}
          description={t("dag.empty")}
        />
      ) : (
        <>
          {/* Mobile (< 768px) vertical topological phase ticket flow */}
          <div className="space-y-4 md:hidden" data-testid="dag-mobile-list">
            {layers.map((layerTickets, layerIdx) => (
              <div key={layerIdx} className="space-y-2">
                <div className="flex items-center gap-2 px-1">
                  <span className="inline-flex size-5 items-center justify-center rounded-full border border-border-strong bg-elevated font-mono-tabular text-[11px] font-semibold text-ink">
                    {layerIdx + 1}
                  </span>
                  <span className="text-xs font-semibold text-ink-secondary">
                    {`Phase ${layerIdx + 1}`}
                  </span>
                </div>
                <div className="space-y-2">
                  {layerTickets.map((ticket) => {
                    const isLockHolder = lockHolder?.ticket_id === ticket.ticket_id;
                    return (
                      <button
                        key={ticket.ticket_id}
                        type="button"
                        data-testid={`dag-mobile-ticket-${ticket.ticket_id}`}
                        onClick={() => setSelectedMobileTicket(ticket)}
                        className="flex min-h-[56px] w-full flex-col gap-1.5 rounded-2xl border border-border-subtle bg-panel/85 p-3.5 text-left backdrop-blur-md active:bg-elevated cursor-pointer"
                      >
                        <div className="flex items-center justify-between gap-2 w-full">
                          <code className="font-mono-tabular text-xs font-semibold text-ink">
                            {ticket.ticket_id}
                          </code>
                          <div className="flex items-center gap-1.5">
                            {isLockHolder && <Lock className="size-3.5 text-merge" aria-hidden="true" />}
                            <Badge
                              tone={
                                ticket.status === "succeeded"
                                  ? "success"
                                  : ticket.status === "failed"
                                    ? "danger"
                                    : ticket.status === "merging_integration"
                                      ? "merge"
                                      : "info"
                              }
                            >
                              {ticket.status}
                            </Badge>
                          </div>
                        </div>
                        <span className="text-sm font-medium text-ink line-clamp-2">
                          {ticket.spec.title}
                        </span>
                      </button>
                    );
                  })}
                </div>
              </div>
            ))}
          </div>

          {/* Desktop (>= 768px) swimlanes / interactive canvas */}
          <div className="hidden md:block">
            {viewMode === "canvas" ? (
              <DagCanvas tickets={tickets} lockHolderId={lockHolder?.ticket_id} />
            ) : (
              <DagSwimlanes
                layers={layers}
                tickets={tickets}
                lockHolderId={lockHolder?.ticket_id}
              />
            )}
          </div>

          {/* Mobile ticket detail bottom sheet */}
          {selectedMobileTicket !== null && (
            <div
              className="fixed inset-0 z-40 flex items-end md:hidden"
              data-testid="dag-mobile-ticket-sheet"
              role="dialog"
              aria-modal="false"
            >
              <div
                className="absolute inset-0 bg-black/45 backdrop-blur-[2px]"
                aria-hidden="true"
                onClick={() => setSelectedMobileTicket(null)}
              />
              <div className="relative z-10 w-full max-h-[75dvh] overflow-y-auto rounded-t-2xl border-t border-border-strong bg-panel/95 p-4 space-y-3 shadow-elevated backdrop-blur-xl">
                <div className="flex items-start justify-between gap-2">
                  <div className="min-w-0 space-y-1">
                    <code className="font-mono-tabular text-xs font-semibold text-accent">
                      {selectedMobileTicket.ticket_id}
                    </code>
                    <h3 className="m-0 text-base font-semibold text-ink">
                      {selectedMobileTicket.spec.title}
                    </h3>
                  </div>
                  <button
                    type="button"
                    aria-label={t("common.close")}
                    onClick={() => setSelectedMobileTicket(null)}
                    className="inline-flex size-9 shrink-0 items-center justify-center rounded-lg text-ink-secondary hover:bg-elevated cursor-pointer"
                  >
                    <X className="size-4" strokeWidth={1.75} aria-hidden="true" />
                  </button>
                </div>
                <div className="flex flex-wrap gap-2">
                  <Badge tone="info">{selectedMobileTicket.status}</Badge>
                  {selectedMobileTicket.spec.depends_on.length > 0 && (
                    <Badge tone="neutral">
                      {`Deps: ${selectedMobileTicket.spec.depends_on.join(", ")}`}
                    </Badge>
                  )}
                </div>
                {selectedMobileTicket.spec.objective && (
                  <p className="m-0 text-sm text-ink-secondary leading-relaxed">
                    {selectedMobileTicket.spec.objective}
                  </p>
                )}
              </div>
            </div>
          )}
        </>
      )}

      <ImplementFlowLedgerPanel
        ledger={ledger}
        sessions={managedSessions}
        client={client}
        stage={brief?.stage}
        briefId={activeBriefId}
        readOnly={isReadOnly}
        onOpenAccept={
          projectId !== undefined && activeBriefId !== undefined
            ? () =>
                navigate({
                  kind: "brief-workspace",
                  projectId,
                  briefId: activeBriefId,
                  stage: "accept",
                  round: null,
                })
            : undefined
        }
      />

      {!hideStage4 && (
        <Stage4Review
          key={activeBriefId}
          card={signOffCardFor(state, activeBriefId)}
          bundle={bundle}
          client={client}
          ledger={ledger}
          defaultTargetBranch={project?.default_target_branch}
          readOnly={isReadOnly}
        />
      )}

      <CancelBriefDialog
        open={cancelBrief.confirmOpen}
        title={t("dag.cancelBriefTitle")}
        description={t("dag.cancelBriefPrompt")}
        confirmLabel={t("dag.cancelBriefConfirm")}
        cancellingLabel={t("dag.cancellingBrief")}
        cancelling={cancelBrief.cancelling}
        testId="dag-cancel-brief-confirm"
        onConfirm={() => {
          const targetCard = pendingRecoveryCardCancel;
          setPendingRecoveryCardCancel(null);
          void cancelBrief.executeCancel(
            targetCard !== null && client !== undefined
              ? async () => {
                  await client.resolveCard(targetCard.card_id, {
                    chosen_option_id: CARD_OPTION_CANCEL_BRIEF,
                  });
                }
              : undefined,
          );
        }}
        onCancel={() => {
          setPendingRecoveryCardCancel(null);
          cancelBrief.closeConfirm();
        }}
      />
    </section>
  );
}

// ---------------------------------------------------------------------------
// Derivations
// ---------------------------------------------------------------------------

/**
 * The frozen DAG as dependency layers: layer `0` holds the tickets nothing blocks, layer `k` holds
 * the tickets whose deepest dependency is in layer `k - 1`.
 */
export function dagLayers(tickets: readonly TicketResponse[]): TicketResponse[][] {
  const byId = new Map(tickets.map((ticket) => [ticket.ticket_id, ticket]));
  const depths = new Map<string, number>();
  const open = new Set<string>();

  const depthOf = (ticketId: string): number => {
    const known = depths.get(ticketId);
    if (known !== undefined) return known;
    const ticket = byId.get(ticketId);
    if (ticket === undefined) return -1;
    if (open.has(ticketId)) return -1;
    open.add(ticketId);
    let deepest = -1;
    for (const dependency of ticket.depends_on) {
      deepest = Math.max(deepest, depthOf(dependency));
    }
    open.delete(ticketId);
    depths.set(ticketId, deepest + 1);
    return deepest + 1;
  };

  const layers: TicketResponse[][] = [];
  for (const ticket of tickets) {
    const depth = depthOf(ticket.ticket_id);
    const layer = layers[depth] ?? [];
    layer.push(ticket);
    layers[depth] = layer;
  }
  // A hole (a depth nobody landed in) would make `layers.map` skip an index and desynchronise the
  // `dag-layer-{depth}` testids; degrade it to an empty layer instead of a sparse array.
  for (let depth = 0; depth < layers.length; depth += 1) {
    layers[depth] ??= [];
  }
  return layers;
}

/** The label a `TicketStatus` carries in the console, using the glossary's names. */
export function ticketStatusLabel(status: TicketResponse["status"]): string {
  switch (status) {
    case "pending":
      return "Pending";
    case "ready":
      return "Ready";
    case "running":
      return "Running";
    case "verifying_ticket":
      return "VerifyingTicket (Phase A)";
    case "merging_integration":
      return "MergingIntegration (Phase B)";
    case "succeeded":
      return "Succeeded";
    case "blocked":
      return "Blocked";
    case "failed":
      return "Failed";
    default:
      return "Unknown";
  }
}

/** The newest open Stage 3 recovery card (`stage3_cold_resume`) of `briefId`. */
function stage3RecoveryCardFor(
  state: PanelState,
  briefId: string | undefined,
): AttentionCard | undefined {
  return selectOpenCards(state)
    .filter(
      (card) =>
        card.kind === "degraded_recovery" &&
        card.options.some((option) => option.option_id === CARD_OPTION_STAGE3_COLD_RESUME) &&
        (briefId === undefined || card.brief_id === briefId),
    )
    .sort((a, b) => b.created_at_ms - a.created_at_ms)[0];
}

/** The newest open Stage 4 sign-off or finalize-recovery card of `briefId`. */
function signOffCardFor(state: PanelState, briefId: string | undefined): AttentionCard | undefined {
  return selectOpenCards(state)
    .filter(
      (card) =>
        (card.kind === "stage4_sign_off" ||
          card.options.some(
            (option) =>
              option.option_id === CARD_OPTION_ACCEPT_AND_MERGE ||
              option.option_id === CARD_OPTION_ACCEPT_AND_TAG,
          )) &&
        (briefId === undefined || card.brief_id === briefId),
    )
    .sort((a, b) => b.created_at_ms - a.created_at_ms)[0];
}
