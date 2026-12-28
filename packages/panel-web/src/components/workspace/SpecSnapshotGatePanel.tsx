import {
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  FileText,
  GitCommitHorizontal,
  Maximize2,
  Minimize2,
  RotateCcw,
} from "lucide-react";
import { useId, useRef, useState } from "react";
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
import { MarkdownContent, UnifiedDiffView } from "../markdown";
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
  /** When the brief is archived, keep the decision dock rendered as disabled and dimmed. */
  archived?: boolean;
}

function prefersReducedMotion(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
    return false;
  }
  return window.matchMedia("(prefers-reduced-motion: reduce)").matches;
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
  archived = false,
}: SpecSnapshotGatePanelProps): ReactElement {
  const { t } = useTranslation();
  const feedbackId = useId();
  const [expandedTickets, setExpandedTickets] = useState<Record<string, boolean>>({});
  const [showReturnForm, setShowReturnForm] = useState(false);
  const [feedback, setFeedback] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [dockMinimized, setDockMinimized] = useState(false);

  const specSectionRef = useRef<HTMLDivElement | null>(null);
  const ticketsSectionRef = useRef<HTMLDivElement | null>(null);
  const diffSectionRef = useRef<HTMLDivElement | null>(null);
  const historySectionRef = useRef<HTMLDetailsElement | null>(null);

  const trimmedFeedback = feedback.trim();
  const isReadOnly = readOnly || archived;
  const canDecide = !isReadOnly && gate !== null;
  const showDecisionDock = canDecide || archived;
  const allTicketsExpanded =
    snapshot.tickets.length > 0 && snapshot.tickets.every((tk) => Boolean(expandedTickets[tk.number]));

  function toggleTicket(number: string): void {
    setExpandedTickets((prev) => ({ ...prev, [number]: !prev[number] }));
  }

  function toggleAllTickets(): void {
    const nextValue = !allTicketsExpanded;
    const next: Record<string, boolean> = {};
    for (const tk of snapshot.tickets) {
      next[tk.number] = nextValue;
    }
    setExpandedTickets(next);
  }

  function scrollToSection(el: HTMLElement | null): void {
    el?.scrollIntoView?.({
      block: "start",
      behavior: prefersReducedMotion() ? "auto" : "smooth",
    });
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
    <div
      className={`space-y-5 ${showDecisionDock ? "pb-48 md:pb-40" : ""}`}
      data-testid="spec-snapshot-gate-panel"
    >
      {/* Sticky section jump nav */}
      <nav
        aria-label={t("spec.stage2.specSnapshotGate.jumpNavLabel")}
        data-testid="snapshot-jump-nav"
        className="sticky top-14 z-20 flex flex-wrap items-center gap-1.5 rounded-lg border border-border-subtle bg-panel/95 backdrop-blur px-3 py-2 shadow-[var(--shadow-card)]"
      >
        <span className="text-xs font-medium text-ink-muted mr-1">
          {t("spec.stage2.specSnapshotGate.jumpNavLabel")}:
        </span>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={() => scrollToSection(specSectionRef.current)}
        >
          {t("spec.stage2.specSnapshotGate.jumpSpec")}
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={() => scrollToSection(ticketsSectionRef.current)}
        >
          {t("spec.stage2.specSnapshotGate.jumpTickets", { count: snapshot.tickets.length })}
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={() => scrollToSection(diffSectionRef.current)}
        >
          {t("spec.stage2.specSnapshotGate.jumpDomainDiff")}
        </Button>
        {chatTurns.length > 0 && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={() => scrollToSection(historySectionRef.current)}
          >
            {t("spec.stage2.specSnapshotGate.jumpChatHistory", { count: chatTurns.length })}
          </Button>
        )}
      </nav>

      {/* 1. Spec Markdown */}
      <div ref={specSectionRef} className="scroll-mt-28">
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
            className="rounded-md border border-border-subtle bg-canvas p-4"
            data-testid="snapshot-spec-markdown"
          >
            <MarkdownContent content={snapshot.spec_markdown} />
          </div>
        </Card>
      </div>

      {/* 2. Tickets list */}
      <div ref={ticketsSectionRef} className="scroll-mt-28">
        <Card className="space-y-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="text-base font-semibold text-ink m-0">
              {t("spec.stage2.specSnapshotGate.ticketsTitle", { count: snapshot.tickets.length })}
            </h3>
            {snapshot.tickets.length > 0 && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                data-testid="snapshot-tickets-toggle-all"
                onClick={toggleAllTickets}
              >
                {allTicketsExpanded
                  ? t("spec.stage2.specSnapshotGate.collapseAllTickets")
                  : t("spec.stage2.specSnapshotGate.expandAllTickets")}
              </Button>
            )}
          </div>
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
                      <div className="border-t border-border-subtle px-3 py-3 bg-canvas/70">
                        <MarkdownContent content={ticket.markdown} />
                      </div>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </Card>
      </div>

      {/* 3. Committed Domain Doc Diff */}
      <div ref={diffSectionRef} className="scroll-mt-28">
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
            <details open className="rounded-md border border-border-subtle bg-canvas p-2.5">
              <summary className="cursor-pointer text-xs font-medium text-ink-secondary">
                {snapshot.domain_doc_commit_sha ?? "GLOSSARY.md / docs/adr/"}
              </summary>
              <div className="mt-2">
                <UnifiedDiffView
                  diff={snapshot.domain_doc_diff ?? ""}
                  testId="snapshot-unified-diff"
                />
              </div>
            </details>
          )}
        </Card>
      </div>

      {/* Collapsible Full Grill History */}
      {chatTurns.length > 0 && (
        <details
          ref={historySectionRef}
          className="scroll-mt-28 rounded-md border border-border-subtle bg-panel p-3"
        >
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
                <MarkdownContent compact content={turn.content} />
              </li>
            ))}
          </ol>
        </details>
      )}

      {/* Floating Bottom Decision Dock */}
      {showDecisionDock && (
        <div
          className="fixed inset-x-0 bottom-[calc(56px+env(safe-area-inset-bottom))] md:bottom-4 z-30 pointer-events-none px-3 sm:px-6"
          data-testid="snapshot-decision-bar"
        >
          <div className="mx-auto max-w-4xl pointer-events-auto">
            {dockMinimized ? (
              <div className="flex items-center justify-between gap-2 rounded-full border border-border-strong bg-panel px-4 py-2 shadow-[var(--shadow-elevated)]">
                <span className="text-xs font-medium text-ink-secondary">
                  {t("spec.stage2.specSnapshotGate.specTitle")}
                </span>
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  data-testid="snapshot-decision-dock-toggle"
                  onClick={() => setDockMinimized(false)}
                >
                  <Maximize2 className="size-3.5" aria-hidden="true" />
                  <span>{t("spec.stage2.specSnapshotGate.expandDecisionDock")}</span>
                </Button>
              </div>
            ) : (
              <Card
                aria-disabled={archived || undefined}
                className={`space-y-3 border-border-strong shadow-[var(--shadow-elevated)]${
                  archived ? " opacity-50 cursor-not-allowed" : ""
                }`}
              >
                {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}

                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      type="button"
                      variant="primary"
                      disabled={!canDecide || busy !== null}
                      aria-disabled={!canDecide || busy !== null || undefined}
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
                      disabled={!canDecide || busy !== null}
                      aria-disabled={!canDecide || busy !== null || undefined}
                      data-testid="toggle-return-to-grill-btn"
                      onClick={() => setShowReturnForm((v) => !v)}
                    >
                      <RotateCcw className="size-4" aria-hidden="true" />
                      <span>{t("spec.stage2.specSnapshotGate.returnToGrill")}</span>
                    </Button>
                  </div>

                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    aria-label={t("spec.stage2.specSnapshotGate.minimizeDecisionDock")}
                    data-testid="snapshot-decision-dock-toggle"
                    onClick={() => setDockMinimized(true)}
                  >
                    <Minimize2 className="size-3.5" aria-hidden="true" />
                  </Button>
                </div>

                {showReturnForm && (
                  <div
                    className="space-y-2 pt-2 border-t border-border-subtle"
                    data-testid="return-to-grill-form"
                  >
                    <label htmlFor={feedbackId} className="block text-sm font-medium text-ink">
                      {t("spec.stage2.specSnapshotGate.feedbackLabel")}
                    </label>
                    <textarea
                      id={feedbackId}
                      rows={3}
                      value={feedback}
                      disabled={!canDecide || busy !== null}
                      aria-disabled={!canDecide || busy !== null || undefined}
                      onChange={(event) => setFeedback(event.target.value)}
                      placeholder={t("spec.stage2.specSnapshotGate.feedbackPlaceholder")}
                      data-testid="return-to-grill-input"
                      className={`${INPUT_CLASS} [field-sizing:content] min-h-[4rem] max-h-40 disabled:opacity-50 disabled:cursor-not-allowed`}
                    />
                    <Button
                      type="button"
                      variant="danger"
                      disabled={!canDecide || busy !== null || trimmedFeedback === ""}
                      aria-disabled={!canDecide || busy !== null || trimmedFeedback === "" || undefined}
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
        </div>
      )}
    </div>
  );
}
