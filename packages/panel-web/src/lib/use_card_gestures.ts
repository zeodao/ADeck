/**
 * Pointer Events gesture hook for Action Deck top cards:
 * - Direct drag swipe (left = Skip to Back, right = Primary action / Tier 2 Step 1)
 * - 3D magnetic tilt + cursor glare ONLY on `(hover: hover) and (pointer: fine)`
 * - 0.6s press-and-hold charge state machine (for `tier_2` Step 1 dialog trigger)
 *
 * @see docs/specs/panel-web-action-decks.md §4.1
 */
import { useCallback, useEffect, useRef, useState } from "react";
import type { PointerEvent as ReactPointerEvent } from "react";

import { prefersReducedMotion } from "./keyboard";

export interface UseCardGesturesOptions {
  enabled?: boolean;
  swipeLeft?: boolean;
  swipeRight?: boolean;
  /** Only allow dragging when pointerdown starts inside `[data-drag-handle="true"]`. */
  dragHandleOnly?: boolean;
  /** Horizontal threshold in px (defaults to 105 desktop, 90 mobile `< 768px`). */
  thresholdPx?: number;
  /** Press-and-hold charge duration in ms (default 600ms). */
  holdDurationMs?: number;
  /** Enable press-and-hold charge callback. */
  holdEnabled?: boolean;
  onSwipeLeft?: () => void;
  onSwipeRight?: () => void;
  onHoldComplete?: () => void;
}

export interface CardGestureState {
  dragging: boolean;
  dx: number;
  dy: number;
  swipeDirection: "left" | "right" | null;
  holdProgress: number;
  holding: boolean;
  tiltX: number;
  tiltY: number;
  glareX: string;
  glareY: string;
  glareOpacity: number;
}

export interface CardGestureBindings {
  onPointerDown: (event: ReactPointerEvent<HTMLElement>) => void;
  onPointerMove: (event: ReactPointerEvent<HTMLElement>) => void;
  onPointerUp: (event: ReactPointerEvent<HTMLElement>) => void;
  onPointerCancel: (event: ReactPointerEvent<HTMLElement>) => void;
  onPointerLeave: () => void;
}

const INTERACTIVE_SELECTOR = "button, input, textarea, select, a, label, [contenteditable='true']";

function isFinePointerHover(): boolean {
  try {
    return (
      typeof globalThis.matchMedia === "function" &&
      globalThis.matchMedia("(hover: hover) and (pointer: fine)").matches
    );
  } catch {
    return false;
  }
}

function defaultThresholdPx(): number {
  if (typeof window !== "undefined" && window.innerWidth < 768) {
    return 90;
  }
  return 105;
}

