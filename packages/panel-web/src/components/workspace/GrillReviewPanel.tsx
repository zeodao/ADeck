import { CheckCircle2, RotateCcw, Send } from "lucide-react";
import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { buildQuestionAnswers, type PanelClient } from "../../api/client";
import type { AttentionCard, Stage2SubState } from "../../api/client";
import {
  CARD_OPTION_CONTINUE_GRILL,
  CARD_OPTION_FINISH_GRILL,
  type BriefSummary,
  type RoundResponse,
} from "../../api/hub_rest";
import { messageOf } from "../../lib/format";
import { DomainDocDraftPanel, GrillLedgerPanel, OpenQuestionPicker } from "../spec";
import { AlertBanner, Button, Card } from "../ui";
import { focusFirstUnansweredQuestion, type StageTwoTransition } from "./ReportPanel";

const INPUT_CLASS =
  "w-full rounded-lg border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

export interface GrillReviewPanelProps {
  client: PanelClient;
  brief: BriefSummary;
  round: RoundResponse | null;
  activeRound: number;
  card: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
  readOnly?: boolean;
}

/** Multi-round `/grill-with-docs` Q&A panel before blind MCP / comparison. */
export function GrillReviewPanel({
  client,
  brief,
  round,
  activeRound,
  card,
  onDecided,
  readOnly = false,
}: GrillReviewPanelProps): ReactElement {
  const { t } = useTranslation();
  const questions = round?.grill_questions ?? [];
  const grillRound = round?.grill_round ?? 1;
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setAnswers({});
    setNote("");
  }, [activeRound, grillRound]);

  const unansweredMandatory = questions.filter(
    (question) => question.mandatory && (answers[question.question_id] ?? "").trim() === "",
  );
  const blocker =
    card === null
      ? t("spec.stage2.grill.noOpenCard")
      : unansweredMandatory.length > 0
        ? t("spec.stage2.grill.unanswered", { count: unansweredMandatory.length })
        : null;
  const canProceed = blocker === null;
  const nextSubstate: Stage2SubState = brief.fast_track ? "worker_comparing" : "mcp_solving";

  async function submitGrill(optionId: string, next: Stage2SubState): Promise<void> {
    if (card === null || readOnly) return;
    setBusy(optionId);
    setError(null);
    try {
      await client.resolveCard(card.card_id, {
        chosen_option_id: optionId,
        open_question_answers: buildQuestionAnswers(questions, answers),
        note: note.trim() === "" ? undefined : note.trim(),
      });
      onDecided({ round: activeRound, substate: next });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  return (
    <div className="space-y-5" data-testid="grill-review-panel">
      <Card className="space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-base font-semibold text-ink m-0">
            {t("spec.stage2.grill.title", { grillRound })}
          </h3>
          {blocker !== null ? (
            unansweredMandatory.length > 0 ? (
              <button
                type="button"
                data-testid="grill-gate"
                onClick={() => focusFirstUnansweredQuestion(unansweredMandatory)}
                className="border-0 bg-transparent p-0 text-left text-xs font-medium text-warning hover:underline cursor-pointer"
              >
                {blocker}
              </button>
            ) : (
              <span className="text-xs font-medium text-warning" data-testid="grill-gate">
                {blocker}
              </span>
            )
          ) : (
            <span className="inline-flex items-center gap-1.5 text-xs font-medium text-success">
              <CheckCircle2 className="size-3.5" strokeWidth={2} aria-hidden="true" />
              <span>{t("spec.stage2.grill.readyProceed")}</span>
            </span>
          )}
        </div>
        {card?.question && (
          <p className="text-sm text-ink-secondary leading-relaxed m-0 pt-1 border-t border-border-subtle">
            {card.question}
          </p>
        )}
      </Card>

      {questions.length > 0 && (
        <OpenQuestionPicker
          questions={questions}
          answers={answers}
          readOnly={readOnly}
          onAnswer={(questionId, answer) =>
            setAnswers((current) => ({ ...current, [questionId]: answer }))
          }
        />
      )}

      <DomainDocDraftPanel draft={round?.domain_doc_draft ?? null} />

      <GrillLedgerPanel ledger={round?.grill_ledger ?? null} defaultOpen />

      {!readOnly && (
        <Card className="space-y-3">
          <div className="space-y-1">
            <label htmlFor="stage2-grill-note" className="block text-xs font-medium text-ink-secondary">
              {t("spec.stage2.grill.noteLabel")}
            </label>
            <textarea
              id="stage2-grill-note"
              rows={2}
              placeholder={t("spec.stage2.grill.notePlaceholder")}
              value={note}
              onChange={(event) => setNote(event.target.value)}
              className={`${INPUT_CLASS} resize-y`}
            />
          </div>

          <div className="flex flex-wrap items-center justify-end gap-2">
            <Button
              variant="secondary"
              disabled={card === null || busy !== null}
              onClick={() => void submitGrill(CARD_OPTION_CONTINUE_GRILL, "worker_exploring")}
            >
              <RotateCcw className="size-4" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("spec.stage2.grill.continueButton")}</span>
            </Button>
            <Button
              variant="primary"
              disabled={!canProceed || busy !== null}
              onClick={() => {
                if (unansweredMandatory.length > 0) {
                  focusFirstUnansweredQuestion(unansweredMandatory);
                  return;
                }
                void submitGrill(CARD_OPTION_FINISH_GRILL, nextSubstate);
              }}
            >
              <Send className="size-4" strokeWidth={1.75} aria-hidden="true" />
              <span>
                {brief.fast_track
                  ? t("spec.stage2.grill.finishFastTrackButton")
                  : t("spec.stage2.grill.finishButton")}
              </span>
            </Button>
          </div>

          {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
        </Card>
      )}
    </div>
  );
}
