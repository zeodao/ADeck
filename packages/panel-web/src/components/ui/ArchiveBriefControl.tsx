import { Archive } from "lucide-react";
import { useEffect, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient } from "../../api/client";
import { messageOf } from "../../lib/format";
import { AlertBanner } from "./AlertBanner";
import { Button } from "./Button";
import { ConfirmDialog } from "./ConfirmDialog";

export interface UseArchiveBriefState {
  archiving: boolean;
  confirmOpen: boolean;
  error: string | null;
  openConfirm: () => void;
  closeConfirm: () => void;
  executeArchive: () => Promise<void>;
  setError: (msg: string | null) => void;
}

/**
 * Manages the shared "Archive Brief" confirmation state across `BriefWorkspace` and `Sidebar`,
 * resetting transient state whenever `briefId` changes.
 */
export function useArchiveBrief(
  client: PanelClient | undefined,
  briefId: string | undefined,
  onArchived?: (briefId: string, archivedAtMs?: number) => void,
): UseArchiveBriefState {
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [archiving, setArchiving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setConfirmOpen(false);
    setError(null);
  }, [briefId]);

  async function executeArchive(): Promise<void> {
    setConfirmOpen(false);
    if (briefId === undefined || client === undefined) return;
    setError(null);
    setArchiving(true);
    try {
      const reply = await client.archiveBrief(briefId);
      onArchived?.(briefId, reply?.archived_at_ms);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setArchiving(false);
    }
  }

  return {
    archiving,
    confirmOpen,
    error,
    openConfirm: () => setConfirmOpen(true),
    closeConfirm: () => setConfirmOpen(false),
    executeArchive,
    setError,
  };
}

export interface ArchiveBriefButtonProps {
  archiving: boolean;
  disabled?: boolean;
  label: string;
  archivingLabel: string;
  testId: string;
  onClick: () => void;
}

/** Secondary trigger button for soft-archiving a stopped requirement brief. */
export function ArchiveBriefButton({
  archiving,
  disabled = false,
  label,
  archivingLabel,
  testId,
  onClick,
}: ArchiveBriefButtonProps): ReactElement {
  return (
    <Button
      type="button"
      variant="ghost"
      size="sm"
      data-testid={testId}
      disabled={archiving || disabled}
      className={disabled ? "opacity-50 cursor-not-allowed" : undefined}
      onClick={onClick}
    >
      <Archive className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
      <span>{archiving ? archivingLabel : label}</span>
    </Button>
  );
}

export interface ArchiveBriefErrorBannerProps {
  error: string | null;
}

/** Error banner shown when archiving a brief is rejected (e.g. 409 Conflict). */
export function ArchiveBriefErrorBanner({
  error,
}: ArchiveBriefErrorBannerProps): ReactElement | null {
  if (error === null) return null;
  return <AlertBanner tone="danger">{error}</AlertBanner>;
}

export interface ArchiveBriefDialogProps {
  open: boolean;
  title: string;
  description: string;
  confirmLabel: string;
  archivingLabel: string;
  archiving: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}

/** Shared confirmation `<dialog>` before hiding an archived brief from the console. */
export function ArchiveBriefDialog({
  open,
  title,
  description,
  confirmLabel,
  archivingLabel,
  archiving,
  onConfirm,
  onCancel,
}: ArchiveBriefDialogProps): ReactElement {
  const { t } = useTranslation();

  return (
    <ConfirmDialog
      open={open}
      title={title}
      description={description}
      confirmLabel={archiving ? archivingLabel : confirmLabel}
      cancelLabel={t("common.cancel")}
      busy={archiving}
      onConfirm={onConfirm}
      onCancel={onCancel}
    />
  );
}
