import { CheckCircle2, CircleDot, Lock, XCircle } from "lucide-react";
import type { KeyboardEvent, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { WorkflowStage } from "../../api/client";
import { WORKSPACE_STAGES, stageIndex, type WorkspaceStage } from "../../lib/router";

export interface StageStepperProps {
  briefStage: WorkflowStage;
  activeStage: WorkspaceStage;
  lastReached: WorkspaceStage;
  onSelectStage: (stage: WorkspaceStage) => void;
}

const STAGE_LABEL_KEY: Record<
  WorkspaceStage,
  | "shell.stages.discuss"
  | "shell.stages.specify"
  | "shell.stages.implement"
  | "shell.stages.accept"
> = {
  discuss: "shell.stages.discuss",
  specify: "shell.stages.specify",
  implement: "shell.stages.implement",
  accept: "shell.stages.accept",
};

/**
 * Four-stage workflow tab bar (`Discuss`, `Specify`, `Implement`, `Accept`).
 *
 * Follows `modern-web-guidance` `tabs`:
 * - Uses `role="tablist"` / `role="tab"`, `aria-selected`, and `aria-disabled` for unreached stages.
 * - Keeps tabs on a single horizontal row (`overflow-x-auto`, `flex-none`).
 * - Indicates selection with a bottom border + icon, not color alone (WCAG 1.4.1).
 */
export function StageStepper({
  briefStage,
  activeStage,
  lastReached,
  onSelectStage,
}: StageStepperProps): ReactElement {
  const { t } = useTranslation();
  const isCancelled = briefStage === "cancelled";
  const maxIndex = stageIndex(lastReached);

  function handleKeyDown(event: KeyboardEvent<HTMLDivElement>): void {
    const enabledStages = WORKSPACE_STAGES.filter((s) => stageIndex(s) <= maxIndex);
    const currentIdx = enabledStages.indexOf(activeStage);
    if (currentIdx === -1) return;

    let nextStage: WorkspaceStage | undefined;
    if (event.key === "ArrowRight") {
      nextStage = enabledStages[(currentIdx + 1) % enabledStages.length];
    } else if (event.key === "ArrowLeft") {
      nextStage = enabledStages[(currentIdx - 1 + enabledStages.length) % enabledStages.length];
    } else if (event.key === "Home") {
      nextStage = enabledStages[0];
    } else if (event.key === "End") {
      nextStage = enabledStages[enabledStages.length - 1];
    }

    if (nextStage !== undefined) {
      event.preventDefault();
      onSelectStage(nextStage);
    }
  }

  return (
    <div
      role="tablist"
      aria-label={t("workspace.tablistAria")}
      data-testid="workspace-stage-stepper"
      onKeyDown={handleKeyDown}
      className="flex items-center gap-1 overflow-x-auto border-b border-border-subtle"
    >
      {WORKSPACE_STAGES.map((stage) => {
        const idx = stageIndex(stage);
        const isDisabled = idx > maxIndex;
        const isSelected = activeStage === stage;
        const isCancelledTail = isCancelled && idx === maxIndex;
        const isCompleted = !isDisabled && (isCancelled ? idx < maxIndex : idx < maxIndex);

        return (
          <button
            key={stage}
            type="button"
            role="tab"
            id={`workspace-tab-${stage}`}
            data-testid={`stage-tab-${stage}`}
            aria-selected={isSelected}
            aria-disabled={isDisabled}
            tabIndex={isDisabled ? -1 : 0}
            title={
              isDisabled
                ? t("workspace.stageDisabled")
                : isCancelledTail
                  ? t("workspace.stageCancelled")
                  : isCompleted
                    ? t("workspace.stageCompleted")
                    : undefined
            }
            onClick={() => {
              if (!isDisabled) onSelectStage(stage);
            }}
            className={`relative flex flex-none items-center gap-2 px-3.5 py-2.5 text-sm font-medium transition-colors whitespace-nowrap ${
              isDisabled
                ? "cursor-not-allowed text-ink-muted opacity-50"
                : isSelected
                  ? "cursor-pointer text-accent"
                  : "cursor-pointer text-ink-secondary hover:text-ink"
            }`}
          >
            {isCancelledTail ? (
              <XCircle className="size-4 shrink-0 text-danger" strokeWidth={1.75} aria-hidden="true" />
            ) : isCompleted ? (
              <CheckCircle2
                className="size-4 shrink-0 text-success"
                strokeWidth={1.75}
                aria-hidden="true"
              />
            ) : isDisabled ? (
              <Lock className="size-3.5 shrink-0 text-ink-muted" strokeWidth={1.75} aria-hidden="true" />
            ) : (
              <CircleDot
                className={`size-4 shrink-0 ${isSelected ? "text-accent" : "text-ink-muted"}`}
                strokeWidth={1.75}
                aria-hidden="true"
              />
            )}

            <span>{t(STAGE_LABEL_KEY[stage])}</span>

            {isSelected && (
              <span
                aria-hidden="true"
                className="pointer-events-none absolute inset-x-0 bottom-0 border-b-[3px] border-accent"
              />
            )}
          </button>
        );
      })}
    </div>
  );
}
