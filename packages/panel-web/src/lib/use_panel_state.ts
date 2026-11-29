/**
 * The one binding between [`SseStore`] and React.
 *
 * The shell and the Spec Studio read the same store, so they read it through the same hook: two
 * bindings (one tolerating a missing store, one not) is how the two copies of this code ended up
 * with different nullability for the same read. The overloads keep both cases typed: a caller that
 * has a store gets a snapshot, a caller that might not gets `null` and must say what to render.
 */
import { useCallback, useSyncExternalStore } from "react";

import type { PanelState, SseStore } from "../api/sse_store";

/** The live snapshot of a store the caller definitely has. */
export function usePanelState(store: SseStore): PanelState;
/** The live snapshot, or `null` when the shell has no store yet. */
export function usePanelState(store: SseStore | undefined): PanelState | null;
export function usePanelState(store: SseStore | undefined): PanelState | null {
  const subscribe = useCallback(
    (onChange: () => void) => (store === undefined ? () => {} : store.subscribe(onChange)),
    [store],
  );
  const getSnapshot = useCallback(() => (store === undefined ? null : store.getState()), [store]);
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}
