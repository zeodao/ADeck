import { AlertTriangle, CheckCircle2, Loader2, MessageSquareText } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { Stage2SubState } from "../../api/client";
import { AlertBanner, Badge, Button, StatusDot } from "../ui";

export interface Stage2StepperProps {
  substate: Stage2SubState;
  activeRound: number;
  grillRound?: number;
  argumentRound?: number;
  fastTrack: boolean;
  hasComparisonReport: boolean;
  hasSpecSnapshot?: boolean;
  isCancelled: boolean;
  specQueryOpen: boolean;
  onToggleSpecQuery: () => void;
}

type StepKey =
  | "worker_exploring"
  | "wait_grill_answer"
  | "wrapping_up"
  | "mcp_solving"
  | "worker_comparing"
  | "wait_decision"
  | "spec_frozen";

const CONVERSATIONAL_STEPS: readonly StepKey[] = [
  "worker_exploring",
  "wrapping_up",
  "wait_decision",
  "spec_frozen",
];

const LEGACY_STEPS: readonly StepKey[] = [
  "worker_exploring",
  "wait_grill_answer",
  "mcp_solving",
  "worker_comparing",
  "wait_decision",
  "spec_frozen",
];

const STEP_LABEL_KEY: Record<
  StepKey,
  | "workspace.stage2Stepper.steps.worker_exploring"
  | "workspace.stage2Stepper.steps.wait_grill_answer"
  | "workspace.stage2Stepper.steps.wrapping_up"
  | "workspace.stage2Stepper.steps.mcp_solving"
  | "workspace.stage2Stepper.steps.worker_comparing"
  | "workspace.stage2Stepper.steps.wait_decision"
  | "workspace.stage2Stepper.steps.spec_frozen"
> = {
  worker_exploring: "workspace.stage2Stepper.steps.worker_exploring",
  wait_grill_answer: "workspace.stage2Stepper.steps.wait_grill_answer",
  wrapping_up: "workspace.stage2Stepper.steps.wrapping_up",
  mcp_solving: "workspace.stage2Stepper.steps.mcp_solving",
  worker_comparing: "workspace.stage2Stepper.steps.worker_comparing",
  wait_decision: "workspace.stage2Stepper.steps.wait_decision",
  spec_frozen: "workspace.stage2Stepper.steps.spec_frozen",
};

type StepVisualState = "done" | "running" | "waiting_human" | "error" | "pending";

/**
 * Horizontal Stage 2 substate progress stepper replacing the old text-only pill.
 */
