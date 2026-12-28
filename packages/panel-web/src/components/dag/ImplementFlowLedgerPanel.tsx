import { Activity, GitBranch, OctagonX, Send, Terminal } from "lucide-react";
import type { TFunction } from "i18next";
import { useEffect, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type {
  AcceptanceGateStatus,
  AgentHeartbeatEvent,
  ImplementFlowLedgerSnapshot,
  ImplementFlowRunState,
  PanelClient,
  WorkflowStage,
} from "../../api/client";
import { messageOf } from "../../lib/format";
import { MarkdownContent } from "../markdown";
import { AcceptanceGuideCard } from "./AcceptanceGuideCard";
import {
  AlertBanner,
  Badge,
  Button,
  Card,
  ConfirmDialog,
  StatusDot,
  type StatusDotTone,
} from "../ui";

export interface ImplementFlowLedgerPanelProps {
  ledger: ImplementFlowLedgerSnapshot | undefined;
  sessions: AgentHeartbeatEvent[];
  client: PanelClient | undefined;
  stage?: WorkflowStage | undefined;
  briefId?: string | undefined;
  onOpenAccept?: (() => void) | undefined;
  readOnly?: boolean;
}

function acceptanceGateMessage(gate: AcceptanceGateStatus, t: TFunction): string {
  if (gate.phase === "repairing") {
    return t("dag.implementFlow.acceptanceGate.repairing", {
      attempt: gate.repair_attempt,
      max: gate.max_repair_attempts,
    });
  }
  if (gate.repair_attempt > 0) {
    return t("dag.implementFlow.acceptanceGate.checkingRecheck", {
      attempt: gate.repair_attempt,
      max: gate.max_repair_attempts,
    });
  }
  return t("dag.implementFlow.acceptanceGate.checkingInitial");
}

function ledgerStateTone(state: ImplementFlowRunState): StatusDotTone {
  switch (state) {
    case "running":
      return "info";
    case "paused":
      return "warning";
    case "complete":
      return "success";
    case "failed":
      return "danger";
  }
}

/**
 * Stage 3 `/pi-matt-implement-flow` live ledger snapshot (`state`, `final_review_status`,
 * per-ticket rows, `active_summary`, `notes_excerpt`) alongside live session controls
 * (`InjectFeedback`, `AbortSession`).
 */
export function ImplementFlowLedgerPanel({
  ledger,
  sessions,
  client,
  stage,
  briefId,
  onOpenAccept,
  readOnly = false,
}: ImplementFlowLedgerPanelProps): ReactElement | null {
  const { t } = useTranslation();
  const [selectedSessionId, setSelectedSessionId] = useState<string>(
    () => sessions[0]?.session_id ?? "",
  );
  const [feedback, setFeedback] = useState("");
  const [sendingFeedback, setSendingFeedback] = useState(false);
  const [aborting, setAborting] = useState(false);
  const [confirmingAbort, setConfirmingAbort] = useState(false);
  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (sessions.length === 0) {
      setSelectedSessionId("");
      return;
    }
    if (!sessions.some((s) => s.session_id === selectedSessionId)) {
      setSelectedSessionId(sessions[0]?.session_id ?? "");
    }
  }, [sessions, selectedSessionId]);

  if (ledger === undefined && sessions.length === 0) return null;

  const activeSessionId = selectedSessionId || sessions[0]?.session_id || "";
  const hasSessionControls = client !== undefined && activeSessionId !== "";
  const acceptanceGate =
    (stage === undefined || stage === "implement") ? ledger?.acceptance_gate ?? null : null;
  const acceptanceGuide = (ledger?.acceptance_guide_excerpt ?? "").trim();
  const guideDefaultOpen = stage === "implement" && ledger?.state === "complete";
  const guideAcceptLink = stage === "accept" ? onOpenAccept : undefined;

  async function sendFeedback(): Promise<void> {
    if (client === undefined || activeSessionId === "") return;
    const trimmed = feedback.trim();
    if (trimmed === "") return;
    setSendingFeedback(true);
    setStatusMessage(null);
    setError(null);
    try {
      await client.injectSessionFeedback(activeSessionId, trimmed);
      setFeedback("");
      setStatusMessage(t("fleet.feedbackSent", { sessionId: activeSessionId }));
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setSendingFeedback(false);
    }
  }

  async function abortSession(): Promise<void> {
    if (client === undefined || activeSessionId === "") return;
    setAborting(true);
    setStatusMessage(null);
    setError(null);
    try {
      await client.abortSession(activeSessionId);
      setConfirmingAbort(false);
      setStatusMessage(t("fleet.abortRequested", { sessionId: activeSessionId }));
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setAborting(false);
    }
  }

  return (
    <Card className="space-y-4" data-testid="implement-flow-ledger">
      {acceptanceGate !== null && (
        <div
          role="status"
          aria-live="polite"
          data-testid="acceptance-gate-banner"
          className={`rounded-md border border-l-4 px-3.5 py-2.5 text-sm font-medium ${
            acceptanceGate.phase === "repairing"
              ? "border-warning-border border-l-warning bg-warning-bg text-ink"
              : "border-info-border border-l-info bg-info-bg text-ink"
          }`}
        >
          {acceptanceGateMessage(acceptanceGate, t)}
        </div>
      )}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <Activity className="size-4 text-accent shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <h3 className="text-sm font-semibold text-ink m-0">
            {t("dag.implementFlow.heading")}
          </h3>
          {ledger !== undefined && (
            <>
              <Badge tone={ledgerStateTone(ledger.state)} data-testid="implement-flow-state">
                <StatusDot
                  tone={ledgerStateTone(ledger.state)}
                  pulse={ledger.state === "running"}
                />
                <span>{t(`dag.implementFlow.state.${ledger.state}`)}</span>
              </Badge>
              {ledger.final_review_status != null && ledger.final_review_status.trim() !== "" && (
                <Badge tone="neutral" mono data-testid="implement-flow-final-review">
                  {t("dag.implementFlow.finalReview")}: {ledger.final_review_status}
                </Badge>
              )}
            </>
          )}
        </div>

        {ledger !== undefined && ledger.integration_branch.trim() !== "" && (
          <span className="inline-flex items-center gap-1.5 text-xs text-ink-secondary">
            <GitBranch className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
            <code className="font-mono-tabular text-ink">{ledger.integration_branch}</code>
          </span>
        )}
      </div>

      {ledger?.active_summary != null && ledger.active_summary.trim() !== "" && (
        <div data-testid="implement-flow-active-summary">
          <MarkdownContent compact content={ledger.active_summary} />
        </div>
      )}

      {ledger?.notes_excerpt != null && ledger.notes_excerpt.trim() !== "" && (
        <div className="space-y-1">
          <div className="flex items-center gap-1.5 text-xs font-medium text-ink-secondary">
            <Terminal className="size-3.5 text-warning" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("dag.implementFlow.notesHeading")}</span>
          </div>
          <div
            data-testid="implement-flow-notes"
            className="max-h-52 overflow-y-auto rounded-sm border border-border-subtle bg-subtle/60 p-2.5"
          >
            <MarkdownContent compact content={ledger.notes_excerpt} />
          </div>
        </div>
      )}

      {ledger !== undefined && acceptanceGuide !== "" && (
        <AcceptanceGuideCard
          key={`${briefId ?? "unknown"}-${guideDefaultOpen}`}
          content={acceptanceGuide}
          briefId={briefId ?? "unknown"}
          headKey={ledger.integration_branch}
          defaultOpen={guideDefaultOpen}
          testId="implement-flow-acceptance-guide"
          acceptLink={guideAcceptLink}
        />
      )}

      {ledger?.tickets && ledger.tickets.length > 0 && (
        <div className="overflow-x-auto rounded-md border border-border-subtle">
          <table
            className="w-full border-collapse text-left text-xs"
            data-testid="implement-flow-tickets"
          >
            <thead>
              <tr className="border-b border-border-subtle bg-elevated text-ink-secondary">
                <th scope="col" className="px-3 py-2 font-semibold">
                  {t("dag.implementFlow.colTicket")}
                </th>
                <th scope="col" className="px-3 py-2 font-semibold">
                  {t("dag.implementFlow.colWave")}
                </th>
                <th scope="col" className="px-3 py-2 font-semibold">
                  {t("dag.implementFlow.colStatus")}
                </th>
                <th scope="col" className="px-3 py-2 font-semibold">
                  {t("dag.implementFlow.colReviewer")}
                </th>
                <th scope="col" className="px-3 py-2 font-semibold">
                  {t("dag.implementFlow.colNote")}
                </th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border-subtle">
              {ledger.tickets.map((row) => (
                <tr key={row.ticket_id} className="hover:bg-subtle/60">
                  <td className="px-3 py-2">
                    <span className="font-mono-tabular font-semibold text-ink">
                      {row.ticket_id}
                    </span>
                    {row.title != null && row.title.trim() !== "" && (
                      <span className="ml-1.5 text-ink-secondary">{row.title}</span>
                    )}
                  </td>
                  <td className="font-mono-tabular px-3 py-2 text-ink-secondary">
                    {row.wave != null ? `W${row.wave}` : t("common.noneDash")}
                  </td>
                  <td className="px-3 py-2">
                    <Badge tone="neutral" mono>
                      {row.status}
                    </Badge>
                  </td>
                  <td className="px-3 py-2">
                    {row.reviewer_verdict != null && row.reviewer_verdict.trim() !== "" ? (
                      <Badge
                        tone={
                          row.reviewer_verdict.toLowerCase().includes("pass") ||
                          row.reviewer_verdict.toLowerCase().includes("approv")
                            ? "success"
                            : "warning"
                        }
                        mono
                      >
                        {row.reviewer_verdict}
                      </Badge>
                    ) : (
                      t("common.noneDash")
                    )}
                  </td>
                  <td className="px-3 py-2 text-ink-secondary">
                    {row.note != null && row.note.trim() !== "" ? row.note : t("common.noneDash")}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {hasSessionControls && (
        <div
          className={`border-t border-border-subtle pt-3 space-y-2.5${readOnly ? " opacity-60" : ""}`}
          data-testid="implement-flow-session-controls"
          aria-disabled={readOnly || undefined}
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-xs font-semibold text-ink-secondary">
              {t("dag.implementFlow.sessionControlsHeading")}
            </span>
            {sessions.length > 1 ? (
              <select
                aria-label={t("dag.implementFlow.sessionSelectAria")}
                value={activeSessionId}
                disabled={readOnly || sendingFeedback || aborting}
                onChange={(event) => setSelectedSessionId(event.target.value)}
                className="font-mono-tabular rounded-sm border border-border-subtle bg-canvas px-2.5 py-1 text-xs text-ink disabled:cursor-not-allowed disabled:opacity-60"
              >
                {sessions.map((session) => (
                  <option key={session.session_id} value={session.session_id}>
                    {session.session_id} ({session.state})
                  </option>
                ))}
              </select>
            ) : (
              <Badge tone="neutral" mono>
                {activeSessionId}
              </Badge>
            )}
          </div>

          <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
            <input
              type="text"
              aria-label={t("fleet.feedbackFor", { sessionId: activeSessionId })}
              placeholder={t("dag.implementFlow.feedbackPlaceholder")}
              value={feedback}
              disabled={readOnly || sendingFeedback || aborting}
              onChange={(event) => setFeedback(event.target.value)}
              className="flex-1 rounded-sm border border-border-subtle bg-canvas px-3 py-1.5 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60"
            />
            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                variant="secondary"
                size="sm"
                disabled={readOnly || sendingFeedback || aborting || feedback.trim() === ""}
                onClick={() => void sendFeedback()}
              >
                <Send className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>
                  {sendingFeedback ? t("fleet.sendingFeedback") : t("fleet.injectFeedback")}
                </span>
              </Button>
              <Button
                type="button"
                variant="danger"
                size="sm"
                disabled={readOnly || sendingFeedback || aborting}
                onClick={() => {
                  setConfirmingAbort(true);
                  setError(null);
                }}
              >
                <OctagonX className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("fleet.abortSession")}</span>
              </Button>
            </div>
          </div>

          {confirmingAbort && (
            <ConfirmDialog
              open
              title={t("fleet.abortConfirmTitle")}
              description={<span>{t("fleet.abortConfirmPrompt", { sessionId: activeSessionId })}</span>}
              confirmLabel={aborting ? t("fleet.aborting") : t("fleet.confirmAbort")}
              cancelLabel={t("common.cancel")}
              destructive
              busy={aborting}
              onCancel={() => setConfirmingAbort(false)}
              onConfirm={() => void abortSession()}
            />
          )}
        </div>
      )}

      {statusMessage !== null && (
        <AlertBanner tone="success" liveRole="status">
          {statusMessage}
        </AlertBanner>
      )}
      {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
    </Card>
  );
}