export function useCardGestures({
  enabled = true,
  swipeLeft = true,
  swipeRight = true,
  dragHandleOnly = false,
  thresholdPx,
  holdDurationMs = 600,
  holdEnabled = false,
  onSwipeLeft,
  onSwipeRight,
  onHoldComplete,
}: UseCardGesturesOptions): {
  state: CardGestureState;
  bindings: CardGestureBindings;
  reset: () => void;
  style: Record<string, string | number>;
} {
  const [dragging, setDragging] = useState(false);
  const [dx, setDx] = useState(0);
  const [dy, setDy] = useState(0);
  const [holding, setHolding] = useState(false);
  const [holdProgress, setHoldProgress] = useState(0);
  const [tiltX, setTiltX] = useState(0);
  const [tiltY, setTiltY] = useState(0);
  const [glareX, setGlareX] = useState("50%");
  const [glareY, setGlareY] = useState("50%");
  const [glareOpacity, setGlareOpacity] = useState(0);

  const startRef = useRef<{ x: number; y: number; pointerId: number } | null>(null);
  const holdRafRef = useRef<number | null>(null);
  const holdStartRef = useRef<number>(0);
  const holdFiredRef = useRef(false);

  const cancelHold = useCallback(() => {
    if (holdRafRef.current !== null) {
      cancelAnimationFrame(holdRafRef.current);
      holdRafRef.current = null;
    }
    setHolding(false);
    setHoldProgress(0);
  }, []);

  const reset = useCallback(() => {
    cancelHold();
    startRef.current = null;
    holdFiredRef.current = false;
    setDragging(false);
    setDx(0);
    setDy(0);
    setTiltX(0);
    setTiltY(0);
    setGlareOpacity(0);
  }, [cancelHold]);

  useEffect(() => {
    return () => {
      if (holdRafRef.current !== null) {
        cancelAnimationFrame(holdRafRef.current);
      }
    };
  }, []);

  const tickHold = useCallback(() => {
    const elapsed = performance.now() - holdStartRef.current;
    const progress = Math.min(1, elapsed / holdDurationMs);
    setHoldProgress(progress);
    if (progress >= 1) {
      holdRafRef.current = null;
      setHolding(false);
      holdFiredRef.current = true;
      onHoldComplete?.();
      return;
    }
    holdRafRef.current = requestAnimationFrame(tickHold);
  }, [holdDurationMs, onHoldComplete]);

  const onPointerDown = useCallback(
    (event: ReactPointerEvent<HTMLElement>) => {
      if (!enabled || event.button !== 0) return;
      const target = event.target as HTMLElement | null;
      if (target !== null && target.closest(INTERACTIVE_SELECTOR) !== null) return;
      if (dragHandleOnly && target !== null && target.closest('[data-drag-handle="true"]') === null) {
        return;
      }

      startRef.current = { x: event.clientX, y: event.clientY, pointerId: event.pointerId };
      holdFiredRef.current = false;
      try {
        event.currentTarget.setPointerCapture(event.pointerId);
      } catch {
        // Ignore pointer capture failures in synthetic environments.
      }

      if (holdEnabled && onHoldComplete !== undefined) {
        setHolding(true);
        setHoldProgress(0);
        holdStartRef.current = performance.now();
        holdRafRef.current = requestAnimationFrame(tickHold);
      }
    },
    [dragHandleOnly, enabled, holdEnabled, onHoldComplete, tickHold],
  );

  const onPointerMove = useCallback(
    (event: ReactPointerEvent<HTMLElement>) => {
      if (!enabled) return;

      const start = startRef.current;
      if (start !== null && start.pointerId === event.pointerId) {
        const nextDx = event.clientX - start.x;
        const nextDy = event.clientY - start.y;

        if (Math.abs(nextDx) > 8 || Math.abs(nextDy) > 8) {
          cancelHold();
        }

        if (!dragging && Math.abs(nextDx) > 8 && Math.abs(nextDx) >= Math.abs(nextDy) * 0.85) {
          setDragging(true);
        }

        if (dragging || (Math.abs(nextDx) > 8 && Math.abs(nextDx) >= Math.abs(nextDy) * 0.85)) {
          const allowedDx =
            (nextDx < 0 && !swipeLeft) || (nextDx > 0 && !swipeRight) ? nextDx * 0.16 : nextDx;
          setDx(allowedDx);
          setDy(nextDy * 0.18);
        }
        return;
      }

      if (event.pointerType === "mouse" && isFinePointerHover() && !prefersReducedMotion()) {
        const rect = event.currentTarget.getBoundingClientRect();
        if (rect.width <= 0 || rect.height <= 0) return;
        const relX = (event.clientX - rect.left) / rect.width;
        const relY = (event.clientY - rect.top) / rect.height;
        setTiltY((relX - 0.5) * 6.5);
        setTiltX((0.5 - relY) * 6.5);
        setGlareX(`${Math.round(relX * 100)}%`);
        setGlareY(`${Math.round(relY * 100)}%`);
        setGlareOpacity(1);
      }
    },
    [cancelHold, dragging, enabled, swipeLeft, swipeRight],
  );

  const finishPointer = useCallback(
    (event: ReactPointerEvent<HTMLElement>, cancelled: boolean) => {
      const start = startRef.current;
      cancelHold();
      try {
        if (event.currentTarget.hasPointerCapture(event.pointerId)) {
          event.currentTarget.releasePointerCapture(event.pointerId);
        }
      } catch {
        // Ignore release failures.
      }

      const threshold = thresholdPx ?? defaultThresholdPx();
      const firedHold = holdFiredRef.current;
      const deltaX = start !== null ? event.clientX - start.x : 0;

      startRef.current = null;
      holdFiredRef.current = false;
      setDragging(false);
      setDx(0);
      setDy(0);

      if (event.pointerType !== "mouse") {
        setTiltX(0);
        setTiltY(0);
        setGlareOpacity(0);
      }

      if (cancelled || firedHold || !enabled || start === null) return;

      if (deltaX <= -threshold && swipeLeft) {
        onSwipeLeft?.();
      } else if (deltaX >= threshold && swipeRight) {
        onSwipeRight?.();
      }
    },
    [cancelHold, enabled, onSwipeLeft, onSwipeRight, swipeLeft, swipeRight, thresholdPx],
  );

  const onPointerUp = useCallback(
    (event: ReactPointerEvent<HTMLElement>) => {
      finishPointer(event, false);
    },
    [finishPointer],
  );

  const onPointerCancel = useCallback(
    (event: ReactPointerEvent<HTMLElement>) => {
      finishPointer(event, true);
    },
    [finishPointer],
  );

  const onPointerLeave = useCallback(() => {
    if (startRef.current === null) {
      setTiltX(0);
      setTiltY(0);
      setGlareOpacity(0);
    }
  }, []);

  const swipeDirection: "left" | "right" | null =
    !dragging || Math.abs(dx) < 28 ? null : dx > 0 ? "right" : "left";

  const reduced = prefersReducedMotion();
  const transform = reduced
    ? undefined
    : dragging
      ? `translate3d(${dx}px, ${dy}px, 0) rotate(${Math.max(-9, Math.min(9, dx * 0.045))}deg)`
      : holding
        ? `scale(${1 - holdProgress * 0.02})`
        : tiltX !== 0 || tiltY !== 0
          ? `perspective(900px) rotateX(${tiltX.toFixed(2)}deg) rotateY(${tiltY.toFixed(2)}deg)`
          : undefined;

  const style: Record<string, string | number> = {
    "--mx": glareX,
    "--my": glareY,
    "--glare-opacity": glareOpacity,
    ...(transform === undefined ? {} : { transform }),
    ...(dragging
      ? { transition: "none" }
      : { transition: "transform 0.28s cubic-bezier(0.22, 1, 0.36, 1)" }),
  };

  return {
    state: {
      dragging,
      dx,
      dy,
      swipeDirection,
      holdProgress,
      holding,
      tiltX,
      tiltY,
      glareX,
      glareY,
      glareOpacity,
    },
    bindings: {
      onPointerDown,
      onPointerMove,
      onPointerUp,
      onPointerCancel,
      onPointerLeave,
    },
    reset,
    style,
  };
}
