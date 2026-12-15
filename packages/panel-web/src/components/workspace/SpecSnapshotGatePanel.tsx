import { CheckCircle2, ChevronDown, ChevronRight, FileText, GitCommitHorizontal, RotateCcw } from "lucide-react";
import { useId, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AttentionCard, PanelClient } from "../../api/client";
import {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_RETURN_TO_GRILL,
  type Stage2ChatTurn,
  type Stage2SpecSnapshot,
} from "../../api/hub_rest";
import { messageOf } from "../../lib/format";
import { navigate } from "../../lib/router";
import { AlertBanner, Badge, Button, Card } from "../ui";
import type { StageTwoTransition } from "./ReportPanel";

const INPUT_CLASS =
  "w-full rounded-lg border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

export interface SpecSnapshotGatePanelProps {
  client: PanelClient;
  projectId: string;
  briefId: string;
  snapshot: Stage2SpecSnapshot;
  chatTurns: Stage2ChatTurn[];
  gate: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
  readOnly?: boolean;
}

/** Read-only Stage 2 `WaitDecision` review gate for `Stage2SpecSnapshot` (`ADR-0020` D-S2-3). */
export function SpecSnapshotGatePanel({
  client,
  projectId,
  briefId,
  snapshot,
  chatTurns,
  gate,
  onDecided,
  readOnly = false,
}: SpecSnapshotGatePanelProps): ReactElement {
  const { t } = useTranslation();
  const feedbackId = useId();
  const [expandedTickets, setExpandedTickets] = useState<Record<string, boolean>>({});
  const [showReturnForm, setShowReturnForm] = useState(false);
  const [feedback, setFeedback] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const trimmedFeedback = feedback.trim();
  const canDecide = !readOnly && gate !== null;

  function toggleTicket(number: string): void {
    setExpandedTickets((prev) => ({ ...prev, [number]: !prev[number] }));
  }

  async function approveAndFreeze(): Promise<void> {
    if (!canDecide || gate === null) return;
    setBusy(CARD_OPTION_APPROVE_AND_FREEZE);
    setError(null);
    try {
      await client.resolveCard(gate.card_id, {
        chosen_option_id: CARD_OPTION_APPROVE_AND_FREEZE,
      });
      onDecided({ round: snapshot.proposal_round, substate: "spec_frozen" });
      navigate({
        kind: "brief-workspace",
        projectId,
        briefId,
        stage: "implement",
        round: null,
      });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  async function returnToGrill(): Promise<void> {
    if (!canDecide || gate === null || trimmedFeedback === "") return;
    setBusy(CARD_OPTION_RETURN_TO_GRILL);
    setError(null);
    try {
      await client.resolveCard(gate.card_id, {
        chosen_option_id: CARD_OPTION_RETURN_TO_GRILL,
        note: trimmedFeedback,
      });
      setFeedback("");
      setShowReturnForm(false);
      onDecided({ round: snapshot.proposal_round, substate: "worker_exploring" });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  return (
    <div className="space-y-5" data-testid="spec-snapshot-gate-panel">
      {/* 1. Spec Markdown */}
      <Card className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <FileText className="size-4 text-accent" aria-hidden="true" />
            <h3 className="text-base font-semibold text-ink m-0">
              {t("spec.stage2.specSnapshotGate.specTitle")}
            </h3>
          </div>
          <div className="flex flex-wrap items-center gap-1.5">
            <Badge tone="neutral" mono>
              {snapshot.spec_path}
            </Badge>
            <Badge tone="info" mono>
              {snapshot.integration_branch}
            </Badge>
          </div>
        </div>
        <div
          className="rounded-md border border-border-subtle bg-canvas p-4 text-sm text-ink leading-relaxed whitespace-pre-wrap break-words"
          data-testid="snapshot-spec-markdown"
        >
          {snapshot.spec_markdown}
        </div>
      </Card>

      {/* 2. Tickets list */}
      <Card className="space-y-3">
        <h3 className="text-base font-semibold text-ink m-0">
          {t("spec.stage2.specSnapshotGate.ticketsTitle", { count: snapshot.tickets.length })}
        </h3>
        {snapshot.tickets.length === 0 ? (
          <p className="text-sm text-ink-muted m-0">
            {t("spec.stage2.specSnapshotGate.noTickets")}
          </p>
        ) : (
          <ul className="m-0 p-0 list-none space-y-2" data-testid="snapshot-tickets-list">
            {snapshot.tickets.map((ticket) => {
              const isOpen = Boolean(expandedTickets[ticket.number]);
              return (
                <li
                  key={ticket.number}
                  className="rounded-md border border-border-subtle bg-elevated/50"
                  data-testid={`snapshot-ticket-${ticket.number}`}
                >
                  <button
                    type="button"
                    aria-expanded={isOpen}
                    onClick={() => toggleTicket(ticket.number)}
                    className="w-full flex flex-wrap items-center justify-between gap-2 px-3 py-2.5 text-left bg-transparent border-0 cursor-pointer hover:bg-subtle/60"
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      {isOpen ? (
                        <ChevronDown className="size-4 text-ink-muted" aria-hidden="true" />
                      ) : (
                        <ChevronRight className="size-4 text-ink-muted" aria-hidden="true" />
                      )}
                      <Badge tone="accent" mono>
                        #{ticket.number}
                      </Badge>
                      <span className="text-sm font-medium text-ink">{ticket.title}</span>
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5">
                      {(ticket.blocked_by ?? []).length > 0 && (
                        <Badge tone="warning" mono>
                          {t("spec.stage2.specSnapshotGate.blockedBy", {
                            deps: (ticket.blocked_by ?? []).join(", "),
                          })}
                        </Badge>
                      )}
                      <Badge tone="neutral" mono>
                        {ticket.status}
                      </Badge>
                    </div>
                  </button>
                  {isOpen && (
                    <div className="border-t border-border-subtle px-3 py-3 text-sm text-ink-secondary whitespace-pre-wrap break-words bg-canvas/70">
                      {ticket.markdown}
                    </div>
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </Card>

      {/* 3. Committed Domain Doc Diff */}
      <Card className="space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <GitCommitHorizontal className="size-4 text-ink-muted" aria-hidden="true" />
            <h3 className="text-base font-semibold text-ink m-0">
              {t("spec.stage2.specSnapshotGate.domainDocsTitle")}
            </h3>
          </div>
          {snapshot.domain_doc_commit_sha && (
            <Badge tone="success" mono data-testid="snapshot-domain-commit-sha">
              {snapshot.domain_doc_commit_sha.slice(0, 8)}
            </Badge>
          )}
        </div>
        {(snapshot.domain_doc_diff ?? "").trim() === "" ? (
          <p className="text-sm text-ink-muted m-0">
            {t("spec.stage2.specSnapshotGate.noDomainDocChanges")}
          </p>
        ) : (
          <details className="rounded-md border border-border-subtle bg-canvas p-2.5">
            <summary className="cursor-pointer text-xs font-medium text-ink-secondary">
              {snapshot.domain_doc_commit_sha ?? "GLOSSARY.md / docs/adr/"}
            </summary>
            <pre className="mt-2 overflow-x-auto text-xs font-mono text-ink whitespace-pre-wrap break-words m-0">
              {snapshot.domain_doc_diff}
            </pre>
          </details>
        )}
      </Card>

      {/* Collapsible Full Grill History */}
      {chatTurns.length > 0 && (
        <details className="rounded-md border border-border-subtle bg-panel p-3">
          <summary className="cursor-pointer text-sm font-medium text-ink">
            {t("spec.stage2.specSnapshotGate.chatHistoryTitle", { count: chatTurns.length })}
          </summary>
          <ol className="mt-3 m-0 p-0 list-none space-y-2">
            {chatTurns.map((turn) => (
              <li
                key={`${turn.turn_index}-${turn.role}`}
                className="rounded border border-border-subtle bg-canvas p-2.5 text-xs space-y-1"
              >
                <div className="font-semibold text-ink-secondary">
                  #{turn.turn_index} · {turn.role}
                </div>
                <div className="text-ink whitespace-pre-wrap break-words">{turn.content}</div>
              </li>
            ))}
          </ol>
        </details>
      )}

      {/* Decision Bar */}
      {canDecide && (
        <Card className="space-y-3" data-testid="snapshot-decision-bar">
          {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}

          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant="primary"
              disabled={busy !== null}
              aria-busy={busy === CARD_OPTION_APPROVE_AND_FREEZE}
              data-testid="approve-and-freeze-btn"
              onClick={() => void approveAndFreeze()}
            >
              <CheckCircle2 className="size-4" aria-hidden="true" />
              <span>
                {busy === CARD_OPTION_APPROVE_AND_FREEZE
                  ? t("spec.stage2.specSnapshotGate.approving")
                  : t("spec.stage2.specSnapshotGate.approveAndFreeze")}
              </span>
            </Button>

            <Button
              type="button"
              variant="secondary"
              disabled={busy !== null}
              data-testid="toggle-return-to-grill-btn"
              onClick={() => setShowReturnForm((v) => !v)}
            >
              <RotateCcw className="size-4" aria-hidden="true" />
              <span>{t("spec.stage2.specSnapshotGate.returnToGrill")}</span>
            </Button>
          </div>

          {showReturnForm && (
            <div className="space-y-2 pt-2 border-t border-border-subtle" data-testid="return-to-grill-form">
              <label htmlFor={feedbackId} className="block text-sm font-medium text-ink">
                {t("spec.stage2.specSnapshotGate.feedbackLabel")}
              </label>
              <textarea
                id={feedbackId}
                rows={3}
                value={feedback}
                disabled={busy !== null}
                onChange={(event) => setFeedback(event.target.value)}
                placeholder={t("spec.stage2.specSnapshotGate.feedbackPlaceholder")}
                data-testid="return-to-grill-input"
                className={INPUT_CLASS}
              />
              <Button
                type="button"
                variant="danger"
                disabled={busy !== null || trimmedFeedback === ""}
                aria-busy={busy === CARD_OPTION_RETURN_TO_GRILL}
                data-testid="submit-return-to-grill-btn"
                onClick={() => void returnToGrill()}
              >
                {busy === CARD_OPTION_RETURN_TO_GRILL
                  ? t("spec.stage2.specSnapshotGate.returning")
                  : t("spec.stage2.specSnapshotGate.submitReturn")}
              </Button>
            </div>
          )}
        </Card>
      )}
    </div>
  );
}
