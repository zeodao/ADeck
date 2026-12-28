import { XCircle } from "lucide-react";
import { useEffect, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient, WorkflowStage } from "../../api/client";
import { messageOf } from "../../lib/format";
import { AlertBanner } from "./AlertBanner";
import { Button } from "./Button";
import { ConfirmDialog } from "./ConfirmDialog";

export interface UseCancelBriefState {
  isCancelled: boolean;
  cancelling: boolean;
  confirmOpen: boolean;
  outcome: string | null;
  error: string | null;
  openConfirm: () => void;
  closeConfirm: () => void;
  executeCancel: (action?: () => Promise<void>) => Promise<void>;
  markCancelledLocally: (outcomeText: string) => void;
  setOutcome: (msg: string | null) => void;
  setError: (msg: string | null) => void;
}

/**
 * Manages the shared "Cancel Requirement" confirmation state across `SpecStudio` and
 * `PipelineDagBoard`, resetting transient banners whenever `briefId` changes.
 */
export function useCancelBrief(
  client: PanelClient | undefined,
  briefId: string | undefined,
  briefStage: WorkflowStage | undefined,
  defaultOutcomeText: string,
): UseCancelBriefState {
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [cancelledBriefId, setCancelledBriefId] = useState<string | null>(null);
  const [outcome, setOutcome] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setConfirmOpen(false);
    setOutcome(null);
    setError(null);
  }, [briefId]);

  const isCancelled =
    briefStage === "cancelled" || (briefId !== undefined && cancelledBriefId === briefId);

  function markCancelledLocally(outcomeText: string): void {
    if (briefId !== undefined) setCancelledBriefId(briefId);
    setOutcome(outcomeText);
  }

  async function executeCancel(customAction?: () => Promise<void>): Promise<void> {
    setConfirmOpen(false);
    if (briefId === undefined || client === undefined) return;
    setError(null);
    setOutcome(null);
    setCancelling(true);
    try {
      if (customAction !== undefined) {
        await customAction();
      } else {
        await client.cancelBrief(briefId);
      }
      markCancelledLocally(defaultOutcomeText);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setCancelling(false);
    }
  }

  return {
    isCancelled,
    cancelling,
    confirmOpen,
    outcome,
    error,
    openConfirm: () => setConfirmOpen(true),
    closeConfirm: () => setConfirmOpen(false),
    executeCancel,
    markCancelledLocally,
    setOutcome,
    setError,
  };
}

export interface CancelBriefButtonProps {
  cancelling: boolean;
  disabled?: boolean;
  label: string;
  cancellingLabel: string;
  testId: string;
  onClick: () => void;
}

/** Danger trigger button for cancelling an active requirement brief. */
export function CancelBriefButton({
  cancelling,
  disabled = false,
  label,
  cancellingLabel,
  testId,
  onClick,
}: CancelBriefButtonProps): ReactElement {
  return (
    <Button
      type="button"
      variant="danger"
      size="sm"
      data-testid={testId}
      disabled={cancelling || disabled}
      className={disabled ? "opacity-50 cursor-not-allowed" : undefined}
      onClick={onClick}
    >
      <XCircle className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
      <span>{cancelling ? cancellingLabel : label}</span>
    </Button>
  );
}

export interface CancelBriefFeedbackProps {
  isCancelled: boolean;
  cancelledBanner: string;
  cancelledBannerTestId: string;
  outcome: string | null;
  error: string | null;
}

/** Outcome, error, and terminal-cancelled banners for a requirement brief view. */
export function CancelBriefFeedback({
  isCancelled,
  cancelledBanner,
  cancelledBannerTestId,
  outcome,
  error,
}: CancelBriefFeedbackProps): ReactElement | null {
  return (
    <>
      {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
      {outcome !== null && (
        <AlertBanner tone="success" liveRole="status">
          {outcome}
        </AlertBanner>
      )}
      {isCancelled && (
        <AlertBanner tone="warning" data-testid={cancelledBannerTestId}>
          {cancelledBanner}
        </AlertBanner>
      )}
    </>
  );
}

export interface CancelBriefDialogProps {
  open: boolean;
  title: string;
  description: string;
  confirmLabel: string;
  cancellingLabel: string;
  cancelling: boolean;
  testId: string;
  onConfirm: () => void;
  onCancel: () => void;
}

/** Confirmation modal rendered only while `open` is true to keep the accessibility tree clean. */
export function CancelBriefDialog({
  open,
  title,
  description,
  confirmLabel,
  cancellingLabel,
  cancelling,
  testId,
  onConfirm,
  onCancel,
}: CancelBriefDialogProps): ReactElement | null {
  const { t } = useTranslation();
  if (!open) return null;
  return (
    <ConfirmDialog
      open
      title={title}
      description={description}
      confirmLabel={cancelling ? cancellingLabel : confirmLabel}
      cancelLabel={t("common.cancel")}
      destructive
      busy={cancelling}
      testId={testId}
      onConfirm={onConfirm}
      onCancel={onCancel}
    />
  );
}
