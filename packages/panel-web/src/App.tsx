/**
 * The console shell: session bootstrap, the signed-in frame, and the one place a `401` is turned
 * into the login screen.
 *
 * Three things live here and nowhere else:
 *
 * 1. **Session bootstrap.** A reload has a cookie but no CSRF token in memory, so the shell calls
 *    `GET /api/v1/auth/session` once on mount. Its `401` is not an error to render — it means "not
 *    signed in", and the shell goes straight to the login form.
 * 2. **Expiry.** Any other `401` reaches `constant` (`api/client.ts` → `onUnauthorized`) and drops
 *    the shell to the same login form, disconnecting the live store on the way out. No view has to
 *    know how a session ends.
 * 3. **Wiring.** The signed-in shell connects [`SseStore`] to the Hub's event stream and
 *    disconnects it on logout/unmount, so the console never holds a stream it is not showing.
 *
 * Views are rendered through [`AuthAndTokens`] today; the later M5 tickets add their own view files
 * and are expected to join this frame (see `PANEL_VIEWS` below for where).
 */
import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import type { ReactElement } from "react";

import { PanelClient } from "./api/client";
import type { SessionResponse } from "./api/hub_rest";
import { SseStore } from "./api/sse_store";
import type { PanelState } from "./api/sse_store";
import { AuthAndTokens } from "./views/AuthAndTokens";
import type { ClipboardWriter } from "./views/AuthAndTokens";

/** What the shell needs. */
export interface AppProps {
  /** The REST client every view shares. */
  client: PanelClient;
  /** The live state store; created by the bootstrap in `index.tsx`. */
  store?: SseStore;
  /** Clock forwarded to the views, injected for a fixed "now" in tests. */
  now?: () => number;
  /** Clipboard forwarded to the token console. */
  clipboard?: ClipboardWriter;
}

/** The console shell. */
export function App({ client, store, now, clipboard }: AppProps): ReactElement {
  const [session, setSession] = useState<SessionResponse | null>(null);
  const [bootstrapping, setBootstrapping] = useState(true);

  // Expiry is a shell concern: one handler, one transition, whoever hit the `401`.
  useEffect(() => {
    client.onUnauthorized = () => setSession(null);
    return () => {
      client.onUnauthorized = undefined;
    };
  }, [client]);

  // A reloaded tab holds a cookie but no CSRF token: ask the Hub for it once.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        const recovered = await client.currentSession();
        if (!cancelled) setSession(recovered);
      } catch {
        // `401` here is simply "not signed in"; the login form is already what renders.
      } finally {
        if (!cancelled) setBootstrapping(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client]);

  // The live stream follows the session, so logging out closes it.
  useEffect(() => {
    if (store === undefined || session === null) return;
    void store.connect();
    return () => {
      store.disconnect();
    };
  }, [store, session]);

  const state = usePanelState(store);

  const logout = useCallback(async (): Promise<void> => {
    try {
      await client.logout();
    } catch {
      // An already-dead session is still a logout: drop the local session either way.
    } finally {
      setSession(null);
    }
  }, [client]);

  const viewProps = {
    client,
    session,
    onSessionChange: setSession,
    ...(now === undefined ? {} : { now }),
    ...(clipboard === undefined ? {} : { clipboard }),
  };

  return (
    <main className="app">
      <header className="app-header">
        <h1>Panel</h1>
        {session !== null && (
          <>
            <p>
              Signed in as <strong>{session.username}</strong>
            </p>
            {state !== null && (
              <p>
                Live updates: <span data-testid="connection">{state.connection}</span>
              </p>
            )}
            <button type="button" onClick={() => void logout()}>
              Log out
            </button>
          </>
        )}
      </header>
      {bootstrapping ? (
        <p>Loading…</p>
      ) : (
        <>
          {/* `PANEL_VIEWS`: M5-T2..T4 add the Inbox, Spec Studio, DAG board and fleet monitor here. */}
          <AuthAndTokens {...viewProps} />
        </>
      )}
    </main>
  );
}

/** Read the store as a React snapshot, or `null` when the shell has no store. */
function usePanelState(store: SseStore | undefined): PanelState | null {
  const subscribe = useCallback(
    (onChange: () => void) => (store === undefined ? () => {} : store.subscribe(onChange)),
    [store],
  );
  const getSnapshot = useCallback(() => (store === undefined ? null : store.getState()), [store]);
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

/** The navigation the later tickets extend; kept here so a shell change is one edit. */
export const PANEL_VIEWS = ["auth"] as const;
