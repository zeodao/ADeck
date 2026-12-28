import type { TFunction } from "i18next";
import { CheckCircle2, Lock, RotateCcw, Send } from "lucide-react";
import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { buildQuestionAnswers, type PanelClient } from "../../api/client";
import type {
  AttentionCard,
  ComparisonReport,
  OpenQuestion,
  RealityVerdict,
  Stage2SubState,
  TicketDAGDraft,
  TicketDraftItem,
} from "../../api/client";
import {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_REFINE_MCP_SOLUTION,
  CARD_OPTION_REJECT_AND_RE_EXPLORE,
  type ResolveCardRequest,
  type RoundResponse,
} from "../../api/hub_rest";
import { messageOf } from "../../lib/format";
import {
  AdoptedRejectedColumns,
  type DagText,
  DomainDocDraftPanel,
  GrillLedgerPanel,
  OpenQuestionPicker,
  RawProposalsPanel,
  RealityCheckBar,
  SynthesizedSummaryPanel,
  TicketDagEditor,
} from "../spec";
import { AlertBanner, Badge, Button, DisclosureCard } from "../ui";

const INPUT_CLASS =
  "w-full rounded-lg border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

export interface StageTwoTransition {
  round: number;
  substate: Stage2SubState;
}

export interface ReportPanelProps {
  client: PanelClient;
  report: ComparisonReport;
  round: number;
  gate: AttentionCard | null;
  grillLedger?: RoundResponse["grill_ledger"];
  domainDocDraft?: RoundResponse["domain_doc_draft"];
  onDecided: (transition: StageTwoTransition) => void;
  readOnly?: boolean;
  /** When the brief is archived, keep the decision bar rendered as disabled and dimmed. */
  archived?: boolean;
}

export function focusFirstUnansweredQuestion(unanswered: readonly OpenQuestion[]): void {
  const first = unanswered[0];
  if (first === undefined || typeof document === "undefined") return;
  const fieldset = document.querySelector<HTMLElement>(
    `fieldset[data-question-id="${CSS.escape(first.question_id)}"]`,
  );
  if (fieldset === null) return;
  fieldset.scrollIntoView?.({ behavior: "smooth", block: "center" });
  const input = fieldset.querySelector<HTMLElement>("input, textarea");
  input?.focus();
}

/**
 * Stage 2 conclusion-first review of a `ComparisonReport`, ordered per D-BW7:
 * 1. OpenQuestionPicker (if any)
 * 2. RealityCheckBar
 * 3. SynthesizedSummaryPanel (understanding + scope visible, details collapsed)
 * 4. TicketDagEditor (collapsed summary by default; auto-open on validation errors)
 * 5. DomainDocDraftPanel
 * 6. GrillLedgerPanel
 * 7. MCP Adopted/Rejected comparison (collapsed)
 * 8. RawProposalsPanel (DisclosureCard, collapsed)
 * 9. Sticky Decision Bar (hidden when `readOnly`)
 */
