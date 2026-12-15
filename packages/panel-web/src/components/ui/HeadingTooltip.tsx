import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type FocusEvent, type ReactElement, type ReactNode } from "react";
import { createPortal } from "react-dom";

export interface HeadingTooltipProps {
  /** Explanatory text shown in the floating tooltip on hover or focus. */
  content: ReactNode;
  /** Heading or label element that triggers the tooltip. */
  children: ReactNode;
  /**
   * Whether the trigger wrapper receives `tabIndex={0}` for keyboard focus.
   * Set to `false` when nested inside a natively focusable element such as `<summary>` or `<label>`.
   */
  focusable?: boolean;
  /** Optional extra classes on the inline trigger wrapper. */
  className?: string;
  /** Hover open delay in milliseconds (default: 200). */
  delayMs?: number;
}

const DEFAULT_DELAY_MS = 200;
const CLOSE_GRACE_MS = 120;
const VIEWPORT_PADDING_PX = 12;
const OFFSET_PX = 8;

/**
 * Lightweight hover/focus tooltip attached directly to a heading or label without
 * extra icons or visual chrome, following WCAG 1.4.13 (dismissible, hoverable, persistent).
 */
export function HeadingTooltip({
  content,
  children,
  focusable = true,
  className = "",
  delayMs = DEFAULT_DELAY_MS,
}: HeadingTooltipProps): ReactElement {
  const tooltipId = useId();
  const triggerRef = useRef<HTMLSpanElement>(null);
  const tooltipRef = useRef<HTMLDivElement>(null);
  const openTimerRef = useRef<number | null>(null);
  const closeTimerRef = useRef<number | null>(null);

  const [open, setOpen] = useState(false);
  const [coords, setCoords] = useState<{ top: number; left: number }>({ top: 0, left: 0 });

  const clearTimers = useCallback(() => {
    if (openTimerRef.current !== null) {
      window.clearTimeout(openTimerRef.current);
      openTimerRef.current = null;
    }
    if (closeTimerRef.current !== null) {
      window.clearTimeout(closeTimerRef.current);
      closeTimerRef.current = null;
    }
  }, []);

  useEffect(() => clearTimers, [clearTimers]);

  const scheduleOpen = useCallback(() => {
    if (closeTimerRef.current !== null) {
      window.clearTimeout(closeTimerRef.current);
      closeTimerRef.current = null;
    }
    if (open || openTimerRef.current !== null) return;
    openTimerRef.current = window.setTimeout(() => {
      openTimerRef.current = null;
      setOpen(true);
    }, delayMs);
  }, [delayMs, open]);

  const scheduleClose = useCallback(() => {
    if (openTimerRef.current !== null) {
      window.clearTimeout(openTimerRef.current);
      openTimerRef.current = null;
    }
    if (closeTimerRef.current !== null) {
      window.clearTimeout(closeTimerRef.current);
    }
    closeTimerRef.current = window.setTimeout(() => {
      closeTimerRef.current = null;
      setOpen(false);
    }, CLOSE_GRACE_MS);
  }, []);

  const openImmediately = useCallback(() => {
    clearTimers();
    setOpen(true);
  }, [clearTimers]);

  const closeImmediately = useCallback(() => {
    clearTimers();
    setOpen(false);
  }, [clearTimers]);

  const handleBlur = useCallback(
    (event: FocusEvent<HTMLSpanElement>) => {
      const nextTarget = event.relatedTarget as Node | null;
      if (nextTarget && (triggerRef.current?.contains(nextTarget) || tooltipRef.current?.contains(nextTarget))) {
        return;
      }
      closeImmediately();
    },
    [closeImmediately],
  );

  const updatePosition = useCallback(() => {
    const triggerEl = triggerRef.current;
    const tooltipEl = tooltipRef.current;
    if (!triggerEl || !tooltipEl) return;

    const triggerRect = triggerEl.getBoundingClientRect();
    const tooltipRect = tooltipEl.getBoundingClientRect();
    const maxLeft = Math.max(
      VIEWPORT_PADDING_PX,
      window.innerWidth - tooltipRect.width - VIEWPORT_PADDING_PX,
    );
    const left = Math.min(Math.max(VIEWPORT_PADDING_PX, triggerRect.left), maxLeft);

    let top = triggerRect.bottom + OFFSET_PX;
    if (
      top + tooltipRect.height > window.innerHeight - VIEWPORT_PADDING_PX &&
      triggerRect.top - tooltipRect.height - OFFSET_PX >= VIEWPORT_PADDING_PX
    ) {
      top = triggerRect.top - tooltipRect.height - OFFSET_PX;
    }

    setCoords({ top, left });
  }, []);

  useLayoutEffect(() => {
    if (!open) return;
    updatePosition();
    const handleReposition = () => updatePosition();
    window.addEventListener("scroll", handleReposition, true);
    window.addEventListener("resize", handleReposition);
    return () => {
      window.removeEventListener("scroll", handleReposition, true);
      window.removeEventListener("resize", handleReposition);
    };
  }, [open, updatePosition]);

  useEffect(() => {
    if (!open) return;
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        closeImmediately();
      }
    };
    document.addEventListener("keydown", handleKeyDown);
    return () => document.removeEventListener("keydown", handleKeyDown);
  }, [open, closeImmediately]);

  const tooltipNode = (
    <div
      ref={tooltipRef}
      id={tooltipId}
      role="tooltip"
      hidden={!open}
      onMouseEnter={scheduleOpen}
      onMouseLeave={scheduleClose}
      style={{ top: `${coords.top}px`, left: `${coords.left}px` }}
      className="fixed z-50 max-w-sm rounded-md border border-border-strong bg-elevated px-3 py-2 text-xs font-normal leading-relaxed text-ink-secondary shadow-[var(--shadow-elevated)]"
    >
      {content}
    </div>
  );

  return (
    <>
      <span
        ref={triggerRef}
        tabIndex={focusable ? 0 : undefined}
        aria-describedby={tooltipId}
        onMouseEnter={scheduleOpen}
        onMouseLeave={scheduleClose}
        onFocus={focusable ? openImmediately : undefined}
        onBlur={focusable ? handleBlur : undefined}
        className={`inline-block rounded-xs focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent ${className}`.trim()}
      >
        {children}
      </span>
      {typeof document !== "undefined" ? createPortal(tooltipNode, document.body) : null}
    </>
  );
}
