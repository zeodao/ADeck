import { CheckCircle2, HelpCircle } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { OpenQuestion } from "../../api/client";
import { Badge, Card } from "../ui";

export interface OpenQuestionPickerProps {
  questions: OpenQuestion[];
  answers: Record<string, string>;
  onAnswer: (questionId: string, answer: string) => void;
}

/**
 * Clickable card-style radio groups for `ComparisonReport.open_questions`.
 * Preserves semantic `<fieldset>` + `<legend>` and mandatory vs optional freeze gating.
 */
export function OpenQuestionPicker({
  questions,
  answers,
  onAnswer,
}: OpenQuestionPickerProps): ReactElement | null {
  const { t } = useTranslation();
  if (questions.length === 0) return null;

  const hasMandatory = questions.some((question) => question.mandatory);
  const hasOptional = questions.some((question) => !question.mandatory);

  return (
    <Card className="space-y-4">
      <div className="space-y-1">
        <div className="flex items-center gap-2">
          <HelpCircle className="size-4 text-info" strokeWidth={1.75} aria-hidden="true" />
          <h3 className="text-sm font-semibold text-ink m-0">
            {t("spec.stage2.openQuestions.heading")}
          </h3>
          <Badge tone="info" mono>
            {questions.length}
          </Badge>
        </div>
        <p className="text-xs text-ink-secondary m-0">
          {hasMandatory && hasOptional
            ? t("spec.stage2.openQuestions.hintMixed")
            : hasMandatory
              ? t("spec.stage2.openQuestions.hintRequired")
              : t("spec.stage2.openQuestions.hintOptional")}
        </p>
      </div>

      <div className="space-y-3">
        {questions.map((question) => {
          const answered = answers[question.question_id] !== undefined;
          return (
            <fieldset
              key={question.question_id}
              className={`rounded-[10px] border p-3.5 space-y-2.5 m-0 transition-colors ${
                answered
                  ? "border-success-border bg-success-bg/35"
                  : question.mandatory
                    ? "border-warning-border bg-subtle/60"
                    : "border-border-subtle bg-subtle/50"
              }`}
            >
              <legend className="px-1 text-sm font-semibold text-ink flex flex-wrap items-center gap-1.5">
                <span>{question.question}</span>
                {question.mandatory ? (
                  <span className="mandatory text-xs font-medium text-warning">
                    {" "}
                    ({t("common.required")})
                  </span>
                ) : (
                  <span className="optional text-xs font-medium text-ink-muted">
                    {" "}
                    ({t("common.optional")})
                  </span>
                )}
                {answered && (
                  <Badge tone="success" className="ml-1">
                    <CheckCircle2 className="size-3" strokeWidth={2} aria-hidden="true" />
                    <span>{t("spec.stage2.openQuestions.answered")}</span>
                  </Badge>
                )}
              </legend>

              <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                {question.options.map((option) => {
                  const checked = answers[question.question_id] === option;
                  return (
                    <label
                      key={option}
                      className={`flex items-center gap-2.5 rounded-[8px] border px-3 py-2.5 text-sm cursor-pointer transition-colors ${
                        checked
                          ? "border-accent bg-accent-soft text-ink font-medium"
                          : "border-border-subtle bg-panel text-ink-secondary hover:border-border-strong hover:text-ink"
                      }`}
                    >
                      <input
                        type="radio"
                        name={question.question_id}
                        value={option}
                        checked={checked}
                        onChange={() => onAnswer(question.question_id, option)}
                        className="size-4 accent-accent shrink-0"
                      />
                      <span>{option}</span>
                    </label>
                  );
                })}
              </div>
            </fieldset>
          );
        })}
      </div>
    </Card>
  );
}