export function ReportPanel({
  client,
  report,
  round,
  gate,
  grillLedger,
  domainDocDraft,
  onDecided,
  readOnly = false,
  archived = false,
}: ReportPanelProps): ReactElement {
  const isReadOnly = readOnly || archived;
  const showDecisionBar = !readOnly || archived;
  const { t } = useTranslation();
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const [editablePlan, setEditablePlan] = useState<TicketDAGDraft>(() => report.execution_plan);
  const [dagText, setDagText] = useState<DagText>(() => dagToText(report.execution_plan));
  const [feedback, setFeedback] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const counts = realityCheckCounts(report);

  useEffect(() => {
    setAnswers({});
    setEditablePlan(report.execution_plan);
    setDagText(dagToText(report.execution_plan));
    setFeedback("");
  }, [report]);

  const draft = textToDag(editablePlan, dagText);
  const problems = validateTicketDag(draft, t);
  const unansweredMandatory = report.open_questions.filter(
    (question) => question.mandatory && (answers[question.question_id] ?? "").trim() === "",
  );
  const blocker =
    gate === null
      ? t("spec.stage2.gate.noOpenCard")
      : unansweredMandatory.length > 0
        ? t("spec.stage2.gate.unanswered", { count: unansweredMandatory.length })
        : (problems[0] ?? null);
  const canApprove = !isReadOnly && blocker === null;

  async function decide(
    optionId: string,
    body: Omit<ResolveCardRequest, "chosen_option_id">,
    transition: StageTwoTransition,
  ): Promise<void> {
    if (gate === null || isReadOnly) return;
    setBusy(optionId);
    setError(null);
    try {
      await client.resolveCard(gate.card_id, { chosen_option_id: optionId, ...body });
      onDecided(transition);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  const cannotDecide = isReadOnly || gate === null || busy !== null;
  const canRefineMcp =
    !report.fast_track &&
    !report.degraded_single_proposal &&
    report.mcp_proposal != null &&
    (gate === null ||
      gate.options.some((option) => option.option_id === CARD_OPTION_REFINE_MCP_SOLUTION));

  return (
    <div className="space-y-5" data-testid="report-panel">
      {/* 1. Open Questions */}
      {report.open_questions.length > 0 && (
        <OpenQuestionPicker
          questions={report.open_questions}
          answers={answers}
          readOnly={isReadOnly}
          onAnswer={(questionId, answer) =>
            setAnswers((current) => ({ ...current, [questionId]: answer }))
          }
        />
      )}

      {/* 2. Reality Check */}
      <RealityCheckBar report={report} counts={counts} />

      {/* 3. Synthesized Proposal Summary */}
      <SynthesizedSummaryPanel body={report.synthesized_proposal} />

      {/* 4. Ticket DAG Draft (collapsed by default unless errors exist) */}
      <TicketDagEditor
        draft={draft}
        text={dagText}
        onChange={setDagText}
        onAddTicket={addTicket}
        onDeleteTicket={deleteTicket}
        errorCount={problems.length}
        readOnly={isReadOnly}
      />

      {/* 5. Domain Doc Draft */}
      <DomainDocDraftPanel draft={domainDocDraft} />

      {/* 6. Grill Ledger */}
      <GrillLedgerPanel ledger={grillLedger} />

      {/* 7. MCP Adopted / Rejected comparison (collapsed) */}
      <DisclosureCard
        testId="mcp-comparison-disclosure"
        title={t("spec.stage2.mcpComparisonHeading")}
        meta={
          <>
            <Badge tone="success" mono>
              {t("spec.stage2.adoptedBadge", { count: report.adopted_from_mcp.length })}
            </Badge>
            <Badge tone="danger" mono>
              {t("spec.stage2.rejectedBadge", { count: report.rejected_from_mcp.length })}
            </Badge>
          </>
        }
      >
        <AdoptedRejectedColumns report={report} />
      </DisclosureCard>

      {/* 8. Raw Proposals (DisclosureCard) */}
      <RawProposalsPanel report={report} />

      {/* 9. Sticky Decision Bar */}
      {showDecisionBar && (
        <div
          data-testid="sticky-decision-bar"
          aria-disabled={isReadOnly || undefined}
          className={`sticky bottom-[calc(58px+env(safe-area-inset-bottom))] md:bottom-3 z-20 rounded-xl border border-border-strong bg-panel/95 p-3 shadow-[var(--shadow-elevated)] backdrop-blur-md space-y-2.5${
            isReadOnly ? " opacity-50 cursor-not-allowed" : ""
          }`}
        >
          <div className="flex flex-col gap-2 lg:flex-row lg:items-center lg:justify-between">
            <div className="space-y-0.5">
              <h3 className="text-sm font-semibold text-ink m-0">
                {t("spec.stage2.decision.heading")}
              </h3>
              {blocker !== null ? (
                unansweredMandatory.length > 0 && !isReadOnly ? (
                  <button
                    type="button"
                    data-testid="approve-gate"
                    onClick={() => focusFirstUnansweredQuestion(unansweredMandatory)}
                    className="border-0 bg-transparent p-0 text-left text-xs font-medium text-warning hover:underline cursor-pointer"
                  >
                    {blocker}
                  </button>
                ) : (
                  <p className="text-xs font-medium text-warning m-0" data-testid="approve-gate">
                    {blocker}
                  </p>
                )
              ) : (
                <p className="inline-flex items-center gap-1.5 text-xs font-medium text-success m-0">
                  <CheckCircle2 className="size-3.5" strokeWidth={2} aria-hidden="true" />
                  <span>{t("spec.stage2.decision.readyGate")}</span>
                </p>
              )}
            </div>

            <Button
              variant="primary"
              onClick={() => {
                if (unansweredMandatory.length > 0) {
                  focusFirstUnansweredQuestion(unansweredMandatory);
                  return;
                }
                void approve();
              }}
              disabled={!canApprove || busy !== null}
              aria-disabled={!canApprove || busy !== null || undefined}
            >
              <Lock className="size-4" strokeWidth={1.75} aria-hidden="true" />
              <span>
                {busy === CARD_OPTION_APPROVE_AND_FREEZE
                  ? t("spec.stage2.decision.freezing")
                  : t("spec.stage2.decision.approveButton")}
              </span>
            </Button>
          </div>

          <div className="border-t border-border-subtle pt-2.5 space-y-1.5">
            <div className="flex flex-col gap-2 lg:flex-row lg:items-end">
              <div className="flex-1 space-y-1">
                <label
                  htmlFor="stage2-feedback"
                  className="block text-2xs font-medium text-ink-secondary"
                >
                  {t("spec.stage2.decision.feedbackLabel")}
                </label>
                <textarea
                  id="stage2-feedback"
                  name="stage2-feedback"
                  rows={1}
                  disabled={isReadOnly || busy !== null}
                  aria-disabled={isReadOnly || busy !== null || undefined}
                  placeholder={t("spec.stage2.decision.feedbackPlaceholder")}
                  value={feedback}
                  onChange={(event) => setFeedback(event.target.value)}
                  className={`${INPUT_CLASS} min-h-[36px] py-1.5 resize-y disabled:opacity-50 disabled:cursor-not-allowed`}
                />
              </div>

              <div className="flex flex-wrap gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={cannotDecide || feedback.trim() === ""}
                  aria-disabled={cannotDecide || feedback.trim() === "" || undefined}
                  onClick={() =>
                    void decide(
                      CARD_OPTION_REJECT_AND_RE_EXPLORE,
                      { note: feedback.trim() },
                      { round: round + 1, substate: "worker_exploring" },
                    )
                  }
                >
                  <RotateCcw className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                  <span>{t("spec.stage2.decision.rejectButton")}</span>
                </Button>
                {canRefineMcp && (
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={cannotDecide || feedback.trim() === ""}
                    aria-disabled={cannotDecide || feedback.trim() === "" || undefined}
                    onClick={() =>
                      void decide(
                        CARD_OPTION_REFINE_MCP_SOLUTION,
                        { note: feedback.trim() },
                        { round: round + 1, substate: "mcp_solving" },
                      )
                    }
                  >
                    <Send className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                    <span>{t("spec.stage2.decision.refineButton")}</span>
                  </Button>
                )}
              </div>
            </div>
          </div>

          {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
        </div>
      )}
    </div>
  );

  async function approve(): Promise<void> {
    await decide(
      CARD_OPTION_APPROVE_AND_FREEZE,
      {
        open_question_answers: buildQuestionAnswers(report.open_questions, answers),
        ticket_dag: draft,
      },
      { round, substate: "spec_frozen" },
    );
  }

  function addTicket(): void {
    const existingIds = new Set(editablePlan.tickets.map((ticket) => ticket.ticket_id));
    let idx = editablePlan.tickets.length + 1;
    while (existingIds.has(`T-${idx}`)) idx += 1;
    const ticketId = `T-${idx}`;
    const newItem: TicketDraftItem = {
      ticket_id: ticketId,
      title: "",
      objective: "",
      acceptance_criteria: [],
      depends_on: [],
      owned_paths: [],
      shared_readonly_paths: [],
      verify_cmds: [],
    };
    setEditablePlan((current) => ({
      ...current,
      tickets: [...current.tickets, newItem],
    }));
    setDagText((current) => ({
      ...current,
      [ticketId]: {
        title: "",
        objective: "",
        acceptance_criteria: "",
        depends_on: "",
        verify_cmds: "",
        owned_paths: "",
      },
    }));
  }

  function deleteTicket(ticketId: string): void {
    setEditablePlan((current) => ({
      ...current,
      tickets: current.tickets.filter((ticket) => ticket.ticket_id !== ticketId),
    }));
    setDagText((current) => {
      const next = { ...current };
      delete next[ticketId];
      return next;
    });
  }
}

function dagToText(draft: TicketDAGDraft): DagText {
  const text: DagText = {};
  for (const ticket of draft.tickets) {
    text[ticket.ticket_id] = {
      title: ticket.title,
      objective: ticket.objective,
      acceptance_criteria: ticket.acceptance_criteria.join("\n"),
      depends_on: ticket.depends_on.join(", "),
      verify_cmds: ticket.verify_cmds.join("\n"),
      owned_paths: ticket.owned_paths.join("\n"),
    };
  }
  return text;
}

function textToDag(plan: TicketDAGDraft, text: DagText): TicketDAGDraft {
  return {
    ...plan,
    tickets: plan.tickets.map((ticket) => {
      const edited = text[ticket.ticket_id];
      if (edited === undefined) return ticket;
      return {
        ...ticket,
        title: edited.title,
        objective: edited.objective,
        acceptance_criteria: splitLines(edited.acceptance_criteria),
        depends_on: splitDeps(edited.depends_on),
        verify_cmds: splitLines(edited.verify_cmds),
        owned_paths: splitLines(edited.owned_paths),
      };
    }),
  };
}

/** Single unified TicketDAGDraft validator (uses i18n `t` when provided, English defaults otherwise). */
export function validateTicketDag(draft: TicketDAGDraft, t?: TFunction): string[] {
  const problems: string[] = [];
  if (draft.tickets.length === 0) {
    return [t ? t("spec.stage2.validation.noTickets") : "The draft has no tickets."];
  }

  const ids = new Set<string>();
  for (const ticket of draft.tickets) {
    if (ids.has(ticket.ticket_id)) {
      problems.push(
        t
          ? t("spec.stage2.validation.duplicateId", { ticketId: ticket.ticket_id })
          : `${ticket.ticket_id}: duplicate ticket id.`,
      );
    }
    ids.add(ticket.ticket_id);
  }

  for (const ticket of draft.tickets) {
    for (const dependency of ticket.depends_on) {
      if (!ids.has(dependency)) {
        problems.push(
          t
            ? t("spec.stage2.validation.unknownDep", {
                ticketId: ticket.ticket_id,
                dep: dependency,
              })
            : `${ticket.ticket_id}: depends on unknown ticket ${dependency}.`,
        );
      }
    }
    if (ticket.verify_cmds.length === 0 || ticket.verify_cmds.some((cmd) => cmd.trim() === "")) {
      problems.push(
        t
          ? t("spec.stage2.validation.emptyVerify", { ticketId: ticket.ticket_id })
          : `${ticket.ticket_id}: verify_cmds must not be empty.`,
      );
    }
    if (ticket.owned_paths.length === 0 || ticket.owned_paths.some((glob) => glob.trim() === "")) {
      problems.push(
        t
          ? t("spec.stage2.validation.emptyOwned", { ticketId: ticket.ticket_id })
          : `${ticket.ticket_id}: owned_paths must not be empty.`,
      );
    }
  }

  const cycle = findCycle(draft);
  if (cycle !== null) {
    problems.push(
      t
        ? t("spec.stage2.validation.cycle", { cycle })
        : `The draft has a dependency cycle: ${cycle}.`,
    );
  }
  return problems;
}

function findCycle(draft: TicketDAGDraft): string | null {
  const byId = new Map(draft.tickets.map((ticket) => [ticket.ticket_id, ticket]));
  const done = new Set<string>();
  const path: string[] = [];

  function walk(ticketId: string): string | null {
    const at = path.indexOf(ticketId);
    if (at !== -1) return [...path.slice(at), ticketId].join(" → ");
    if (done.has(ticketId)) return null;
    const ticket = byId.get(ticketId);
    if (ticket === undefined) return null;
    path.push(ticketId);
    for (const dependency of ticket.depends_on) {
      const found = walk(dependency);
      if (found !== null) return found;
    }
    path.pop();
    done.add(ticketId);
    return null;
  }

  for (const ticket of draft.tickets) {
    const found = walk(ticket.ticket_id);
    if (found !== null) return found;
  }
  return null;
}

export function realityCheckCounts(report: ComparisonReport): Record<RealityVerdict, number> {
  const counts: Record<RealityVerdict, number> = {
    verified: 0,
    conflict: 0,
    infeasible: 0,
    missing_dep: 0,
  };
  for (const check of report.reality_checks) counts[check.verdict] += 1;
  return counts;
}

function splitLines(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "");
}

function splitDeps(text: string): string[] {
  return text
    .split(/[,\n]/)
    .map((entry) => entry.trim())
    .filter((entry) => entry !== "");
}
