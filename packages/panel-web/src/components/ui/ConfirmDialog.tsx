/**
 * Native `<dialog>.showModal()` confirmation modal.
 *
 * Follows `modern-web-guidance` `dialog`, `light-dismiss-a-dialog`, and
 * `prevent-page-scroll-under-modal-dialog`:
 * - Uses native `.showModal()` for top-layer promotion, inert background, focus containment, and
 *   Esc handling without manual `role="dialog"`, `aria-modal`, or `body { overflow: hidden }`.
 * - Scopes `autofocus` on the safe cancel button when `destructive` is true.
 * - Resets `dialog.returnValue = ""` on close so stale button values never leak across opens.
 * - Provides pointerdown/pointerup outside-bounds light-dismiss fallback when `closedBy` is absent.
 * - Gracefully degrades to the `open` attribute under `jsdom` where `.showModal()` is unimplemented.
 */
import { useEffect, useId, useRef } from "react";
import type { ReactElement, ReactNode } from "react";

import { Button } from "./Button";

export interface ConfirmDialogProps {
  open: boolean;
  title: ReactNode;
  description?: ReactNode;
  confirmLabel: string;
  cancelLabel: string;
  secondaryLabel?: string;
  secondaryDestructive?: boolean;
  secondaryTestId?: string;
  destructive?: boolean;
  busy?: boolean;
  lightDismiss?: boolean;
  testId?: string;
  onConfirm: () => void;
  onSecondary?: () => void;
  onCancel: () => void;
}

export function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel,
  cancelLabel,
  secondaryLabel,
  secondaryDestructive = true,
  secondaryTestId,
  destructive = true,
  busy = false,
  lightDismiss = true,
  testId,
  onConfirm,
  onSecondary,
  onCancel,
}: ConfirmDialogProps): ReactElement {
  const titleId = useId();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const cancelBtnRef = useRef<HTMLButtonElement | null>(null);
  const pressedOutsideRef = useRef(false);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog === null) return;

    if (open) {
      if (!dialog.open) {
        if (typeof dialog.showModal === "function") {
          dialog.showModal();
        } else {
          dialog.setAttribute("open", "");
        }
      }
      if (destructive) {
        cancelBtnRef.current?.focus();
      }
    } else if (dialog.open) {
      if (typeof dialog.close === "function") {
        dialog.close();
      } else {
        dialog.removeAttribute("open");
      }
      dialog.returnValue = "";
    }
  }, [open, destructive]);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog === null) return;

    const handleClose = (): void => {
      dialog.returnValue = "";
      if (open) onCancel();
    };
    const handleCancel = (event: Event): void => {
      if (busy) {
        event.preventDefault();
        return;
      }
      onCancel();
    };

    dialog.addEventListener("close", handleClose);
    dialog.addEventListener("cancel", handleCancel);
    return () => {
      dialog.removeEventListener("close", handleClose);
      dialog.removeEventListener("cancel", handleCancel);
    };
  }, [open, busy, onCancel]);

  const isOutsideDialog = (clientX: number, clientY: number, dialog: HTMLDialogElement): boolean => {
    const rect = dialog.getBoundingClientRect();
    return (
      clientX < rect.left ||
      clientX > rect.right ||
      clientY < rect.top ||
      clientY > rect.bottom
    );
  };

  return (
    <dialog
      ref={dialogRef}
      aria-labelledby={titleId}
      data-testid={testId}
      {...(lightDismiss ? ({ closedby: busy ? "none" : "any" } as Record<string, string>) : {})}
      onPointerDown={(event) => {
        const dialog = dialogRef.current;
        if (dialog === null || !lightDismiss || busy) return;
        if ("closedBy" in HTMLDialogElement.prototype) return;
        pressedOutsideRef.current = isOutsideDialog(event.clientX, event.clientY, dialog);
      }}
      onPointerUp={(event) => {
        const dialog = dialogRef.current;
        if (dialog === null || !lightDismiss || busy) return;
        if ("closedBy" in HTMLDialogElement.prototype) return;
        if (pressedOutsideRef.current && isOutsideDialog(event.clientX, event.clientY, dialog)) {
          onCancel();
        }
        pressedOutsideRef.current = false;
      }}
    >
      <div className="p-5 space-y-4">
        <div className="space-y-1.5">
          <h1 id={titleId} className="text-base font-semibold text-ink">
            {title}
          </h1>
          {description !== undefined && (
            <div className="text-sm text-ink-secondary">{description}</div>
          )}
        </div>
        <div className="flex flex-wrap items-center justify-end gap-2 pt-1">
          <Button
            ref={cancelBtnRef}
            variant="secondary"
            disabled={busy}
            autoFocus={destructive}
            onClick={onCancel}
          >
            {cancelLabel}
          </Button>
          <Button
            variant={destructive ? "danger" : "primary"}
            disabled={busy}
            onClick={onConfirm}
          >
            {confirmLabel}
          </Button>
          {secondaryLabel !== undefined && onSecondary !== undefined && (
            <Button
              variant={secondaryDestructive ? "danger" : "secondary"}
              disabled={busy}
              data-testid={secondaryTestId}
              onClick={onSecondary}
            >
              {secondaryLabel}
            </Button>
          )}
        </div>
      </div>
    </dialog>
  );
}