export function Stage2Stepper({
  substate,
  activeRound,
  grillRound,
  argumentRound,
  fastTrack,
  hasComparisonReport,
  hasSpecSnapshot = false,
  isCancelled,
  specQueryOpen,
  onToggleSpecQuery,
}: Stage2StepperProps): ReactElement {
  const { t } = useTranslation();
  const isLegacyFlow =
    hasComparisonReport || substate === "mcp_solving" || substate === "worker_comparing";
  const steps = isLegacyFlow
    ? fastTrack
      ? LEGACY_STEPS.filter((step) => step !== "mcp_solving")
      : LEGACY_STEPS
    : CONVERSATIONAL_STEPS;

  const failedStep: StepKey | null =
    substate === "failed_degraded"
      ? isLegacyFlow
        ? fastTrack
          ? "worker_comparing"
          : "mcp_solving"
        : "worker_exploring"
      : null;
  const normalizedSubstate: StepKey =
    !isLegacyFlow && substate === "wait_grill_answer"
      ? "worker_exploring"
      : (substate as StepKey);
  const activeStep: StepKey = failedStep ?? normalizedSubstate;
  const activeIndex = Math.max(0, steps.indexOf(activeStep));

  function stateOf(step: StepKey, index: number): StepVisualState {
    if (failedStep === step) return "error";
    if (index < activeIndex) return "done";
    if (index > activeIndex) return "pending";
    if (step === "spec_frozen") return "done";
    if (
      step === "wait_grill_answer" ||
      step === "wait_decision" ||
      (step === "worker_exploring" && substate === "wait_grill_answer")
    ) {
      return "waiting_human";
    }
    return "running";
  }

  return (
    <div className="space-y-2.5" data-testid="stage2-stepper">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <Badge tone="neutral" mono data-testid="stage2-round-badge">
            {t("spec.stage2.roundPrefix", { round: activeRound })}
          </Badge>
          {!isLegacyFlow && argumentRound !== undefined && argumentRound > 0 && (
            <Badge tone="info" data-testid="stage2-argument-round-badge">
              {t("workspace.stage2Stepper.argumentRoundBadge", { round: argumentRound })}
            </Badge>
          )}
          {substate === "wait_grill_answer" || substate === "wait_decision" ? (
            <Badge tone="warning" data-testid="stage2-waiting-badge">
              {t("workspace.stage2Stepper.waitingHuman")}
            </Badge>
          ) : substate === "failed_degraded" ? (
            <Badge tone="danger" data-testid="stage2-degraded-badge">
              {t("workspace.stage2Stepper.degraded")}
            </Badge>
          ) : null}
        </div>

        <Button
          type="button"
          variant="secondary"
          size="sm"
          data-testid="toggle-spec-query"
          aria-expanded={specQueryOpen}
          onClick={onToggleSpecQuery}
        >
          <MessageSquareText className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("spec.stage2.specQuery.triggerButton")}</span>
        </Button>
      </div>

      <ol
        aria-label={t("workspace.stage2Stepper.ariaLabel")}
        data-testid="stage2-state"
        className="m-0 flex list-none items-center gap-1.5 overflow-x-auto rounded-md border border-border-subtle bg-elevated/60 p-2"
      >
        {steps.map((step, index) => {
          const visual = stateOf(step, index);
          const showGrillRound =
            step === "wait_grill_answer" && grillRound !== undefined && grillRound > 0;
          const label = t(STEP_LABEL_KEY[step]);

          return (
            <li
              key={step}
              data-testid={`stage2-step-${step}`}
              data-step-state={visual}
              className={`flex flex-none items-center gap-1.5 rounded-lg border px-2.5 py-1 text-xs font-medium whitespace-nowrap ${
                visual === "done"
                  ? "border-success-border bg-success-bg/60 text-success"
                  : visual === "waiting_human"
                    ? "border-warning-border bg-warning-bg text-warning"
                    : visual === "error"
                      ? "border-danger-border bg-danger-bg text-danger"
                      : visual === "running"
                        ? "border-info-border bg-info-bg text-info"
                        : "border-transparent text-ink-muted"
              }`}
            >
              {visual === "done" ? (
                <CheckCircle2 className="size-3.5 shrink-0" strokeWidth={2} aria-hidden="true" />
              ) : visual === "error" ? (
                <AlertTriangle className="size-3.5 shrink-0" strokeWidth={2} aria-hidden="true" />
              ) : visual === "waiting_human" ? (
                <StatusDot tone="warning" pulse={!isCancelled} />
              ) : visual === "running" ? (
                <Loader2
                  className={`size-3.5 shrink-0 ${isCancelled ? "" : "motion-safe:animate-spin"}`}
                  strokeWidth={2}
                  aria-hidden="true"
                />
              ) : (
                <StatusDot tone="neutral" />
              )}
              <span>
                {label}
                {showGrillRound ? ` G${grillRound}` : ""}
              </span>
            </li>
          );
        })}
      </ol>

      {!isCancelled && substate === "wait_decision" && !hasComparisonReport && !hasSpecSnapshot && (
        <AlertBanner tone="info" liveRole="status" data-testid="stage2-waiting-report-sync">
          {t("workspace.stage2Stepper.waitingComparisonSync")}
        </AlertBanner>
      )}
    </div>
  );
}
